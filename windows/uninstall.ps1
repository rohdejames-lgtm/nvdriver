<#
.SYNOPSIS
  Removes the V100 HBM unlock: stops the startup task and watchdog, puts the
  stock memory clock back, and removes the v100bar0 kernel service.
  Run from an elevated PowerShell. Files under the install folder are kept.
#>
param([string]$InstallDir = (Join-Path $env:ProgramFiles 'V100Unlock'))
$ErrorActionPreference = 'Continue'

if (Get-ScheduledTask -TaskName 'V100 HBM Unlock' -ErrorAction SilentlyContinue) {
    Stop-ScheduledTask -TaskName 'V100 HBM Unlock'
    Unregister-ScheduledTask -TaskName 'V100 HBM Unlock' -Confirm:$false
    Write-Host 'Scheduled task removed.'
}
$exe = Join-Path $InstallDir 'v100-unlock.exe'
if ((Test-Path $exe) -and (Get-Service v100bar0 -ErrorAction SilentlyContinue)) {
    & sc.exe start v100bar0 *> $null
    & $exe restore
    Write-Host "restore exit $LASTEXITCODE (0 = at stock; 2 = was already at stock)"
}
& sc.exe stop v100bar0 | Out-Host
& sc.exe delete v100bar0 | Out-Host
Write-Host 'If you no longer need test signing: bcdedit /set testsigning off, then reboot.'
