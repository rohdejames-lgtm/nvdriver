<#
.SYNOPSIS
  Installs the V100 HBM unlock on this PC. Run from an elevated PowerShell.

.DESCRIPTION
  Step 1 (default): copies v100bar0.sys and v100-unlock.exe from .\out into
  -InstallDir, registers the helper as an on-demand kernel service, starts it,
  and runs a read-only `v100-unlock status`. Nothing is overclocked.

  Step 2 (-EnableAtStartup): after you have tried `v100-unlock apply` by hand
  and are happy, registers the scheduled task "V100 HBM Unlock" that runs
  v100-startup.ps1 as SYSTEM one minute after every boot.

  Requires Windows test signing (bcdedit /set testsigning on, then reboot),
  because v100bar0.sys is signed with a local test certificate.
#>
param(
    [string]$InstallDir = (Join-Path $env:ProgramFiles 'V100Unlock'),
    [switch]$EnableAtStartup,
    [ValidateRange(66, 82)][int]$Ndiv = 78,
    [ValidateRange(0, 1380)][int]$CoreMHz = 0
)
$ErrorActionPreference = 'Stop'
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this from an elevated (Administrator) PowerShell.'
}
$options = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control' -Name SystemStartOptions).SystemStartOptions
if ($options -notmatch 'TESTSIGNING') {
    throw "Test signing is off. Run 'bcdedit /set testsigning on' in an elevated prompt, reboot, then run this again."
}

$out = Join-Path $PSScriptRoot 'out'
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
# The boot task runs files from here as SYSTEM, and the kernel service loads
# v100bar0.sys from here: only Administrators and SYSTEM may change them.
# Users keep read access (logs). Inherited "Modify for Authenticated Users"
# from the drive root is removed.
& icacls.exe $InstallDir /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX' /T /C /Q | Out-Null
if ($LASTEXITCODE -ne 0) { throw "icacls could not lock down $InstallDir ($LASTEXITCODE)" }
foreach ($f in 'v100bar0.sys', 'v100-unlock.exe') {
    if (-not (Test-Path (Join-Path $out $f))) { throw "missing $out\${f}: run build.ps1 first" }
}
$sys = Join-Path $InstallDir 'v100bar0.sys'

$svc = Get-Service v100bar0 -ErrorAction SilentlyContinue
if ($svc -and $svc.Status -eq 'Running') {
    & sc.exe stop v100bar0 | Out-Null
    Start-Sleep -Seconds 1
}
Copy-Item (Join-Path $out 'v100bar0.sys') $sys -Force
Copy-Item (Join-Path $out 'v100-unlock.exe') $InstallDir -Force
Copy-Item (Join-Path $PSScriptRoot 'v100-startup.ps1') $InstallDir -Force
Copy-Item (Join-Path $PSScriptRoot 'uninstall.ps1') $InstallDir -Force

if (-not $svc) {
    & sc.exe create v100bar0 type= kernel start= demand error= normal binPath= "$sys" DisplayName= 'V100 BAR0 helper (HBM clock)' | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "sc.exe create failed ($LASTEXITCODE)" }
} else {
    & sc.exe config v100bar0 binPath= "$sys" start= demand | Out-Host
}
& sc.exe start v100bar0 | Out-Host
if ((Get-Service v100bar0).Status -ne 'Running') { throw 'v100bar0 did not start: see the sc.exe output above' }

Write-Host "`nRead-only check:" -ForegroundColor Cyan
& (Join-Path $InstallDir 'v100-unlock.exe') status
Write-Host "(exit $LASTEXITCODE)"

if ($EnableAtStartup) {
    $script = Join-Path $InstallDir 'v100-startup.ps1'
    $arg = "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$script`" -InstallDir `"$InstallDir`" -Ndiv $Ndiv -CoreMHz $CoreMHz"
    $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $arg
    $trigger = New-ScheduledTaskTrigger -AtStartup
    $trigger.Delay = 'PT1M'
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable
    $runAs = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
    Register-ScheduledTask -TaskName 'V100 HBM Unlock' -Action $action -Trigger $trigger -Settings $settings -Principal $runAs -Force | Out-Null
    Write-Host "`nScheduled task 'V100 HBM Unlock' registered: NDIV $Ndiv ($([math]::Round(13.5 * $Ndiv, 1)) MHz) one minute after each boot, with the ECC watchdog." -ForegroundColor Green
    Write-Host "Logs: $InstallDir\logs. Start it now without rebooting: Start-ScheduledTask 'V100 HBM Unlock'"
}
