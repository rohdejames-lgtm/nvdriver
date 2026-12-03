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

1. Asks what to run. **Run the Performance Lab only** (the default) benchmarks
   the card and finds the best core clock and power limit (Efficiency, the
   most tokens per watt, is preselected). It needs only NVIDIA's driver: no
   test signing, no helper driver, the memory stays at stock. **Full run** does
   the memory overclock and the lab. If other GPU tuning or stress programs are
   running (MSI Afterburner and RivaTuner, EVGA Precision, ASUS GPU Tweak,
   Gigabyte AORUS Engine, NVIDIA Inspector, FurMark, OCCT, Kombustor, 3DMark
   and others), it lists them, since they can change clocks, fans or power
   limits behind RunV100's back, and adds **Try again** for after closing them.
   **Cancel** stops without changing anything.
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
ndiv=78           # 60..82, see the table above (a value at or under the card's own stock leaves memory alone)
core_mhz=0        # 0 = leave the core alone; up to 1380 (NVIDIA's own limit)
power_w=0         # 0 = leave the power limit alone; otherwise watts
max_temp=83       # the optimizer's GPU temperature limit, 60..87 °C
max_mem_temp=85   # the optimizer's HBM2 temperature limit, 60..95 °C (kept 3 °C under the card's own maximum)
profile=balanced  # what the optimizer tunes for: llm, balanced, training or efficient
```

RunV100 reads each card's PCI ID, so the memory walk starts at that card's
own stock clock: 810 MHz for the V100 FHHL, 877.5 MHz for most V100s, and
1107 MHz for the V100S (which already ships at the top of the ladder, so only
its core clock and power are tuned). SXM2, FHHL and V100S detection is not yet
tested on those cards.

### Performance lab: benchmark and optimizer (optional)

The middle column offers two switches, both **off by default** (benchmark and
optimizer), and the search **depth**, 1 (fast) to 10 (slow, most in depth):
click the left part of the depth bar to lower it, the rest to raise it; it
shows the rough run time. Below them are what to tune for and two temperature
limits (GPU 83 °C, HBM2 85 °C). Press **Start**, or leave it: after a 10 s
countdown the setup carries on alone. While they run, animated tubes fill
with the live numbers (memory bandwidth, tensor TFLOPS, FP32 TFLOPS, core
clock, GPU and HBM2 temperature with their limit lines, power with its limit
line), with a white mark at the "before" value. **Stop** ends either one
safely and puts stock settings back first. Each optimizer trial says what it
is trying (for example "trying a 125 W power limit for more work per watt").

**With test signing off** the lab still runs, with the memory clock left at
stock: the benchmark works, and the optimizer tunes only the core clock and
power limit (both through NVIDIA's own driver). Efficiency is preselected,
since the power limit is its main lever. A result is kept only until the next
reboot and RunV100.cfg is not changed; once test signing is on, a full run
searches again with the memory included.

**When the optimizer finishes** it shows what changed against stock (memory,
core and power settings; power drawn; memory read and tensor speed; read per
watt; hottest GPU and HBM2) with the LLM speed and LLM tokens per watt, and
asks: **Yes** keeps the new settings, **No** goes back to stock. The tokens
per watt figure is an estimate from the measured read bandwidth and tensor
speed per watt, not a count of real tokens.

The right column shows every temperature sensor on the card, drawn on the
chip. The GV100 die and the four HBM2 stacks are coloured by their readings.
Sensors the card has but NVIDIA's driver does not report (the die hotspot,
each stack separately, the power stages) are listed and marked n/a. The
panel also shows NVIDIA's slowdown, shutdown and HBM limits, the peaks of
this run, and the **memory banks**: the measured clock of all 8 HBM2 PLLs
and the PLL lock of all 16 memory partitions, read through the helper
driver.

* **Benchmark before and after** measures at stock, then again at the new
  clocks: HBM2 bandwidth (device-to-device copies), FP16 tensor-core matrix
  math and FP32. The log shows a before/after table, and the PASS banner the
  gain. The kernels are PTX compiled by NVIDIA's driver, so no CUDA toolkit
  is needed. A wrong tensor result at the new clocks counts as a failure and
  puts stock clocks back.
* **Optimize for AI** looks for the fastest settings your cooling can hold,
  for the work you choose:
  * *LLMs*: chat and text generation. The score is 75% memory bandwidth,
    because each new token reads every weight once.
  * *Balanced*: 50/50.
  * *Training and image generation*: 75% tensor throughput.
  * *Efficiency*: the most LLM work per watt. It scores the LLM speed
    divided by the power the card drew, with speed under 90% of stock
    penalised, and walks the power limit down. It runs cooler, which helps
    a passive card whose HBM2 is near its limit.

  It never starts high. It heat-soaks the card at stock until the
  temperatures level off, then walks up one knob at a time:
  1. memory clock up the ladder (NDIV 65, 69, 72, 75, 78, 80, 82), then one
     13.5 MHz step at a time into the gap below the first failure to find the
     exact edge, keeping one step of headroom after a memory error;
  2. core application clock (NVIDIA's supported clocks above the default);
  3. power limit: lower in 25 W steps if heat stopped the core walk (often
     faster overall on air), or higher if the card allows more than default;
  4. the pick: the fastest setting, or a cheaper one (less power, then lower
     clocks) if it is within 1% of it;
  5. at depth 5 and up, the best few settings run once more and the pick uses
     each one's average, so one lucky run does not decide it;
  6. a soak of the pick (1 minute at depth 1, 2 at the default 3, 30 at
     depth 10), stepping down until a soak passes.

  A card that runs over the limit even at stock does not stop the search:
  it starts again from the minimums (the lowest power limit and the lowest
  core clock the card lists, 100 W and 135 MHz on a V100 PCIe) and climbs,
  first the core clock up its ladder at that power while it stays under
  the limits, then the power limit up in 25 W steps while each step is
  faster. The highest setting that holds is where the rest of the search
  starts. Only a card too hot even at the minimums is left at stock.

  Each trial (15 s at depth 1, 25 s at the default 3, 3 minutes at depth 10) runs an AI-shaped load in
  rounds. It writes a fresh pattern over 80% of the card's memory, reads it
  all back while checking every word on the GPU (that read is the bandwidth
  number), then runs tensor-core math and checks a sample of its exact results. A trial
  fails on any of:
  * a wrong memory word or a wrong value in the tensor sample,
  * a new corrected or uncorrected ECC error during the trial, or a page
    retirement that became pending during it (one already pending from an
    earlier trial does not fail the later ones; it takes effect at the
    next reboot),
  * an HBM2 PLL that backed off or a memory partition that lost its lock
    when re-read after the load,
  * NVIDIA's own thermal or hardware slowdown kicking in,
  * the GPU or HBM2 going over its limit, now or where its temperature curve
    is clearly heading.

  If you keep it, the winner is saved to `RunV100.cfg` (old file kept as `RunV100.cfg.bak`)
  and applied right away; later runs apply it without searching again. At
  the default depth a search takes about 15 to 25 minutes; depth 10 takes
  several hours. Run it
  again after changing fans or cooling. The design, and how it compares with
  other tuning tools, is in [OPTIMIZER.md](OPTIMIZER.md).

`RunV100.exe --bench result.txt` runs only the benchmark, at the current
settings, and writes the numbers to a file. `RunV100.exe --load result.txt
[seconds]` runs the optimizer's load (balanced mix) at the current settings
until the temperatures level off, a limit is crossed, or the time runs out,
and writes the memory-test result, bandwidth and the temperature trace. It
checks for levelling off only after 60 s, so give it more than the default
60 s (300 is a good test). Neither changes any setting.

`RunV100.exe --efficiency [result.txt] [depth]` (depth 1-10, default 3; a
lone number is the depth; the old word `thorough` means 9) runs the
efficiency search
without the helper driver, so it works with test signing off and needs no
reboot: the memory stays at stock and only the power limit and core clock
are tuned. Afterwards power and clocks go back to stock (default) and
nothing is saved; the file says what it would keep (`result=stock` when
nothing beat stock). At depth 3 it takes about 15 minutes, at depth 10
two to three hours. It cannot be stopped cleanly: if it is killed, the lowered
power limit and any raised core clock stay until the next reboot (or
`nvidia-smi -pl 250` and `nvidia-smi -rac` as Administrator).

### Setting the power limit and core clock yourself

When RunV100 is not busy (after its run, or after a failure), the bottom bar
shows **Power [ ] W**, **Core [ ] MHz** and **Save**. The boxes show what the
card runs at now. Type a power limit inside the card's range (shown to the
right, for example 100–250 W) and a core clock; an empty box means stock.
NVIDIA accepts only the core clocks the card lists, so a typed clock is moved
to the nearest one (the log says so). **Save** sets both on every V100 at
once, writes them to `RunV100.cfg` and creates the startup task below, so
they come back after every reboot. Saving stock values (both boxes empty or
at stock) removes the startup task. Nothing is saved on a card with
uncorrected ECC errors this boot. A page retirement pending after corrected
errors (the driver's normal protection, done at the next reboot) does not
block a save.

The same from a prompt: `RunV100.exe --set 200 1290` (`stock` for either
value), result in `C:\ProgramData\V100Unlock\set.txt`.

A later optimizer run whose result you do not keep (or that runs too hot)
goes back to these saved values, not to stock, and leaves the startup task
in place.

### Reapplying the settings at every startup (no new test)

After you keep a result that changes the power limit or core clock, RunV100
asks whether to apply it automatically at every startup. **Yes** saves it to
`RunV100.cfg` (with test signing off the saved memory target is kept as it
was) and, once the run's final checks pass, creates the scheduled task
"RunV100 apply saved settings". A minute or two after Windows starts, that
task runs a copy of RunV100 (`C:\Program Files\V100Unlock\RunV100-apply.exe`,
with the settings in the `RunV100.cfg` beside it; only administrators can
write to that folder) with `--apply-saved`. It sets the saved power limit
and core clock on every V100 through NVML, without any test, and writes
what it did to `C:\ProgramData\V100Unlock\apply-saved.txt`. It changes
nothing if the watchdog tripped, or if a card has uncorrected ECC errors or
a page retirement pending. The memory clock is not applied by this task
(that needs the helper driver; RunV100 itself applies it when you run it).

The task is removed (with its copy) when you answer **No** to applying at
startup, when you Save stock values, when a run fails after its settings were
applied, and by Restore stock and Uninstall.

From an Administrator prompt: `RunV100.exe --autostart on` turns the task on
with the settings in the `RunV100.cfg` next to that exe, and
`RunV100.exe --autostart off` removes it (result in
`C:\ProgramData\V100Unlock\autostart.txt`). You can also delete the task
in Task Scheduler.

RunV100 is a window program that asks for Administrator rights, so these
commands return to the prompt at once and keep running in the background.
To wait for one, use
`Start-Process RunV100.exe -ArgumentList '--load','load.txt','300' -Verb RunAs -Wait`.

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
raises the HBM2 clock to the given NDIV (and, with `-CoreMHz`, sets the core
application clock) one minute after every boot, with the same ECC watchdog. It
does not read RunV100.cfg and does not set a power limit, so an optimizer or
efficiency result that lowers power is applied only by RunV100 itself (`v100-startup.ps1`,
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
