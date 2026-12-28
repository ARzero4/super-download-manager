<#
.SYNOPSIS
  Build a release of SDM and pack it with Velopack into dist\ (see docs\RELEASING.md).

  Produces, in -OutDir (default dist\):
    SuperDownloadManager.App-win-Setup.exe       per-user installer, no admin rights
    SuperDownloadManager.App-win-Portable.zip    portable copy (also used by Scoop)
    SuperDownloadManager.App-<ver>-full.nupkg    update package (+ -delta.nupkg when a previous release is in OutDir)
    releases.win.json, RELEASES, assets.win.json the update feed: upload the whole folder to where update_feed_url points
    sdm-extension-chromium-<ver>.zip / sdm-extension-firefox-<ver>.zip   browser extension for the stores
    SHA256SUMS.txt

  Needs: Rust, Node.js, and the .NET SDK 8 or newer (for Velopack's vpk, pinned in .config\dotnet-tools.json).

.PARAMETER Version      Release version (SemVer). Default: the workspace version in Cargo.toml.
.PARAMETER Channel      Velopack channel: "win" (stable, default) or e.g. "beta". Installed copies update from their own channel.
.PARAMETER Notes        Markdown file with release notes (shown by `sdm-cli update check` and the update RPC).
.PARAMETER PreviousFeed URL or folder of the published feed. The latest release is fetched into OutDir first so a delta package can be built.
.PARAMETER Sign         Sign every exe (sdm, sdm-ui, sdm-host, sdm-cli, sdm-mcp, Update.exe) and Setup.exe. Needs one of:
.PARAMETER CertFile     .pfx file (with -CertPassword, or $env:SDM_CERT_PASSWORD).
.PARAMETER CertThumbprint  SHA-1 thumbprint of a certificate in the user's/machine's store (e.g. on a hardware token).
.PARAMETER AzureSigningMetadata  metadata.json for Azure Artifact Signing (Endpoint, CodeSigningAccountName, CertificateProfileName).
                        Credentials come from the environment (az login, or AZURE_CLIENT_ID / AZURE_TENANT_ID / AZURE_CLIENT_SECRET).
.PARAMETER SignTemplate Any other signing command; {{file}} is replaced by the file(s) to sign.
.PARAMETER TimestampUrl RFC 3161 timestamp server for -CertFile / -CertThumbprint.
.PARAMETER SkipBuild    Pack what is already in target\release and extension\dist.

.EXAMPLE
  scripts\package.ps1
.EXAMPLE
  scripts\package.ps1 -Version 0.7.0 -Notes notes.md -PreviousFeed https://example.com/sdm/updates -Sign -AzureSigningMetadata C:\keys\metadata.json
#>
param(
  [string]$Version,
  [string]$Channel = "win",
  [string]$Notes,
  [string]$OutDir,
  [string]$PreviousFeed,
  [switch]$Sign,
  [string]$CertFile,
  [string]$CertPassword = $env:SDM_CERT_PASSWORD,
  [string]$CertThumbprint,
  [string]$AzureSigningMetadata,
  [string]$SignTemplate,
  [string]$TimestampUrl = "http://timestamp.digicert.com",
  [switch]$SkipBuild
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

# Velopack app id: names the install folder (%LOCALAPPDATA%\<id>) and the Settings > Apps entry.
# Must differ from the data folder name (%LOCALAPPDATA%\SuperDownloadManager): uninstalling
# deletes the install folder, and user data has to survive that.
$PackId = "SuperDownloadManager.App"
$Title = "Super Download Manager"
$Authors = "Super Download Manager"
$Exes = "sdm.exe", "sdm-ui.exe", "sdm-host.exe", "sdm-cli.exe", "sdm-mcp.exe", "sdm-torrent.exe"

# Run a native command; fail on its exit code, not on what it prints to stderr (Windows
# PowerShell turns redirected stderr lines into errors, which "Stop" would make fatal).
function Invoke-Native([string]$what, [scriptblock]$cmd) {
  $ErrorActionPreference = "Continue"
  & $cmd
  if ($LASTEXITCODE -ne 0) { throw "$what failed (exit code $LASTEXITCODE)" }
}

# An .ico holding the extension's PNG icons (ICO allows PNG entries); same as install-dev.ps1.
function New-SdmIcon([string]$path) {
  $sizes = 16, 32, 48, 128
  $pngs = $sizes | ForEach-Object { , [IO.File]::ReadAllBytes("$root\extension\src\icons\icon$_.png") }
  $ico = New-Object IO.MemoryStream
  $w = New-Object IO.BinaryWriter $ico
  $w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$sizes.Count)
  $offset = 6 + 16 * $sizes.Count
  for ($i = 0; $i -lt $sizes.Count; $i++) {
    $w.Write([byte]$sizes[$i]); $w.Write([byte]$sizes[$i]); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([uint16]1); $w.Write([uint16]32); $w.Write([uint32]$pngs[$i].Length); $w.Write([uint32]$offset)
    $offset += $pngs[$i].Length
  }
  foreach ($p in $pngs) { $w.Write([byte[]]$p) }
  $w.Flush()
  [IO.File]::WriteAllBytes($path, $ico.ToArray())
}

Push-Location $root
try {
  # ---- tools ------------------------------------------------------------------------------
  if (-not (Get-Command dotnet -ErrorAction SilentlyContinue)) {
    throw "The .NET SDK (8 or newer) is needed for Velopack's packer (vpk). Install it with:  winget install Microsoft.DotNet.SDK.8  then run this script again."
  }
  $ErrorActionPreference = "Continue"
  $sdks = & dotnet --list-sdks 2>$null
  $ErrorActionPreference = "Stop"
  if (-not $sdks) {
    throw "dotnet is installed but has no SDK (only a runtime). Install the .NET SDK 8 or newer:  winget install Microsoft.DotNet.SDK.8"
  }
  Invoke-Native "dotnet tool restore (vpk)" { dotnet tool restore }
  $vpk = { dotnet vpk @args }

  if (-not $Version) {
    $Version = (Select-String -Path "$root\Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
  }
  if ($Version -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$') { throw "Version '$Version' is not SemVer (e.g. 0.7.0 or 0.7.0-beta.1)" }
  if (-not $OutDir) { $OutDir = Join-Path $root "dist" }
  $OutDir = [IO.Path]::GetFullPath($OutDir)
  New-Item -ItemType Directory -Force $OutDir | Out-Null

  # ---- signing parameters (checked before the long build) -----------------------------------
  # Passed to vpk through its environment variables: no command-line quoting trouble
  # (Windows PowerShell mangles embedded quotes) and the password stays off the command line.
  $signEnv = @{}
  if ($Sign) {
    $ways = @($CertFile, $CertThumbprint, $AzureSigningMetadata, $SignTemplate) | Where-Object { $_ }
    if ($ways.Count -ne 1) {
      throw "-Sign needs exactly one of -CertFile, -CertThumbprint, -AzureSigningMetadata or -SignTemplate (see docs\RELEASING.md)"
    }
    if ($CertFile) {
      if (-not (Test-Path $CertFile)) { throw "certificate file not found: $CertFile" }
      if (-not $CertPassword) { throw "-CertFile needs -CertPassword (or `$env:SDM_CERT_PASSWORD)" }
      $signEnv.VPK_SIGN_PARAMS = "/fd sha256 /td sha256 /tr $TimestampUrl /f `"$((Resolve-Path $CertFile).Path)`" /p `"$CertPassword`""
    } elseif ($CertThumbprint) {
      $signEnv.VPK_SIGN_PARAMS = "/fd sha256 /td sha256 /tr $TimestampUrl /sha1 $CertThumbprint"
    } elseif ($AzureSigningMetadata) {
      if (-not (Test-Path $AzureSigningMetadata)) { throw "Azure signing metadata not found: $AzureSigningMetadata" }
      $signEnv.VPK_AZURE_TRUSTED_SIGN_FILE = (Resolve-Path $AzureSigningMetadata).Path
    } else {
      $signEnv.VPK_SIGN_TEMPLATE = $SignTemplate
    }
  } else {
    Write-Host "Not signing (no -Sign). Windows SmartScreen will warn about the installer; fine for testing, not for public releases." -ForegroundColor Yellow
  }

  # ---- build ----------------------------------------------------------------------------------
  if (-not $SkipBuild) {
    Invoke-Native "cargo build" { cargo build --release --locked -p sdm-service -p sdm-ui -p sdm-host -p sdm-cli -p sdm-mcp -p sdm-torrent-sidecar }
    Invoke-Native "extension build" { node extension\build.mjs }
  }
  foreach ($exe in $Exes) {
    if (-not (Test-Path "target\release\$exe")) { throw "target\release\$exe is missing (run without -SkipBuild)" }
  }

  # ---- stage the app folder (becomes %LOCALAPPDATA%\$PackId\current) --------------------------
  $stage = Join-Path $root "target\package\$Version"
  if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
  New-Item -ItemType Directory -Force $stage | Out-Null
  foreach ($exe in $Exes) { Copy-Item "target\release\$exe" $stage }
  # The torrent sidecar's C++ runtime, app-local (allowed by the VC++ redistributable licence).
  $vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -property installationPath 2>$null
  $crt = Get-ChildItem "$vs\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT" -Directory -ErrorAction SilentlyContinue | Sort-Object FullName | Select-Object -Last 1
  if (-not $crt) { throw "VC++ runtime DLLs not found (needed by sdm-torrent.exe): install the Visual Studio C++ workload" }
  foreach ($dll in "msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll") { Copy-Item (Join-Path $crt.FullName $dll) $stage }
  New-SdmIcon (Join-Path $stage "sdm.ico")
  # Unpacked extension for "Load unpacked" until the store listings exist (ROADMAP 7.6).
  foreach ($t in "chromium", "firefox") {
    Copy-Item -Recurse "extension\dist\$t" (Join-Path $stage "extension\$t")
  }
  Copy-Item README.md $stage

  # Extension zips for the store uploads (manifest.json at the zip root, "/" separators:
  # Compress-Archive in Windows PowerShell writes "\", which the stores reject).
  Add-Type -AssemblyName System.IO.Compression.FileSystem
  foreach ($t in "chromium", "firefox") {
    $zip = Join-Path $OutDir "sdm-extension-$t-$Version.zip"
    if (Test-Path $zip) { Remove-Item $zip }
    # dist\store-*: the store build (no YouTube downloads, store policy).
    [IO.Compression.ZipFile]::CreateFromDirectory((Resolve-Path "extension\dist\store-$t").Path, $zip)
  }

  # ---- previous release, for a delta package -------------------------------------------------
  if ($PreviousFeed) {
    if ($PreviousFeed -match '^https?://') {
      if ($PreviousFeed -match '^https://github\.com/') {
        Invoke-Native "vpk download github" { & $vpk download github --repoUrl $PreviousFeed --channel $Channel --outputDir $OutDir }
      } else {
        Invoke-Native "vpk download http" { & $vpk download http --url $PreviousFeed --channel $Channel --outputDir $OutDir }
      }
    } else {
      Invoke-Native "vpk download local" { & $vpk download local --path $PreviousFeed --channel $Channel --outputDir $OutDir }
    }
  }

  # ---- pack -------------------------------------------------------------------------------------
  $packArgs = @(
    "pack", "--skip-updates",
    "--packId", $PackId, "--packVersion", $Version, "--packDir", $stage,
    "--packTitle", $Title, "--packAuthors", $Authors,
    "--mainExe", "sdm.exe", "--icon", (Join-Path $stage "sdm.ico"),
    "--runtime", "win-x64", "--channel", $Channel, "--outputDir", $OutDir,
    # sdm.exe makes its own Start-menu shortcut (with --show, the icon and the toast AUMID)
    # in its install hook; see apps\sdm-service\src\install.rs.
    "--shortcuts", "None"
  )
  if ($Notes) { $packArgs += "--releaseNotes", (Resolve-Path $Notes).Path }
  foreach ($k in $signEnv.Keys) { Set-Item "env:$k" $signEnv[$k] }
  try {
    Invoke-Native "vpk pack" { & $vpk @packArgs }
  } finally {
    foreach ($k in $signEnv.Keys) { Remove-Item "env:$k" -ErrorAction SilentlyContinue }
  }

  if ($Sign) {
    # vpk signs with its bundled signtool; check the results with it as well.
    $signtool = Get-ChildItem "$env:USERPROFILE\.nuget\packages\vpk\*\vendor\signing\signtool.exe" -ErrorAction SilentlyContinue | Select-Object -Last 1
    if ($signtool) {
      $setup = Get-ChildItem $OutDir -Filter "*-Setup.exe" | Select-Object -First 1
      foreach ($f in @($setup.FullName) + ($Exes | ForEach-Object { Join-Path $stage $_ })) {
        Invoke-Native "signature check of $f" { & $signtool.FullName verify /pa /q $f }
      }
      Write-Host "Signatures verified."
    }
  }

  # ---- checksums --------------------------------------------------------------------------------
  $sums = Get-ChildItem $OutDir -File | Where-Object { $_.Name -ne "SHA256SUMS.txt" } | Sort-Object Name | ForEach-Object {
    "{0}  {1}" -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower(), $_.Name
  }
  Set-Content -Path (Join-Path $OutDir "SHA256SUMS.txt") -Value $sums -Encoding ascii

  Write-Host ""
  Write-Host "Release $Version ($Channel) is in $OutDir" -ForegroundColor Green
  Get-ChildItem $OutDir -File | Sort-Object Name | ForEach-Object { Write-Host ("  {0,-55} {1,10:N0} KB" -f $_.Name, ($_.Length / 1KB)) }
  Write-Host "Next: upload the folder to the update feed, then scripts\update-manifests.ps1 for winget/Scoop (docs\RELEASING.md)."
} finally { Pop-Location }
