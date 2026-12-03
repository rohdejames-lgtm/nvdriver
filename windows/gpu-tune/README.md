# GpuTune

> Scan, baseline and auto-tune NVIDIA GPUs for AI work: power limit, memory and core offsets and clock ceiling. Pick *Max tokens/sec* or *Tokens per watt*, choose a depth from 1 (quick) to 10 (most thorough), and re-apply any saved run after a reboot. Windows, Rust, no CUDA toolkit needed.

Scans the PC for NVIDIA cards, lets you pick which to tune, measures a stock
baseline, then tunes **power limit, memory offset, core offset** and (for the
efficiency goal) a **clock ceiling** for AI work. Standalone: it does not need
RunV100, a helper driver or test signing. Windows 10/11, NVIDIA driver 555+
(for the offset API), run as Administrator.

* **Goal**: *Max tokens/sec* (power limit to the card's maximum, then push the
  clocks) or *Efficiency* (most work per watt: best clock ceiling with the
  core offset as undervolt headroom).
* **Workload**: LLM inference (bandwidth-weighted), balanced, training.
* **Depth 1-10**: trial length, number of steps, bisection rounds and soak time.
* **Safety**: every trial verifies every memory word and every tensor result on
  the GPU; GDDR6/6X silently corrects errors, so a too-high memory clock shows
  up as lower bandwidth, which the score catches. Temperature limit 85 C.
  A crash journal notes which trial was running if the driver goes down.
* **History tab**: every run is saved to `%ProgramData%\GpuTune\runs`. After a
  reboot pick a run and *Apply*, or tick *apply automatically when Windows
  starts* (a SYSTEM scheduled task running `GpuTune --apply-last --wait`).
* **Manual tab**: sliders for power limit, core offset, memory offset, clock ceiling.

Command line: `--probe` (read-only capability dump), `--history`,
`--apply-last [--wait]`, `--reset`, `--tune <index|bus id|all> --goal max|efficiency --depth N`.

Build: `.\build.ps1` (Rust + MSVC; output in `out\GpuTune.exe`). Tests: `cargo test`
(optimizer vs. a simulated card, store round-trips).

## Voltage tuning (through mVolt+)

GpuTune can also tune **voltage** by driving [mVolt+](https://github.com/b00nz/mVolt)'s documented command line
(`--status`, `--nvvdd-offsets`, `--msvdd-offsets`, `--xbar-offset`, `--boost`). It does not bundle mVolt+: install it
yourself, tick *Also tune voltage with mVolt+* (or pass `--voltage` on the console) and run GpuTune as administrator.

| Depth | Voltage controls added (on top of power limit, memory, core offset, clock cap) |
|---|---|
| 1-3 | none |
| 4-5 | core voltage limits, lowered (REL and ALT together, up to 150 mV, never closer than 100 mV to the card's minimum) |
| 6-7 | + XBAR clock offset (up to +300 MHz) |
| 8-9 | + fabric (MSVDD) voltage limits, lowered, on cards that have them |
| 10 | + voltage boost, **only if "Allow raising voltage" / `--overvolt` is on** |

Safety rules, enforced in code and covered by tests:
- voltage can only go **down** unless overvoltage is switched on, and then only through voltage boost (max 100 %);
- every value is clamped to ranges derived from what mVolt+ `--status` reports for that card;
- `--xoc` (the extended voltage ceiling) is never passed;
- the values mVolt+ reported before the first change are written back after each trial that is not kept and at the end
  of a run that finds nothing stable; *Reset* writes zero offsets;
- two cards with the same name are refused (mVolt+ and Windows cannot be matched safely);
- a trial that crashes the driver leaves a journal entry; the next run reports it.

Not verified on silicon: no voltage run has been done on a real card yet. The RTX 3080 is marked experimental in mVolt+.

## Limits (read these)

* **Voltage cannot be set directly.** NVIDIA exposes no voltage control on
  GeForce. The core/memory offsets move the voltage/frequency curve, which is
  how voltage is tuned on these cards. Per-point V/F curve editing (NVAPI,
  undocumented) is not implemented. No tool called "Volt" could be identified.
* Power limit cannot exceed the vBIOS maximum (RTX 4070 SUPER here: 220 W fixed).
* Offset units are whatever NVML reports (RTX 3080/4070 SUPER: core -1000..1000,
  memory -2000..6000 on driver 582.78). The tuner judges by measured bandwidth,
  not by units. The search is capped at +2000 memory / +300 core.
* Not covered: GPU Unlock (tensor FP32-accumulate rate) is separate and untouched.

## Verified / not verified

* Verified: optimizer logic and persistence (unit tests); Windows build;
  `--probe` and the window (screenshots) on RTX 3080, RTX 4070 SUPER, Tesla V100, driver 582.78.
* **Not yet run on hardware:** any tuning run, applying offsets, the soak test,
  the startup task, the sensors during load, behaviour of the display card under
  load (flicker/TDR possible). First real runs should be depth 1-3 on one
  non-display card.
* Pascal and older: no tensor test; Turing+ untested apart from the cards above.

## Credits

The CUDA/NVML loading and the PTX load kernels are adapted from RunV100 (MIT,
rohdejames-lgtm). Licensed MIT, see LICENSE.
