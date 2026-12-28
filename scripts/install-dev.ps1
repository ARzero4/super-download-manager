<#
.SYNOPSIS
  Build SDM and install it for the current user (no admin rights needed).

  - Builds release binaries and copies them to %LOCALAPPDATA%\Programs\SuperDownloadManager
  - Registers the native-messaging host for Chrome, Edge, Brave, Chromium, Opera, Vivaldi, Firefox (HKCU)
  - Builds the browser extension into extension\dist\{chromium,firefox}
  - Adds a Start menu entry and an entry in Settings > Apps (uninstall from there)
  - Optionally starts SDM with Windows (-Autostart); -NoLaunch installs without starting it

  Undo with scripts\uninstall-dev.ps1.
#>
param([switch]$Autostart, [switch]$NoLaunch)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$dest = Join-Path $env:LOCALAPPDATA "Programs\SuperDownloadManager"

# Copy a runtime DLL unless the same file is already there (a running SDM locks it).
function Copy-SdmRuntime($from, $to) {
  if ((Test-Path $to) -and (Get-FileHash $from).Hash -eq (Get-FileHash $to).Hash) { return }
  Copy-Item $from $to -Force
}

Push-Location $root
try {
  cargo build --release -p sdm-service -p sdm-ui -p sdm-host -p sdm-cli -p sdm-mcp
  if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
  # Torrent engine (libtorrent sidecar). Without libtorrent installed it builds as a stub
  # that reports torrents as unavailable; see docs/adr/0003-torrent-backend.md.
  # Built before SDM is stopped: during a long build the browser's native host can start
  # SDM again, and the running copy then locks the files we are about to replace.
  cargo build --release -p sdm-torrent-sidecar
  $sidecar = $LASTEXITCODE -eq 0

  # Stop a running copy so its files can be replaced.
  # Not running is fine: native stderr must not abort the script (PowerShell 5.1 + Stop).
  if (Test-Path "$dest\sdm-cli.exe") {
    $ErrorActionPreference = "Continue"
    & "$dest\sdm-cli.exe" quit *> $null
    $ErrorActionPreference = "Stop"
    Start-Sleep -Milliseconds 800
  }
  # The browser keeps its native host running; it starts a new one on its next message.
  Get-Process sdm, sdm-ui, sdm-host, sdm-torrent -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$dest*" } | Stop-Process -Force
  Start-Sleep -Milliseconds 300

  New-Item -ItemType Directory -Force $dest | Out-Null
  foreach ($exe in "sdm.exe", "sdm-ui.exe", "sdm-host.exe", "sdm-cli.exe", "sdm-mcp.exe") {
    Copy-Item "target\release\$exe" $dest -Force
  }
  if ($sidecar) {
    Copy-Item "target\release\sdm-torrent.exe" $dest -Force
    # Its C++ runtime, app-local (allowed by the VC++ redistributable licence).
    $vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -property installationPath 2>$null
    $crt = Get-ChildItem "$vs\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT" -Directory -ErrorAction SilentlyContinue | Sort-Object FullName | Select-Object -Last 1
    if ($crt) { foreach ($dll in "msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll") { Copy-SdmRuntime (Join-Path $crt.FullName $dll) (Join-Path $dest $dll) } }
    else { Write-Warning "VC++ runtime DLLs not found; sdm-torrent.exe needs the Visual C++ redistributable." }
  }
  & "$dest\sdm-host.exe" --register
  Copy-Item "scripts\uninstall-dev.ps1" "$dest\uninstall.ps1" -Force

  # App icon: an .ico holding the extension's PNG icons (ICO allows PNG entries).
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
  [IO.File]::WriteAllBytes("$dest\sdm.ico", $ico.ToArray())

  # Open magnet: links and .torrent files with SDM (per user; Windows may ask to confirm).
  $open = "`"$dest\sdm.exe`" `"%1`""
  foreach ($k in "HKCU:\Software\Classes\magnet\shell\open\command", "HKCU:\Software\Classes\SuperDownloadManager.torrent\shell\open\command") {
    New-Item -Force $k | Out-Null
    Set-Item $k $open
  }
  Set-Item "HKCU:\Software\Classes\magnet" "URL:Magnet link"
  New-ItemProperty "HKCU:\Software\Classes\magnet" "URL Protocol" -Value "" -Force | Out-Null
  Set-Item "HKCU:\Software\Classes\SuperDownloadManager.torrent" "Torrent file"
  New-Item -Force "HKCU:\Software\Classes\.torrent" | Out-Null
  Set-Item "HKCU:\Software\Classes\.torrent" "SuperDownloadManager.torrent"
  foreach ($k in "HKCU:\Software\Classes\magnet\DefaultIcon", "HKCU:\Software\Classes\SuperDownloadManager.torrent\DefaultIcon") {
    New-Item -Force $k | Out-Null
    Set-Item $k "`"$dest\sdm.exe`",0"
  }
  # Explorer caches file-type icons; tell it they changed.
  Add-Type -Namespace Sdm -Name Shell -MemberDefinition '[DllImport("shell32.dll")] public static extern void SHChangeNotify(int e, uint f, IntPtr a, IntPtr b);'
  [Sdm.Shell]::SHChangeNotify(0x08000000, 0, [IntPtr]::Zero, [IntPtr]::Zero)

  # Start menu entry.
  $programs = [Environment]::GetFolderPath("Programs")
  $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut((Join-Path $programs "Super Download Manager.lnk"))
  $lnk.TargetPath = "$dest\sdm.exe"
  $lnk.Arguments = "--show"
  $lnk.WorkingDirectory = $dest
  $lnk.IconLocation = "$dest\sdm.ico,0"
  $lnk.Description = "Super Download Manager"
  $lnk.Save()

  # Settings > Apps entry (per user, no admin).
  $version = (Select-String -Path "$root\Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
  $key = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\SuperDownloadManager"
  New-Item -Force $key | Out-Null
  $kb = [int]((Get-ChildItem $dest -File | Measure-Object Length -Sum).Sum / 1KB)
  $values = @{
    DisplayName = "Super Download Manager"; DisplayVersion = $version; DisplayIcon = "$dest\sdm.ico"
    InstallLocation = $dest; Publisher = "Super Download Manager"
    UninstallString = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$dest\uninstall.ps1`""
  }
  foreach ($k in $values.Keys) { Set-ItemProperty $key $k $values[$k] }
  foreach ($k in "NoModify", "NoRepair") { New-ItemProperty $key $k -PropertyType DWord -Value 1 -Force | Out-Null }
  New-ItemProperty $key EstimatedSize -PropertyType DWord -Value $kb -Force | Out-Null

  node extension\build.mjs

  if ($Autostart) {
    Set-ItemProperty "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run" SuperDownloadManager "`"$dest\sdm.exe`""
    Write-Host "SDM will start with Windows."
  }
  if (-not $NoLaunch) { Start-Process "$dest\sdm.exe" -ArgumentList "--show" }

  Write-Host ""
  Write-Host "Installed to $dest"
  Write-Host "Load the browser extension:"
  Write-Host "  Chrome/Edge/Brave: open chrome://extensions (edge://extensions), enable Developer mode,"
  Write-Host "                     'Load unpacked' -> $root\extension\dist\chromium"
  Write-Host "  Firefox:           about:debugging -> This Firefox -> Load Temporary Add-on ->"
  Write-Host "                     $root\extension\dist\firefox\manifest.json"
} finally { Pop-Location }
