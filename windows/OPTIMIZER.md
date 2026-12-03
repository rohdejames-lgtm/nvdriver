# RunV100 "Optimize for AI": design and comparison

This is how the optimizer chooses settings for a Tesla V100, why it is built
this way, and how it compares with the other ways people tune GPUs for AI
(checked 2026-12-02). Hardware status is at the end: read it before relying
on any of this.

## What can be tuned on a V100

| Knob | How | Notes |
|---|---|---|
| HBM2 memory clock | RunV100's helper driver reprograms the HBM PLL (13.5 MHz × NDIV) | NVIDIA locks this on V100: NVML lists one memory clock (877 MHz) and `nvidia-smi -lmc` is Ampere and newer only. RunV100 is the only Windows tool we found that changes it. |
| Core clock | NVML application clocks, from NVIDIA's own list of supported clocks | No voltage or V/F-curve control on Tesla. Every listed clock is one NVIDIA validated. |
| Power limit | NVML, between the card's min and max | V100 PCIe: 100–250 W (default 250, so it can only go down). |

## The search

1. **Stock first.** Every run starts by measuring stock. Nothing is raised before stock passes.
2. **Too hot at stock?** If a passively cooled card with an aftermarket fan runs over the limit at stock, the power limit steps down 25 W at a time until it fits. The search then continues from there; it doesn't refuse. Scores stay relative to stock's own speed, so the cost of cooling shows up honestly.
3. **Memory.** The HBM clock goes up the ladder (65 → 69 → 72 → 75 → 78 → 80 → 82). At the first failure, the gap above the last good step is walked one NDIV (13.5 MHz) at a time to find the exact edge.
   - If the failure was an error (ECC, a wrong word, a PLL that would not hold), the result keeps one NDIV below the highest clock that passed.
   - The starting point is each card's own stock: FHHL 60, most V100s 65, V100S 82. A V100S therefore skips this phase.
4. **Core.** The application clock goes up NVIDIA's supported list (6 clocks from the default to the max at the default depth, up to 16 at depth 10). Heat or errors end the walk.
5. **Power.** If heat stopped the core walk, lower power limits are tried at the next clock, which often nets more speed. If not, and the card allows more than its default, higher limits are tried and kept only if they help.
6. **Confirm (depth 5 and up).** The top 1 to 4 distinct settings run once more. Then, while the pick would be a setting measured only once, that setting runs again (up to as many reruns again). The pick uses each setting's average score, only settings measured at least twice can win, and a setting that fails a rerun is dropped.
7. **Pick.** The fastest setting wins. But among settings within 1 point (about 1%) of it, the one with the least power wins, then the lowest memory clock, then the lowest core clock: the same speed for less heat and less stress.
8. **Soak.** The pick runs for the depth's soak time (2 minutes at the default depth). If it fails, the core and then the memory step down, for up to 4 soaks. A card that had to be cooled at stock keeps its cooled setting only if that passes a soak too; otherwise the run ends at stock. A failed soak never raises power.

### Score: what "fastest for AI" means

`score = 100 × (bandwidth / stock)^w × (tensor / stock)^(1−w)`

| Profile | w (bandwidth share) | Why |
|---|---|---|
| LLMs: chat and text generation | 0.75 | Generating each token reads every weight once. Decode is a memory-read stream, and published measurements show it barely moves with core clock. Prompt processing is the compute-bound remainder. |
| Balanced | 0.50 | Both. |
| Training and image generation | 0.25 | Large matrix multiplies on the tensor cores dominate. Memory still matters for activations and optimizer state. |
| Efficiency: LLM work per watt | 0.75, then ÷ power | See below. |

A weighted geometric mean is unit-free: +10% on either axis counts in proportion to its weight. A setting that trades a little tensor speed (the HBM overclock takes some of the power budget) for a lot of bandwidth is judged correctly for the workload.

### The efficiency profile: most work per watt

For a card that serves an LLM all day, or one held back by heat, energy per token matters more than the last few percent of speed. The efficiency profile scores

`score = 100 × (LLM speed / stock) ÷ (average board power / stock's)`

which is tokens per joule relative to stock. It uses the LLM speed blend and the LLM load mix. Two rules keep it honest:

- **Speed floor.** Below 90% of stock speed the score is scaled down by the shortfall (80% speed counts as 80/90 of its work per watt), so it does not win by simply running slowly.
- **Measured power, not the limit.** It divides by the power the card actually drew, averaged over the last 30 s of each run (a heat soak starts cold, and a cold card draws less). On the balanced stress load a V100 PCIe drew about 150 W of its 250 W limit, so the power walk starts at the multiple of 25 W at or just under the draw, not under the limit. That first step may barely bind, so a step within the noise does not end the walk; a step that does less work per watt does.

The search changes in two places. The core walk stops at the first higher clock that costs more watts than it returns. The power phase walks the limit down 25 W at a time, as far as the card's minimum (100 W on a V100 PCIe) and at most 8 steps, while the steps do at least as much work per watt. The memory walk is unchanged: more HBM bandwidth for a few watts usually pays. The pick and the soak work as for the other profiles.

At depth 4 and up, the power walk is then refined: limits 10 W apart (depth 4-6) or 5 W apart (depth 7-10) are tried on both sides of the best 25 W step, between the card's minimum and the power it drew.

This profile also runs cooler, which matters on a passively cooled card whose HBM2 is near its limit at stock.

It can run without the helper driver, so without test signing and without a reboot:

```
RunV100.exe --efficiency [results-file] [depth 1-10]
```

This runs the efficiency search with the HBM2 left at stock, tuning only the power limit and core clock through NVML. Afterwards power and clocks go back to stock and nothing is saved. The results file (default `C:\ProgramData\V100Unlock\efficiency.txt`) holds the setting it would keep, its work per watt and the full log.

### Depth: 1 (fast) to 10 (slow, most in depth)

Longer trials average out more noise in the power and bandwidth readings; more core clocks, finer power steps and reruns of the top settings find a better optimum. The depth is saved in `RunV100.cfg` (`depth=`).

| Depth | Trial | Soak | Heat soak (max) | Core clocks | Fine power step (efficiency) | Reruns |
|---|---|---|---|---|---|---|
| 1 | 15 s | 1 min | 3 min | 3 | none | 0 |
| 2 | 20 s | 90 s | 4 min | 4 | none | 0 |
| 3 (default) | 25 s | 2 min | 5 min | 6 | none | 0 |
| 4 | 30 s | 4 min | 5 min | 6 | 10 W | 0 |
| 5 | 40 s | 5 min | 6 min | 6 | 10 W | 1 |
| 6 | 50 s | 10 min | 7 min | 7 | 10 W | 2 |
| 7 | 60 s | 15 min | 8 min | 8 | 5 W | 2 |
| 8 | 90 s | 20 min | 10 min | 10 | 5 W | 3 |
| 9 | 2 min | 25 min | 12 min | 12 | 5 W | 3 |
| 10 | 3 min | 30 min | 15 min | 16 | 5 W | 4 |

Depth 3 is the old quick search. Depth 9 has the old Thorough mode's 2-minute trials but tries more settings, so it takes longer. The window shows a rough run time for the chosen depth.

To reapply a kept result at every startup without testing again, see "Reapplying the settings at every startup" in [README.md](README.md).

### Each trial's workload and checks

Each trial runs the same AI-shaped load on every V100 at once, in rounds:

1. **Memory write.** A fresh pattern goes over **80% of the free GPU memory**: every stack, bank and partition, not one small buffer. Each round uses a new pattern, and every other round inverts it, so every bit is written both ways.
2. **Memory read and check.** All of it is read back and every word is checked on the GPU. This read pass is also the bandwidth number, because LLM decode is exactly this: a read stream over the weights.
3. **Tensor work.** FP16 WMMA matrix work whose results have exact expected values. A sample is checked after each block (the first output tile of three warps, each the sum of that warp's work), not every individual result.

A trial fails on any of:

- **Wrong data:** one wrong memory word, or a wrong value in the checked tensor sample. This can fail a trial even when ECC stays quiet.
- **ECC:** any new corrected ECC error, any uncorrected error since boot, or a page retirement pending. If the driver does not report ECC (ECC off), this check is skipped.
- **PLL back-off:** an HBM PLL not at the set clock, or a memory partition that lost its PLL lock, when re-read after the load. A raised clock whose PLLs cannot be re-read fails too. Another HBM overclocking project reported clocks backing off under load on some SXM2 cards. This check catches that instead of scoring a silently slower card.
- **Protective throttling:** NVIDIA's throttle reasons report thermal slowdown, hardware slowdown or a power brake. Being held at the power limit is normal and allowed.
- **Heat:** the GPU or HBM temperature is over its limit, either now or **where it is heading** (see below).

### Judging heat on short trials

A passive V100 under an aftermarket fan heats slowly. In the first hardware
run (60 s at stock) the GPU went 43 → 64 °C and the HBM2 45 → 73 °C, and both
were still rising in a straight line at the end. A 25-second trial on a cold
card says almost nothing about where it ends up. RunV100 handles that three
ways:

1. **Heat soak first.** The stock baseline keeps running until the
   temperatures level off: over the last 30 s, the GPU rose less than 1 °C
   and the HBM less than 1.5 °C. It stops there or after the depth's maximum (5 minutes at the
   default depth). Later trials start warm, like long use does, and there
   is no cool-down between trials unless one ran too hot. A trial right
   after a cool-down starts cooler than long use would leave it; its short
   run can pass a setting that would not hold, which is what the soak is
   for (a setting is kept only after a soak passes).
2. **Extrapolate only when the curve is clear.** Each trial's trace is fitted
   to the first-order heating curve `T(t) = T∞ − (T∞ − T₀)·e^(−t/τ)`
   (three windows over the later two-thirds; the ratio of successive rises
   is `e^(−Δ/τ)`). The predicted end temperature T∞ is judged against the
   limit only when the curve is visibly bending: a ratio of 0.85 or less.
   The predicted rise is capped at 25 °C. A rise that is still a straight line
   is not extrapolated, because that would be a guess.
3. **The soak proves it.** The pick runs for the depth's soak time with
   the limits enforced on the live readings.

HBM2 has its own limit: default 85 °C, kept 3 °C under the card's own HBM
maximum when NVML reports one. On the test V100-PCIE-32GB that maximum is
85 °C, so the working limit is 82 °C. The HBM runs hotter than the GPU on
that card, so on air the HBM limit is the one that binds.

### The load matches the work

Each round is one memory write and read pass plus a block of tensor math.
The tensor share follows the profile: 25% for LLMs, 50% balanced, 75% for
training. Heat and power then match the work being tuned for. LLM decode
is a memory stream at moderate power; training holds the tensor cores at
the power limit. A setting found for chat is not assumed safe for
training, and the reverse. In the first hardware run, the balanced mix
averaged 148 W and never reached the 250 W power limit.

## How it compares

Nothing we found searches HBM clock, core clock and power limit together on a V100 under GPU and HBM temperature limits, with checked results. Point by point:

| Tool | Tunes | Search | Stability check | AI-aware | V100 |
|---|---|---|---|---|---|
| **RunV100** | HBM clock, core application clock, power limit | Stock-up walk, exact memory edge with headroom, predicted temperatures, cheapest-of-fastest pick, soak | Every memory word over 80% of the memory, sampled exact tensor results, ECC, PLL back-off, throttle reasons | Yes: LLM / balanced / training scores, and work per watt | Yes, Windows, NVIDIA's own 582 driver |
| NVIDIA OC Scanner (Afterburner, GPU Tweak, Precision X1) | Core V/F curve offset | Driver scanner | NVIDIA's test load | No | GeForce only; Tesla/TCC not supported as far as we can find; no memory |
| nvidia-smi / NVML | Application clocks, locked clocks, power | None (manual) | None | No | Memory clock locked |
| NVIDIA DCGM | Nothing (diagnostics; power profiles are Blackwell+) | None | Strongest diagnostics: stress, memtest, XID, ECC, performance consistency | Partly | Linux only |
| Zeus / Perseus (ML.ENERGY) | Power limit (Zeus), per-stage frequency (Perseus), batch size | Profiles the user's own training job | None (no overclock) | Yes: energy/time with a slowdown limit | Yes, Linux, no memory clock |
| LACT / GreenWithEnvy | Offsets, power, fans | None | None | No | Data-center support unverified |
| gpu-burn | Nothing | None | Tensor-core stress with compares | No | Linux |
| Other V100 HBM overclocks (Linux driver parameter, a systemd register script, a vBIOS memory-profile edit) | HBM clock to a fixed value | None | None, or per-GPU back-off tracking | No | Fixed clocks; the Linux driver report found 1107 MHz unsafe on some SXM2 boards |

### Where others are still better

- **Zeus/Perseus profile the user's real job** and can optimize energy, not just speed. RunV100 tunes against a proxy load. The profiles bring the proxy close to real use, but they are not the user's own model. Idea for later: time a llama.cpp or PyTorch step per candidate.
- **DCGM diagnostics are broader and longer** (XID events, performance consistency, 10-minute memtests). RunV100's checks cover the same failure classes that matter for a memory overclock (wrong data, ECC, PLL back-off, throttling), and depths 8 to 10 soak for 20 to 30 minutes. DCGM is Linux-only, so it doesn't apply where RunV100 runs.
- **Separate prefill and decode clocks** (research such as GreenLLM) beat any single setting for LLM serving. One Windows setting can't switch per phase. The LLM profile is the best single compromise.
- **Energy objectives.** The efficiency profile maximizes work per watt on the proxy load, with a 90% speed floor. Zeus optimizes the energy of the user's own job and lets the user set the trade-off; RunV100's trade-off is fixed.

### Risks we track

- NVIDIA marks application clocks as deprecated, to be removed in CUDA 14.0. The 582 driver has them. If a future driver drops them, the core phase should move to locked clocks (`nvmlDeviceSetGpuLockedClocks`); the memory and power phases are unaffected.
- There is one HBM temperature reading for all four stacks, and no die-hotspot reading on V100 (see the sensor panel).

## Hardware status

- **Verified on a V100-PCIE-32GB (Windows, 582 driver):** the stock benchmark: 812 GB/s copies, 105.8 TFLOPS FP16 tensor, 14.0 TFLOPS FP32.
- **First hardware run of the optimizer's load, at stock (60 s, `RunV100 --load`):**
  - Memory test: 26.9 GB written and checked 549 times with no wrong word.
  - Read bandwidth 869 GB/s (copies: 812 GB/s); tensor 105.8 TFLOPS with the tensor sample checked.
  - HBM temperature reported; no protective throttling; average 148 W.
  - Temperatures were still rising, which led to the heat-soak design above.
- **Second run, with the heat soak (`--load`, up to 300 s, default limits):**
  - At stock the HBM2 went 52 → 83 °C in 71 s and crossed the 82 °C working limit while still climbing about 0.25 °C/s. The GPU was at 72 °C.
  - Average power was only 151 W of the 250 W limit, and NVIDIA reported no throttling.
  - On this card's current cooling, sustained memory-heavy AI work keeps the HBM2 near NVIDIA's own 85 °C maximum even at stock. The optimizer therefore treats it as too hot at stock: power steps start under the 151 W the card actually drew, and if nothing fits, the run stays at stock and says that the HBM needs more airflow.
  - The HBM overclock itself was not tried on this card.
- **Not yet run on hardware:** the optimizer's raised clocks, because Windows test signing is off on the test PC, so the helper driver cannot load. SXM2, FHHL and V100S detection follows the PCI ID table but has not been tried on those cards.
- **The efficiency profile** is checked offline only (unit tests with a simulated card whose power follows its clocks). It has not run on hardware.
- **The depth scale (power refinement, reruns, averaged pick) and the startup task (`--apply-saved`, `--autostart`)** are checked offline only (unit tests, Windows cross-build). They have not run on hardware; the scheduled task has not been created on a real PC yet.
