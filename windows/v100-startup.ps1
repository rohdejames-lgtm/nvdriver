<#
.SYNOPSIS
  Runs at Windows startup (scheduled task "V100 HBM Unlock", as SYSTEM):
  raises the Tesla V100 HBM2 memory clock, then watches ECC and puts stock
  clocks back on the first sign of trouble.

.DESCRIPTION
  1. Skips everything if the trip file exists (a previous run saw ECC errors).
  2. Starts the v100bar0 helper and waits for NVIDIA's driver to list the V100s.
  3. Optionally raises application clocks through nvidia-smi (NVIDIA's own
     limits: 877 MHz memory, up to 1380 MHz core on V100 PCIe).
  4. Runs v100-unlock apply at the configured NDIV. Every safety check of the
     tool applies; on any failure the cards are left at, or put back to, stock.
  5. Watchdog, for every V100: every WatchSeconds it reads the volatile ECC
     counters (each nvidia-smi call has a 20 s timeout). Any new corrected or
     uncorrected error, a pending page retirement, or counters that cannot be
     read (including a hung nvidia-smi) runs v100-unlock restore (up to 10
     tries), resets the core application clock if -CoreMHz set one, and
     writes the trip file so later boots stay at stock.
     Every 10 min it logs v100-unlock status.

  Output goes to <InstallDir>\logs\v100-<date>.log.
#>
param(
    [string]$InstallDir = $PSScriptRoot,
    [ValidateRange(66, 82)][int]$Ndiv = 78,
    [ValidateRange(0, 1380)][int]$CoreMHz = 0,
    [ValidateRange(5, 3600)][int]$WatchSeconds = 30
)
$ErrorActionPreference = 'Continue'
$exe = Join-Path $InstallDir 'v100-unlock.exe'
$logDir = Join-Path $InstallDir 'logs'
$trip = Join-Path $InstallDir 'ECC_TRIPPED.txt'
New-Item -ItemType Directory -Force -Path $logDir | Out-Null

function Log([string]$text) {
    $file = Join-Path $logDir ("v100-{0:yyyyMMdd}.log" -f (Get-Date))
    Add-Content -Path $file -Value ('{0:yyyy-MM-dd HH:mm:ss}  {1}' -f (Get-Date), $text)
}

# Runs a program with a timeout. Returns @{ Code; Output }; Code is $null on
# timeout or if it could not start (the process is killed on timeout).
function Invoke-Timed([string]$file, [string[]]$arguments, [int]$seconds = 20) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $file
    $psi.Arguments = ($arguments | ForEach-Object { if ($_ -match '\s') { '"' + $_ + '"' } else { $_ } }) -join ' '
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    try { $p = [System.Diagnostics.Process]::Start($psi) } catch { return @{ Code = $null; Output = "cannot start ${file}: $($_.Exception.Message)" } }
    $stdout = $p.StandardOutput.ReadToEndAsync()
    $stderr = $p.StandardError.ReadToEndAsync()
    if (-not $p.WaitForExit($seconds * 1000)) {
        try { $p.Kill() } catch {}
        return @{ Code = $null; Output = "timed out after $seconds s: $file $($psi.Arguments)" }
    }
    $p.WaitForExit()
    return @{ Code = $p.ExitCode; Output = ($stdout.Result + $stderr.Result).TrimEnd() }
}

function Unlock([string[]]$arguments) {
    $r = Invoke-Timed $exe $arguments 30
    Log ("v100-unlock {0} -> exit {1}`r`n{2}" -f ($arguments -join ' '), $(if ($null -eq $r.Code) { 'none' } else { $r.Code }), $r.Output)
    return $r.Code
}

# Restore stock clocks on every V100, retrying: a run in progress elsewhere
# holds the helper's single handle for a second or two.
function Restore-Stock {
    for ($i = 1; $i -le 10; $i++) {
        if ((Unlock @('restore')) -eq 0) { Log 'stock clocks restored'; return $true }
        Start-Sleep -Seconds 3
    }
    Log 'RESTORE FAILED after 10 tries: the memory clock may still be raised. A reboot returns stock clocks.'
    return $false
}

function Find-V100s {
    $r = Invoke-Timed 'nvidia-smi' @('--query-gpu=pci.bus_id,name', '--format=csv,noheader')
    if ($r.Code -ne 0) { return @() }
    $ids = @()
    foreach ($row in ($r.Output -split "`r?`n")) {
        $parts = $row -split ',\s*', 2
        if ($parts.Count -eq 2 -and $parts[1] -match 'V100') { $ids += $parts[0].Trim() }
    }
    return $ids
}

# Volatile ECC counters of one GPU, or $null if they cannot be read.
function Read-Ecc([string]$id) {
    $q = 'ecc.errors.corrected.volatile.total,ecc.errors.uncorrected.volatile.total,retired_pages.pending'
    $r = Invoke-Timed 'nvidia-smi' @("--id=$id", "--query-gpu=$q", '--format=csv,noheader,nounits')
    if ($r.Code -ne 0) { return $null }
    $f = (($r.Output -split "`r?`n")[0]) -split ',\s*'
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
$ids = @()
for ($i = 0; $i -lt 24 -and $ids.Count -eq 0; $i++) {
    $ids = @(Find-V100s)
    if ($ids.Count -eq 0) { Start-Sleep -Seconds 5 }
}
if ($ids.Count -eq 0) { Log 'no Tesla V100 visible to nvidia-smi after 2 minutes: nothing done'; exit 2 }
Log "Tesla V100s: $($ids -join ', ')"

$last = @{}
foreach ($id in $ids) {
    $e = Read-Ecc $id
    if (-not $e) { Log "cannot read ECC counters of ${id}: refusing to overclock without the watchdog"; exit 2 }
    Log ("{0} ECC before: corrected {1}, uncorrected {2}, pending retirement {3}" -f $id, $e.Corrected, $e.Uncorrected, $e.Pending)
    if ($e.Uncorrected -gt 0 -or $e.Pending -match 'Yes') {
        Log "${id}: uncorrected errors or a pending page retirement already this boot: staying at stock"
        exit 2
    }
    $last[$id] = $e
}

if ($CoreMHz -gt 0) {
    foreach ($id in $ids) {
        $r = Invoke-Timed 'nvidia-smi' @("--id=$id", '-ac', "877,$CoreMHz")
        Log "nvidia-smi --id=$id -ac 877,$CoreMHz -> exit $($r.Code) $($r.Output)"
    }
}

$applyArgs = if ($Ndiv -eq 78) { @('apply') } else { @('apply', '--ndiv', "$Ndiv") }
$code = Unlock $applyArgs
if ($code -ne 0) {
    Log 'apply did not reach the target: no watchdog needed, the cards are at their previous clock'
    if ($null -eq $code -or $code -eq 4) {
        Restore-Stock | Out-Null
        Set-Content -Path $trip -Value "$(Get-Date): apply ended in an unknown state (exit $code). Reboot, check the log, then delete this file."
    }
    exit 2
}

$statusEvery = [math]::Max(1, [int](600 / $WatchSeconds))
$tick = 0
while ($true) {
    Start-Sleep -Seconds $WatchSeconds
    $tick++
    foreach ($id in $ids) {
        $now = Read-Ecc $id
        $why = $null
        if (-not $now) {
            $why = "ECC counters of $id unreadable (nvidia-smi failed or hung)"
        } elseif ($now.Corrected -gt $last[$id].Corrected -or $now.Uncorrected -gt $last[$id].Uncorrected -or $now.Pending -match 'Yes') {
            $why = "ECC change on ${id}: corrected $($last[$id].Corrected) -> $($now.Corrected), uncorrected $($last[$id].Uncorrected) -> $($now.Uncorrected), pending $($now.Pending)"
        }
        if ($why) {
            Log $why
            $ok = Restore-Stock
            if ($CoreMHz -gt 0) {
                foreach ($rid in $ids) {
                    $r = Invoke-Timed 'nvidia-smi' @("--id=$rid", '-rac')
                    Log "nvidia-smi --id=$rid -rac -> exit $($r.Code) $($r.Output)"
                }
            }
            Set-Content -Path $trip -Value ("{0}: {1}. Memory overclock at NDIV {2} disabled (restore {3}). Try a lower NDIV, then delete this file." -f `
                (Get-Date), $why, $Ndiv, $(if ($ok) { 'succeeded' } else { 'FAILED: reboot to return stock clocks' }))
            exit 3
        }
        $last[$id] = $now
    }
    if ($tick % $statusEvery -eq 0) { Unlock @('status') | Out-Null }
}
