<#
.SYNOPSIS
  Runs at Windows startup (scheduled task "V100 HBM Unlock", as SYSTEM):
  raises the Tesla V100's HBM2 memory clock, then watches its ECC counters and
  puts stock clocks back on the first sign of trouble.

.DESCRIPTION
  1. Skips everything if the trip file exists (a previous run saw ECC errors).
  2. Starts the v100bar0 helper and waits for NVIDIA's driver to list the V100.
  3. Optionally raises the application clocks through nvidia-smi (NVIDIA's own
     limits: 877 MHz memory, up to 1380 MHz core on V100 PCIe).
  4. Runs v100-unlock apply at the configured NDIV. Every safety check of the
     tool applies; on any failure the card is left at, or put back to, stock.
  5. Watchdog: every 30 s reads the V100's volatile ECC counters. Any new
     corrected or uncorrected error, or a pending page retirement, runs
     v100-unlock restore and writes the trip file so later boots stay at stock.
     It also logs every 10 min whether the clock is still raised.

  All output goes to <InstallDir>\logs\v100-<date>.log.
#>
param(
    [string]$InstallDir = $PSScriptRoot,
    [ValidateRange(66, 82)][int]$Ndiv = 78,
    [int]$CoreMHz = 0,
    [int]$WatchSeconds = 30
)
$ErrorActionPreference = 'Continue'
$exe = Join-Path $InstallDir 'v100-unlock.exe'
$logDir = Join-Path $InstallDir 'logs'
$trip = Join-Path $InstallDir 'ECC_TRIPPED.txt'
New-Item -ItemType Directory -Force -Path $logDir | Out-Null
$log = Join-Path $logDir ("v100-{0:yyyyMMdd}.log" -f (Get-Date))

function Log([string]$text) {
    $line = '{0:yyyy-MM-dd HH:mm:ss}  {1}' -f (Get-Date), $text
    Add-Content -Path $log -Value $line
}

function Unlock([string[]]$arguments) {
    $output = & $exe @arguments 2>&1 | Out-String
    $code = $LASTEXITCODE
    Log ("v100-unlock {0} -> exit {1}`r`n{2}" -f ($arguments -join ' '), $code, $output.TrimEnd())
    return $code
}

function Find-V100 {
    $rows = & nvidia-smi --query-gpu=pci.bus_id,name --format=csv,noheader 2>$null
    foreach ($row in $rows) {
        $parts = $row -split ',\s*', 2
        if ($parts.Count -eq 2 -and $parts[1] -match 'V100') { return $parts[0].Trim() }
    }
    return $null
}

function Read-Ecc([string]$id) {
    $q = 'ecc.errors.corrected.volatile.total,ecc.errors.uncorrected.volatile.total,retired_pages.pending'
    $row = & nvidia-smi "--id=$id" "--query-gpu=$q" --format=csv,noheader,nounits 2>$null | Select-Object -First 1
    if (-not $row) { return $null }
    $f = $row -split ',\s*'
    if ($f.Count -lt 3) { return $null }
    $corrected = 0L; $uncorrected = 0L
    if (-not [int64]::TryParse($f[0].Trim(), [ref]$corrected) -or
        -not [int64]::TryParse($f[1].Trim(), [ref]$uncorrected)) { return $null }
    return [pscustomobject]@{ Corrected = $corrected; Uncorrected = $uncorrected; Pending = $f[2].Trim() }
}

Log "---- startup: NDIV $Ndiv ($([math]::Round(13.5 * $Ndiv, 1)) MHz), core $CoreMHz MHz"
if (Test-Path $trip) {
    Log "trip file present ($trip): staying at stock clocks. Delete it to re-enable."
    exit 0
}

& sc.exe start v100bar0 *> $null
$id = $null
for ($i = 0; $i -lt 24 -and -not $id; $i++) {
    $id = Find-V100
    if (-not $id) { Start-Sleep -Seconds 5 }
}
if (-not $id) { Log 'no Tesla V100 visible to nvidia-smi after 2 minutes: nothing done'; exit 2 }
Log "Tesla V100 at $id"

$before = Read-Ecc $id
if (-not $before) { Log 'cannot read ECC counters: refusing to overclock without the watchdog'; exit 2 }
Log ("ECC before: corrected {0}, uncorrected {1}, pending retirement {2}" -f $before.Corrected, $before.Uncorrected, $before.Pending)
if ($before.Uncorrected -gt 0 -or $before.Pending -match 'Yes') {
    Log 'uncorrected errors or a pending page retirement already this boot: staying at stock'
    exit 2
}

if ($CoreMHz -gt 0) {
    $out = & nvidia-smi "--id=$id" -ac "877,$CoreMHz" 2>&1 | Out-String
    Log "nvidia-smi -ac 877,$CoreMHz -> exit $LASTEXITCODE $($out.Trim())"
}

$applyArgs = if ($Ndiv -eq 78) { @('apply') } else { @('apply', '--ndiv', "$Ndiv") }
$code = Unlock $applyArgs
if ($code -ne 0) {
    Log 'apply did not reach the target: no watchdog needed, card is at its previous clock'
    if ($code -eq 4) {
        Set-Content -Path $trip -Value "$(Get-Date): v100-unlock reported an unknown card state (exit 4). Power-cycle, then delete this file."
    }
    exit $code
}

$last = $before
$tick = 0
while ($true) {
    Start-Sleep -Seconds $WatchSeconds
    $tick++
    $now = Read-Ecc $id
    if (-not $now) {
        Log 'ECC counters unreadable: restoring stock clocks as a precaution'
        Unlock @('restore') | Out-Null
        exit 3
    }
    if ($now.Corrected -gt $last.Corrected -or $now.Uncorrected -gt $last.Uncorrected -or $now.Pending -match 'Yes') {
        Log ("ECC change: corrected {0} -> {1}, uncorrected {2} -> {3}, pending {4}" -f `
            $last.Corrected, $now.Corrected, $last.Uncorrected, $now.Uncorrected, $now.Pending)
        Unlock @('restore') | Out-Null
        Set-Content -Path $trip -Value ("{0}: ECC errors at NDIV {1} (corrected {2}, uncorrected {3}). Memory overclock disabled. Try a lower NDIV, then delete this file." -f `
            (Get-Date), $Ndiv, $now.Corrected, $now.Uncorrected)
        exit 3
    }
    if ($tick % [math]::Max(1, [int](600 / $WatchSeconds)) -eq 0) {
        Unlock @('status') | Out-Null
    }
}
