# Tesla V100 HBM2 memory-clock unlock for Windows

This brings nvdriver's V100 memory speed-up to Windows **without replacing
NVIDIA's driver**. Your 3080, 4070 and V100 keep running on NVIDIA's driver,
and CUDA, PyTorch and llama.cpp keep working as before. The only change is the
V100's HBM2 memory clock:

| NDIV | Memory clock | Bandwidth vs. stock | Notes |
|---:|---:|---:|---|
| 65 | 877.5 MHz | — | V100 stock |
| 72 | 972 MHz | +10.8% | first step to try |
| 75 | 1012.5 MHz | +15.4% | |
| **78** | **1053 MHz** | **+20%** | the "daily" clock, validated on V100-SXM2-16GB |
| 80 | 1080 MHz | +23% | "sprint" |
| 82 | 1107 MHz | +26% | V100S factory clock; errors on some SXM2 test cards |

This is the same register change nvdriver makes on Linux (`hbm_clock.rs` was
adapted from the tool vendored here, FBR-RAM-Downloader's `v100-unlock`, MIT).
Memory-bound work speeds up the most. The upstream tool measured +10% plain
LLM decode at 1053 MHz. Compute-bound work (large GEMMs) changes little. VRAM
capacity does not change.

## How it works

* `v100bar0.sys` is a small kernel helper, not a GPU driver. It maps the V100's
  register window a second time and does single register reads and writes for
  `v100-unlock.exe`. It refuses every write except the one memory-clock
  register, and only with stock dividers at 810–1107 MHz. Only an elevated
  Administrator can open it.
* `v100-unlock.exe` checks the card, changes the clock in about 0.1 ms, waits
  for all 16 memory-partition PLLs to lock, and measures the real clock from
  the DRAM cycle counters. If anything is off, it puts the old clock back.
* The change does not survive a reboot. The startup task re-applies it at
  every boot.
* `nvidia-smi` keeps reporting 877 MHz. `v100-unlock status` shows the real
  clock.

## One-time setup (you do these)

1. In an **elevated** Command Prompt run `bcdedit /set testsigning on`, then
   reboot. Secure Boot is already off on this PC. A "Test Mode" watermark
   appears on the desktop. The helper is signed with a local test
   certificate, so Windows loads it only in this mode.
2. In an elevated PowerShell:
   ```powershell
   cd X:\NVDriver-Win\V100Unlock\src\windows
   .\install.ps1
   ```
   This installs and starts the helper, then runs a read-only
   `v100-unlock status`. Nothing is overclocked yet.

## Find your card's clock (recommended before enabling at startup)

Your card has 72 lifetime corrected memory errors and 2 retired pages from its
past. Step up gradually, and keep ECC on so errors are caught:

```powershell
$u = 'X:\NVDriver-Win\V100Unlock\bin\v100-unlock.exe'
& $u apply --ndiv 72                 # +10.8%
# run your normal AI workload for 15+ minutes, then:
nvidia-smi -i 2 --query-gpu=ecc.errors.corrected.volatile.total,ecc.errors.uncorrected.volatile.total,retired_pages.pending --format=csv
& $u apply --ndiv 75                 # if still 0 / 0 / No
& $u apply                           # 78 = 1053 MHz
& $u restore                         # back to stock at any time
```

If the corrected or uncorrected counts rise above 0 at a step, use the step
below it.

## Run it at every startup

```powershell
.\install.ps1 -EnableAtStartup -Ndiv 78            # or the NDIV you settled on
.\install.ps1 -EnableAtStartup -Ndiv 78 -CoreMHz 1380   # also pin the core clock
```

This registers the scheduled task **V100 HBM Unlock**. It runs as SYSTEM one
minute after boot and does the following:

1. Starts the helper and waits for the V100 to appear.
2. Refuses to overclock if this boot already has uncorrected errors or a
   pending page retirement.
3. Optionally sets NVIDIA application clocks with `nvidia-smi -ac 877,<CoreMHz>`.
   This stays within NVIDIA's own limit of 1380 MHz on V100 PCIe. Stock is
   1230 MHz.
4. Applies the memory clock.
5. **Runs an ECC watchdog** every 30 s. On the first new ECC error it restores
   stock clocks and writes `ECC_TRIPPED.txt`. Later boots then stay at stock
   until you delete that file.

Logs: `X:\NVDriver-Win\V100Unlock\bin\logs\`. To start the task without
rebooting: `Start-ScheduledTask 'V100 HBM Unlock'`.

## Undo

```powershell
X:\NVDriver-Win\V100Unlock\bin\uninstall.ps1      # task, restore stock, remove helper
bcdedit /set testsigning off                       # then reboot
```

A reboot always returns stock clocks. The helper writes nothing to the card's
firmware.

## Safety design and independent review

A separate reviewer read the helper, the Windows backend and the scripts
before anything was loaded. Every finding was fixed:

* BAR0 is accepted only as a 32-bit, 16 MiB-aligned window below 4 GiB
  that is not RAM. The chip ID must read GV100, and the GPU's own copy of its
  PCI config must name a V100 at that exact address. Re-adding a card checks
  all of this again.
* Reads are limited to the chip ID, the 16 memory-partition PLL registers and
  the 8 DRAM cycle counters. Each read checks the chip ID first, so a card
  that was disabled or powered down is refused, not read blindly.
* Writes: only the memory-clock register, only NDIV 60–82, only at stock
  dividers.
* Only an elevated Administrator can open the helper, one handle at a time.
  That handle is also the tool's lock, so no shared lock file exists that a
  user could hold to block a restore.
* The install folder is limited to Administrators and SYSTEM, because the boot
  task runs from it as SYSTEM.
* The watchdog covers every V100 and gives each `nvidia-smi` call 20 s. A hang
  counts as a failure and triggers a restore. Restores are retried, and a
  failed one is recorded.

What is not covered: the helper trusts Windows' Configuration Manager for the
PCI location it reports, because it cannot read PCI config space itself.

## Building

`build.ps1` builds both files into `out\` using MSVC, the WDK copy under
`X:\NVDriver-Win\Team1\toolchains`, and a private Rust toolchain installed by
`setup-rust.ps1` under `X:\NVDriver-Win\toolchains\rust`. It also runs the
tool's test suite.
