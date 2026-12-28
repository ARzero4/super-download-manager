<#
.SYNOPSIS
  Remove the per-user SDM install made by install-dev.ps1.
  Keeps your download history/settings in %LOCALAPPDATA%\SuperDownloadManager unless -RemoveData.
#>
param([switch]$RemoveData)
$dest = Join-Path $env:LOCALAPPDATA "Programs\SuperDownloadManager"
if (Test-Path "$dest\sdm-cli.exe") { & "$dest\sdm-cli.exe" quit 2>$null | Out-Null; Start-Sleep -Milliseconds 800 }
if (Test-Path "$dest\sdm-host.exe") { & "$dest\sdm-host.exe" --unregister }
Get-Process sdm, sdm-ui, sdm-host, sdm-torrent -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$dest*" } | Stop-Process -Force
Remove-Item (Join-Path ([Environment]::GetFolderPath("Programs")) "Super Download Manager.lnk") -ErrorAction SilentlyContinue
foreach ($k in "HKCU:\Software\Classes\magnet", "HKCU:\Software\Classes\SuperDownloadManager.torrent", "HKCU:\Software\Classes\sdm-toast") {
  $cmd = (Get-Item "$k\shell\open\command" -ErrorAction SilentlyContinue).GetValue("")
  if ($cmd -and $cmd -like "*$dest*") { Remove-Item -Recurse -Force $k -ErrorAction SilentlyContinue }
}
if ((Get-Item "HKCU:\Software\Classes\.torrent" -ErrorAction SilentlyContinue).GetValue("") -eq "SuperDownloadManager.torrent" -and -not (Test-Path "HKCU:\Software\Classes\SuperDownloadManager.torrent")) {
  Remove-Item -Force "HKCU:\Software\Classes\.torrent" -ErrorAction SilentlyContinue
}
Remove-Item "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\SuperDownloadManager" -Recurse -ErrorAction SilentlyContinue
Remove-ItemProperty "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run" SuperDownloadManager -ErrorAction SilentlyContinue
Remove-Item -Recurse -Force $dest -ErrorAction SilentlyContinue
if ($RemoveData) { Remove-Item -Recurse -Force (Join-Path $env:LOCALAPPDATA "SuperDownloadManager") -ErrorAction SilentlyContinue }
Write-Host "SDM uninstalled."
