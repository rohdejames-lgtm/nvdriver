# RunV100: Tesla V100 HBM2 memory-clock unlock for Windows

![RunV100](v100-unlock/assets/card.png)

RunV100 raises the HBM2 memory clock of an NVIDIA Tesla V100 on Windows
**without replacing NVIDIA's driver**. Your GPUs keep running on NVIDIA's
driver, and CUDA, PyTorch and llama.cpp keep working as before; other GPUs in
the machine are not touched. The only change is the V100's memory clock:

| NDIV | Memory clock | Bandwidth vs. stock | Notes |
|---:|---:|---:|---|
| 65 | 877.5 MHz | — | V100 stock |
| 72 | 972 MHz | +10.8% | first step to try |
| 75 | 1012.5 MHz | +15.4% | |
| **78** | **1053 MHz** | **+20%** | the "daily" clock, validated on V100-SXM2-16GB |
| 80 | 1080 MHz | +23% | "sprint" |
| 82 | 1107 MHz | +26% | V100S factory clock; errors on some SXM2 test cards |

It makes the same register change as [nvdriver](https://github.com/QuixiAI/nvdriver)'s
Linux V100 memory unlock, using the `v100-unlock` tool from FBR-RAM-Downloader
(vendored in `v100-unlock/`, MIT). Memory-bound work speeds up the most: the
upstream tool measured +10% plain LLM decode at 1053 MHz. Compute-bound work
(large GEMMs) changes little. VRAM capacity does not change.

> **Status.** The clock-change logic and its safety checks come from the Linux
> tool and are covered by its test suite, which also passes on Windows. The
> Windows path (helper driver plus RunV100) has been built, tested in
> simulation and reviewed, but **not yet run on a real V100 under Windows**.
> Overclocking memory is at your own risk. Keep ECC on so errors are caught.

## Requirements

* Windows 10/11 x64 with NVIDIA's driver installed and the V100 visible in
  `nvidia-smi`.
* **Secure Boot off** and **test signing on**. The helper driver is signed
  with a local test certificate, so Windows loads it only in test mode.
  RunV100 offers to turn test signing on for you. Test mode lowers Windows'
  driver-signing protection and some anti-cheat software refuses to run in
  it.

## Using it: `RunV100.exe`

One file. Copy `RunV100.exe` anywhere (for example your desktop) and
double-click it **after each reboot**. It asks for Administrator rights
(UAC), then:

1. Checks for other GPU tuning or stress programs (MSI Afterburner and
   RivaTuner, EVGA Precision, ASUS GPU Tweak, Gigabyte AORUS Engine, NVIDIA
   Inspector, FurMark, OCCT, Kombustor, 3DMark and others). They can change
   clocks, fans or power limits behind RunV100's back, so it asks you to
   close them: **Try Again** after closing, **Continue** to run anyway, or
   **Cancel** to stop without changing anything.
2. **First time only:** if Windows test signing is off, it explains why it is
   needed and offers to turn it on. Reboot, then double-click it again.
   A "Test Mode" watermark appears on the desktop.
3. Installs and starts its built-in helper driver `v100bar0.sys`.
4. Reads the V100's ECC counters. If this boot already has uncorrected errors
   or a pending page retirement, it stops and leaves stock clocks.
5. Raises the memory clock, waits for all 16 memory-partition PLLs to lock,
   and measures the real clock from the DRAM cycle counters. If anything is
   off, it puts the old clock back.
6. Starts a hidden **ECC watchdog**. Every 30 s it reads the ECC counters. On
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
ndiv=78        # 65..82, see the table above (65 = stock)
core_mhz=0     # 0 = leave the core alone; up to 1380 (NVIDIA's own limit)
power_w=0      # 0 = leave the power limit alone; otherwise watts
max_temp=83    # the optimizer's temperature limit, 60..87 °C
```

### Performance lab: benchmark and optimizer (optional)

The right side of the window offers two switches, both **off by default**,
and a max temperature (83 °C by default). Press **Start**, or leave it: after
a 10 s countdown it carries on with the setup only. While they run,
animated tubes fill with the live numbers (memory bandwidth, tensor TFLOPS,
FP32 TFLOPS, core clock, temperature with the limit line, power with the
limit line), with a white mark at the "before" value. **Stop** ends either
one safely and puts stock settings back first.

* **Benchmark before and after** measures at stock, then again at the new
  clocks: HBM2 bandwidth (device-to-device copies), FP16 tensor-core matrix
  math and FP32. The log shows a before/after table, and the PASS banner the
  gain. The kernels are PTX compiled by NVIDIA's driver, so no CUDA toolkit
  is needed. A wrong tensor result at the new clocks counts as a failure and
  puts stock clocks back.
* **Optimize for AI** looks for the fastest settings your cooling can hold.
  It never starts high: it measures stock first, then walks up one notch at a
  time, one knob at a time:
  1. memory clock (NDIV 65, 69, 72, 75, 78, 80, 82),
  2. core application clock (NVIDIA's supported clocks above the default),
  3. power limit: lower in 25 W steps if heat stopped the core walk (often
     faster overall on air), or higher if the card allows more than default,
  4. a 2-minute soak of the winner, stepping down until a soak passes.

  Every trial is 25 s of an AI-style load (big copies plus tensor-core math)
  and is rejected on any of: going over the max temperature, a single wrong
  bit in the copied data or the tensor results, a new ECC error, or a clock
  that did not take. After a memory error it also steps back one more notch
  as daily headroom. "Fastest" is the **AI score**: the geometric mean of
  memory bandwidth (token generation is bandwidth-bound) and tensor
  throughput (prompt processing and training), 100 = stock. The winner is
  saved to `RunV100.cfg` (old file kept as `RunV100.cfg.bak`) and applied
  right away; later runs apply it without searching again. A full search
  takes about 10 minutes. Run it again after changing fans or cooling.

`RunV100.exe --bench result.txt` runs only the stock benchmark and writes the
numbers to a file; it changes nothing.

Notes:

* A reboot always returns stock clocks. The helper writes nothing to the
  card's firmware.
* Signing out of Windows stops the watchdog, while the raised clock stays
  until the next reboot. Run RunV100 again after signing back in.
* `nvidia-smi` keeps reporting 877 MHz. RunV100's status shows the real clock.
* Watchdog log: `C:\ProgramData\V100Unlock\runv100.log`; the last run's log:
  `last-run.txt` in the same folder.

## Find your card's clock (recommended)

Every card is different, and older cards may already have corrected memory
errors or retired pages (`nvidia-smi -q -d ECC,PAGE_RETIREMENT`). Step up
gradually: set `ndiv=72` in `RunV100.cfg`, run RunV100, and use
the card normally for a day. If the watchdog never trips, go to 75, then 78.
If it trips at a step, use the step below it.

## How it works

* `v100bar0.sys` is a small kernel helper, not a GPU driver. It maps the V100's
  register window a second time and does single register reads and writes. It
  refuses every write except the one memory-clock register, and only with
  stock dividers at 810–1107 MHz. Only an elevated Administrator can open it.
* RunV100 contains the whole `v100-unlock` tool. `v100-unlock.exe` is the same
  tool as a command line (`status`, `apply --ndiv N`, `restore`).
* Other GPUs are not touched: the helper only accepts V100 device IDs.

## Advanced: automatic at startup instead

`install.ps1 -EnableAtStartup -Ndiv 78` (after `build.ps1`) installs the
helper under `C:\Program Files\V100Unlock` and registers a SYSTEM scheduled task that
does the same as RunV100 one minute after every boot (`v100-startup.ps1`,
logs in `bin\logs`, trip file `ECC_TRIPPED.txt`). `uninstall.ps1` removes it.
Use either this or RunV100, not both.

## Undo

Run RunV100 and press **U**. Then, if you want, `bcdedit /set testsigning off`
in an Administrator prompt and reboot.

## Safety design and independent review

The helper, the Windows backend and the scripts were reviewed separately
before anything was loaded, and every finding was fixed:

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
* The watchdog (RunV100 or the startup task) covers every V100 and gives
  each `nvidia-smi` call 20 s. A hang counts as a failure and triggers a restore. Restores are retried, and a
  failed one is recorded.

What is not covered: the helper trusts Windows' Configuration Manager for the
PCI location it reports, because it cannot read PCI config space itself.

## Building

You need Visual Studio 2022 Build Tools (C++), the Windows Driver Kit (WDK)
and Rust. From PowerShell in this folder:

```powershell
.\setup-rust.ps1     # optional: private Rust 1.100.0 under .toolchains\ (or use rustup)
.\build.ps1          # -> out\RunV100.exe, out\v100-unlock.exe, out\v100bar0.sys
```

`build.ps1` compiles `v100bar0.sys`, signs it with a self-signed test
certificate it creates once in your user certificate store, embeds it in
`RunV100.exe`, and runs the test suite. Pass `-WdkRoot`/`-SdkInclude` if the
WDK is not in the default `Windows Kits\10` location.

`v100-unlock/assets/make_art.py` draws the card art and icon (Pillow, numpy).

## Credits and license

* **Idea, direction and hardware testing:** [rohdejames-lgtm](https://github.com/rohdejames-lgtm)
* **Code:** written by Claude (Anthropic) in [Claude Code](https://claude.com/claude-code)

MIT, see [LICENSE](LICENSE). Third-party parts and their licenses are listed in
[NOTICE](NOTICE): FBR-RAM-Downloader's `v100-unlock` (MIT, which in turn
follows 170tune, MIT) and register facts from nvdriver (MIT). Not affiliated
with NVIDIA. Tesla and V100 are used only to name the hardware.
