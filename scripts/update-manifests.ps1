<#
.SYNOPSIS
  Fill the winget and Scoop manifest templates (packaging\) from a release packed into dist\
  by scripts\package.ps1. Writes:
    dist\winget\manifests\s\SuperDownloadManager\SDM\<version>\*.yaml   (layout of microsoft/winget-pkgs)
    dist\scoop\sdm.json
  Nothing is submitted; see docs\RELEASING.md.

.PARAMETER BaseUrl   URL of the folder users download Setup.exe and the portable zip from,
                     e.g. https://github.com/<you>/<repo>/releases/download/v0.7.0
.PARAMETER Version   Default: the version of the newest *-full.nupkg in -Dist.
.PARAMETER Homepage  Project page shown by winget/Scoop.
.PARAMETER ReleaseNotesUrl  Default: -Homepage.
.PARAMETER Dist      Default: dist\
#>
param(
  [Parameter(Mandatory = $true)][string]$BaseUrl,
  [string]$Version,
  [string]$Homepage = "https://example.invalid/super-download-manager",
  [string]$ReleaseNotesUrl,
  [string]$Dist
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$PackId = "SuperDownloadManager.App"
if (-not $Dist) { $Dist = Join-Path $root "dist" }
$BaseUrl = $BaseUrl.TrimEnd("/")
if (-not $ReleaseNotesUrl) { $ReleaseNotesUrl = $Homepage }

if (-not $Version) {
  $full = Get-ChildItem $Dist -Filter "$PackId-*-full.nupkg" |
    ForEach-Object { [pscustomobject]@{ File = $_; V = $_.Name.Substring($PackId.Length + 1) -replace '-full\.nupkg$', '' } } |
    Sort-Object { [version](($_.V -split '-')[0]) }, V | Select-Object -Last 1
  if (-not $full) { throw "no $PackId-*-full.nupkg in $($Dist): run scripts\package.ps1 first" }
  $Version = $full.V
}

# Velopack names the installer and portable zip by channel, not version: take the files
# that belong to this pack (they sit next to its full package).
$setup = Get-ChildItem $Dist -Filter "$PackId-*-Setup.exe" | Select-Object -First 1
$portable = Get-ChildItem $Dist -Filter "$PackId-*-Portable.zip" | Select-Object -First 1
if (-not $setup -or -not $portable) { throw "Setup.exe or Portable.zip missing in $Dist" }
$hash = { param($f) (Get-FileHash $f.FullName -Algorithm SHA256).Hash }

$values = @{
  "{{VERSION}}"           = $Version
  "{{INSTALLER_URL}}"     = "$BaseUrl/$($setup.Name)"
  "{{INSTALLER_SHA256}}"  = (& $hash $setup)
  "{{PORTABLE_URL}}"      = "$BaseUrl/$($portable.Name)"
  "{{PORTABLE_SHA256}}"   = (& $hash $portable).ToLower()
  "{{RELEASE_DATE}}"      = (Get-Date $setup.LastWriteTime -Format "yyyy-MM-dd")
  "{{HOMEPAGE}}"          = $Homepage
  "{{RELEASE_NOTES_URL}}" = $ReleaseNotesUrl
}
function Expand-Template([string]$text) {
  foreach ($k in $values.Keys) { $text = $text.Replace($k, $values[$k]) }
  if ($text -match '\{\{[A-Z_]+\}\}') { throw "unfilled placeholder $($Matches[0])" }
  $text
}
$utf8 = New-Object Text.UTF8Encoding $false

# winget: keep the schema line, drop the template notes at the top.
$wingetOut = Join-Path $Dist "winget\manifests\s\SuperDownloadManager\SDM\$Version"
New-Item -ItemType Directory -Force $wingetOut | Out-Null
foreach ($t in Get-ChildItem "$root\packaging\winget" -Filter "*.yaml") {
  $lines = [IO.File]::ReadAllLines($t.FullName) | Where-Object { $_ -notmatch '^#(?! yaml-language-server)' }
  [IO.File]::WriteAllText((Join-Path $wingetOut $t.Name), (Expand-Template (($lines -join "`n") + "`n")), $utf8)
}

# Scoop
$scoopOut = Join-Path $Dist "scoop"
New-Item -ItemType Directory -Force $scoopOut | Out-Null
$scoop = Expand-Template ([IO.File]::ReadAllText("$root\packaging\scoop\sdm.json"))
$null = $scoop | ConvertFrom-Json  # must still be valid JSON
[IO.File]::WriteAllText((Join-Path $scoopOut "sdm.json"), $scoop, $utf8)

Write-Host "winget: $wingetOut"
Write-Host "scoop:  $scoopOut\sdm.json"
Write-Host "Version $Version, installer $($values['{{INSTALLER_URL}}'])"
