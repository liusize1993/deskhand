param([switch]$Uninstall)

$ErrorActionPreference = 'Stop'
$installDir = Join-Path $env:LOCALAPPDATA 'Programs\deskhand'
$exePath = Join-Path $installDir 'deskhand.exe'
$taskName = 'DeskHand'

if ($Uninstall) {
    $ErrorActionPreference = 'Continue'; schtasks /Delete /TN $taskName /F 2>$null | Out-Null; $ErrorActionPreference = 'Stop'
    Get-Process deskhand -ErrorAction SilentlyContinue | Stop-Process -Force
    Remove-Item $installDir -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host 'DeskHand uninstalled. Data folder %LOCALAPPDATA%\DeskHand kept; delete it manually if you want it gone.'
    exit 0
}

$source = Join-Path $PSScriptRoot 'deskhand.exe'
if (-not (Test-Path $source)) {
    throw "deskhand.exe not found next to install.ps1. Download it from the GitHub release first."
}
New-Item -ItemType Directory -Force -Path $installDir | Out-Null
Get-Process deskhand -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300
Copy-Item $source $exePath -Force

# Start in the interactive desktop session at every logon.
$ErrorActionPreference = 'Continue'; schtasks /Delete /TN $taskName /F 2>$null | Out-Null; $ErrorActionPreference = 'Stop'
schtasks /Create /TN $taskName /TR "`"$exePath`"" /SC ONLOGON /IT /F | Out-Null
schtasks /Run /TN $taskName | Out-Null
Start-Sleep -Seconds 2

$ready = Join-Path $env:LOCALAPPDATA 'DeskHand\ready.txt'
if (Test-Path $ready) {
    Write-Host "DeskHand installed and running:"
    Get-Content $ready
    $ts = Join-Path $env:LOCALAPPDATA 'DeskHand\tailscale.txt'
    if (Test-Path $ts) { Write-Host "Tailscale HTTP:"; Get-Content $ts }
} else {
    Write-Host 'DeskHand installed; it will start at next logon (ready.txt not seen yet).'
}
