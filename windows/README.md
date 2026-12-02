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

## Using it: `RunV100.exe`

One file. Copy `RunV100.exe` anywhere (for example your desktop) and
double-click it **after each reboot**. It asks for Administrator rights
(UAC), then:

1. **First time only:** if Windows test signing is off, it explains why it is
   needed and offers to turn it on. Reboot, then double-click it again.
   (Secure Boot is already off on this PC. A "Test Mode" watermark appears on
   the desktop.)
2. Installs and starts its built-in helper driver `v100bar0.sys`.
3. Reads the V100's ECC counters. If this boot already has uncorrected errors
   or a pending page retirement, it stops and leaves stock clocks.
4. Raises the memory clock, waits for all 16 memory-partition PLLs to lock,
   and measures the real clock from the DRAM cycle counters. If anything is
   off, it puts the old clock back.
5. Starts a hidden **ECC watchdog**. Every 30 s it reads the ECC counters. On
   the first new error, or if `nvidia-smi` hangs, it restores stock clocks and
   sets a trip flag. The next run then shows what happened and asks before
   overclocking again.

A dark window with a render of the card shows each step live, with the tool's
output underneath. At the end a **final check** reads the clock back from the
card and its DRAM counters, re-reads ECC and confirms the watchdog is running:

* **PASS**: "Safe to close this window."
* **FAIL**: stock clocks are put back, and **Copy debug log** puts the full log
  (every command, its output and exit code) on the clipboard to paste into a
  message. It is also saved as `C:\ProgramData\V100Unlock\debug-<time>.txt`.
  If RunV100 itself crashes, `crash-<time>.txt` is written there too.

Double-click it again at any time to see the verified clock, and to use
**Restore stock** or **Uninstall**.

Settings are in `RunV100.cfg`, created next to the exe on first run:

```
ndiv=78        # 66..82, see the table above
core_mhz=0     # 0 = leave the core alone; up to 1380 (NVIDIA's own limit)
```

Notes:

* A reboot always returns stock clocks. The helper writes nothing to the
  card's firmware.
* Signing out of Windows stops the watchdog, while the raised clock stays
  until the next reboot. Run RunV100 again after signing back in.
* `nvidia-smi` keeps reporting 877 MHz. RunV100's status shows the real clock.
* Watchdog log: `C:\ProgramData\V100Unlock\runv100.log`; the last run's log:
  `last-run.txt` in the same folder.

## Find your card's clock (recommended)

Your card has 72 lifetime corrected memory errors and 2 retired pages from its
past. Step up gradually: set `ndiv=72` in `RunV100.cfg`, run RunV100, and use
the card normally for a day. If the watchdog never trips, go to 75, then 78.
If it trips at a step, use the step below it.

## How it works

* `v100bar0.sys` is a small kernel helper, not a GPU driver. It maps the V100's
  register window a second time and does single register reads and writes. It
  refuses every write except the one memory-clock register, and only with
  stock dividers at 810–1107 MHz. Only an elevated Administrator can open it.
* RunV100 contains the whole `v100-unlock` tool. `v100-unlock.exe` is the same
  tool as a command line (`status`, `apply --ndiv N`, `restore`).
* Your 3080 and 4070 are not touched.

## Advanced: automatic at startup instead

`install.ps1 -EnableAtStartup -Ndiv 78` installs the helper under
`X:\NVDriver-Win\V100Unlock\bin` and registers a SYSTEM scheduled task that
does the same as RunV100 one minute after every boot (`v100-startup.ps1`,
logs in `bin\logs`, trip file `ECC_TRIPPED.txt`). `uninstall.ps1` removes it.
Use either this or RunV100, not both.

## Undo

Run RunV100 and press **U**. Then, if you want, `bcdedit /set testsigning off`
in an Administrator prompt and reboot.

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
* The startup-task install folder is limited to Administrators and SYSTEM,
  because the task runs from it as SYSTEM. RunV100 copies the helper into
  `C:\Windows\System32\drivers`, which only administrators can change.
* The watchdog (RunV100 or the startup task) covers every V100 and gives each `nvidia-smi` call 20 s. A hang
  counts as a failure and triggers a restore. Restores are retried, and a
  failed one is recorded.

What is not covered: the helper trusts Windows' Configuration Manager for the
PCI location it reports, because it cannot read PCI config space itself.

## Building

`build.ps1` builds `v100bar0.sys`, `v100-unlock.exe` and `RunV100.exe` (with
the signed helper embedded) into `out\` using MSVC, the WDK copy under
`X:\NVDriver-Win\Team1\toolchains`, and a private Rust toolchain installed by
`setup-rust.ps1` under `X:\NVDriver-Win\toolchains\rust`. It also runs the
tool's test suite.
