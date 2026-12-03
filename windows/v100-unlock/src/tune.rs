//! Finding the fastest settings for AI work under a temperature limit.
//!
//! The search never starts high: it measures stock first, then walks up one
//! knob at a time, keeping a step only if it passed every check.
//!
//! 0. Start at stock or at the minimums: if stock itself runs over the
//!    temperature limit (common with air coolers on a passive card), the
//!    search starts from the lowest power limit and the lowest core clock
//!    instead, then climbs: the core clock up its ladder at that power
//!    while it holds, then the power limit up in 25 W steps while each
//!    step is faster. The highest setting that holds is where the rest of
//!    the search starts. Only a card too hot even at the minimums is not
//!    tuned.
//! 1. Memory: HBM2 NDIV up the ladder (65, 69, 72, 75, 78, 80, 82) at stock
//!    core clock. At the first failure the gap to the last good step is
//!    walked one NDIV (13.5 MHz) at a time to find the exact edge. If the
//!    failure was an error (ECC, a data mismatch or a refused clock change)
//!    rather than heat, the result keeps one NDIV below the highest clock
//!    that passed, as daily headroom.
//! 2. Core: NVIDIA application clocks up from the default, at the chosen
//!    memory clock. Heat or errors end the walk.
//! 3. Power: if the core walk was stopped by heat, lower power limits are
//!    tried at the next core clock (less heat, often more net speed). If it
//!    was not, and the card allows a higher limit, higher limits are tried.
//!    The efficiency profile instead walks the limit down from the power the
//!    card drew, while each step does more work per watt.
//! 4. Pick: the fastest setting, except that among settings within
//!    [`EFFICIENT_WITHIN`] points of it the one with the least power, then
//!    the lowest memory clock, then the lowest core clock wins: the same
//!    speed for less heat and less stress.
//! 5. Soak: the pick runs much longer. If it fails, the core clock and then
//!    the memory clock step down until a soak passes.
//!
//! "Fastest for AI" depends on the work, so the score is a weighted
//! geometric mean of memory bandwidth (LLM token generation reads every
//! weight once per token, so it is bandwidth-bound) and FP16 tensor
//! throughput (prompt processing, training and image generation are
//! compute-bound), relative to stock: see [`Profile`]. The efficiency
//! profile divides that speed by the board power the trial drew, so it
//! scores work per watt (tokens per joule for LLM serving) instead.
//!
//! A trial's temperature verdict is judged on where the temperature is
//! heading, not only on the hottest reading of a short run: see [`settle`].
//!
//! The hardware side is behind [`Rig`], so the search is tested without a GPU.

/// One combination of knobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    /// HBM2 PLL NDIV; 65 is stock (877.5 MHz).
    pub ndiv: u8,
    /// NVIDIA application clock for the core, MHz.
    pub core_mhz: u32,
    /// Board power limit, W.
    pub power_w: u32,
}

/// How a trial ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// Went over the temperature limit.
    TooHot,
    /// New ECC errors, or the data or tensor results did not check out.
    Errors,
    /// The setting could not be applied, or the load did not run.
    Unstable,
    /// The user pressed Stop.
    Stopped,
}

/// The result of running one setting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Trial {
    pub setting: Setting,
    pub verdict: Verdict,
    /// Device-to-device copy bandwidth, GB/s (slowest card).
    pub bandwidth_gbs: f64,
    /// FP16 tensor-core throughput, TFLOPS (slowest card).
    pub tensor_tflops: f64,
    /// Hottest reading during the trial, °C.
    pub max_temp_c: u32,
    /// Hottest HBM2 reading, °C; 0 if the card does not report it.
    pub max_mem_temp_c: u32,
    /// Where the GPU temperature was heading ([`settle`]), °C; 0 if unknown.
    pub settle_temp_c: u32,
    /// Where the HBM2 temperature was heading, °C; 0 if unknown.
    pub settle_mem_temp_c: u32,
    /// Average board power, W.
    pub avg_power_w: f64,
    /// Average core clock, MHz.
    pub avg_core_mhz: f64,
}

/// Which part of the search a trial belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Baseline,
    Memory,
    Core,
    Power,
    /// Stock ran too hot: climbing from the lowest power limit and core
    /// clock.
    Climb,
    /// A top candidate measured again, so the pick is not decided by one
    /// lucky (or unlucky) run.
    Confirm,
    Soak,
}

/// What the user will run, which sets how much memory bandwidth counts
/// against tensor throughput in the score.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Profile {
    /// LLM chat and text generation: token generation streams every weight
    /// from memory once per token, so bandwidth dominates.
    Llm,
    /// Both, equally.
    #[default]
    Balanced,
    /// Training, fine-tuning, image and video generation: large matrix
    /// multiplies on the tensor cores dominate.
    Training,
    /// The most LLM work per watt: the LLM speed blend divided by the board
    /// power drawn, for cards that run all day or are held back by heat.
    /// Speed below [`EFFICIENT_MIN_SPEED`] of stock is penalised, so it
    /// does not win by simply running slowly.
    Efficient,
}

impl Profile {
    pub const ALL: [Profile; 4] = [Profile::Llm, Profile::Balanced, Profile::Training, Profile::Efficient];

    /// The share of the score that memory bandwidth carries; the rest is
    /// tensor throughput.
    pub fn bandwidth_weight(self) -> f64 {
        match self {
            Profile::Llm | Profile::Efficient => 0.75,
            Profile::Balanced => 0.5,
            Profile::Training => 0.25,
        }
    }

    /// The config file word.
    pub fn key(self) -> &'static str {
        match self {
            Profile::Llm => "llm",
            Profile::Balanced => "balanced",
            Profile::Training => "training",
            Profile::Efficient => "efficient",
        }
    }

    pub fn from_key(key: &str) -> Option<Profile> {
        Profile::ALL.into_iter().find(|p| p.key() == key.trim().to_ascii_lowercase())
    }

    pub fn label(self) -> &'static str {
        match self {
            Profile::Llm => "LLMs: chat and text generation",
            Profile::Balanced => "Balanced: LLMs and training",
            Profile::Training => "Training and image generation",
            Profile::Efficient => "Efficiency: LLM work per watt",
        }
    }

    pub fn next(self) -> Profile {
        match self {
            Profile::Llm => Profile::Balanced,
            Profile::Balanced => Profile::Training,
            Profile::Training => Profile::Efficient,
            Profile::Efficient => Profile::Llm,
        }
    }

    /// Scores work per watt rather than speed.
    pub fn per_watt(self) -> bool {
        self == Profile::Efficient
    }
}

/// What the search may try.
#[derive(Clone, Debug)]
pub struct Limits {
    pub profile: Profile,
    /// NDIV ladder, ascending, starting at stock (65).
    pub ndivs: Vec<u8>,
    /// Core clocks, ascending, starting at the default application clock.
    pub cores: Vec<u32>,
    /// Core clocks under the default, ascending, starting at the lowest:
    /// where the climb starts when stock runs too hot.
    pub cores_low: Vec<u32>,
    pub power_default_w: u32,
    pub power_min_w: u32,
    pub power_max_w: u32,
    /// Efficiency profile: after the 25 W walk, limits this far apart are
    /// tried around the best one (25 = no refinement).
    pub fine_step_w: u32,
    /// The top candidates measured once more before the pick (0 = none).
    pub confirm: usize,
}

/// How long and how finely a search runs, from depth 1 (fast) to 10 (slow,
/// most in depth). Depth 3 is the old quick search; depth 9 has the old
/// thorough mode's 2-minute trials but searches more (and takes longer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Depth {
    pub level: u8,
    /// Seconds per trial.
    pub trial_s: u64,
    /// Seconds of the final soak.
    pub soak_s: u64,
    /// The longest the stock heat soak runs.
    pub warmup_s: u64,
    /// Core clocks on the ladder, the default included.
    pub cores: usize,
    /// See [`Limits::fine_step_w`].
    pub fine_step_w: u32,
    /// See [`Limits::confirm`].
    pub confirm: usize,
}

impl Depth {
    pub const DEFAULT: u8 = 3;

    pub fn of(level: u8) -> Depth {
        let level = level.clamp(1, 10);
        let i = level as usize - 1;
        Depth {
            level,
            trial_s: [15, 20, 25, 30, 40, 50, 60, 90, 120, 180][i],
            soak_s: [60, 90, 120, 240, 300, 600, 900, 1200, 1500, 1800][i],
            warmup_s: [180, 240, 300, 300, 360, 420, 480, 600, 720, 900][i],
            cores: [3, 4, 6, 6, 6, 7, 8, 10, 12, 16][i],
            fine_step_w: [25, 25, 25, 10, 10, 10, 5, 5, 5, 5][i],
            confirm: [0, 0, 0, 0, 1, 2, 2, 3, 3, 4][i],
        }
    }

    /// A rough run time in minutes for a search that walks `memory_steps`
    /// memory clocks (0 when the memory stays at stock).
    pub fn minutes(&self, memory_steps: usize, per_watt: bool) -> u64 {
        let fine = self.fine_step_w.max(1);
        // the efficiency walk usually takes about 4 steps, then both sides
        // of the best one at each fine step under 25 W
        let power = if per_watt { 4 + if fine < POWER_STEP_W { 2 * ((POWER_STEP_W - 1) / fine) as usize } else { 0 } } else { 3 };
        // confirm: the reruns plus about as many again while the pick settles
        let trials = memory_steps + self.cores.saturating_sub(1) + power + 2 * self.confirm;
        // trials plus a little time to apply each setting
        (self.warmup_s + trials as u64 * (self.trial_s + 8) + self.soak_s).div_ceil(60)
    }
}

/// Power steps tried in phase 3.
pub const POWER_STEP_W: u32 = 25;
/// The most power steps tried in either direction.
pub const POWER_STEPS: u32 = 3;
/// Soak attempts before giving up and keeping stock.
pub const SOAK_ATTEMPTS: usize = 4;
/// A step must beat the best so far by this many score points to count;
/// smaller differences are measurement noise.
pub const NOISE: f64 = 0.5;
/// Settings this close to the fastest (score points, about 1%) count as
/// equally fast, and the cheapest of them is kept.
pub const EFFICIENT_WITHIN: f64 = 1.0;
/// The efficiency profile's speed floor, as a share of stock speed: below
/// it the work-per-watt score is scaled down by the shortfall.
pub const EFFICIENT_MIN_SPEED: f64 = 0.9;
/// The most power steps the efficiency profile walks down.
pub const EFFICIENT_POWER_STEPS: u32 = 8;

impl Limits {
    /// The HBM NDIV ladder used by the optimizer.
    pub const NDIV_LADDER: [u8; 7] = [65, 69, 72, 75, 78, 80, 82];

    /// The memory ladder for a card that ships at `stock`: stock first,
    /// then the ladder's steps above it. A V100S (stock 82) gets [82] only.
    pub fn ndiv_ladder(stock: u8) -> Vec<u8> {
        let mut v = vec![stock];
        v.extend(Self::NDIV_LADDER.iter().copied().filter(|&n| n > stock));
        v
    }

    pub fn stock(&self) -> Setting {
        Setting { ndiv: self.ndivs[0], core_mhz: self.cores[0], power_w: self.power_default_w }
    }

    /// AI score of `t` against `base` for this search's profile.
    pub fn score(&self, t: &Trial, base: &Trial) -> f64 {
        score_for(t, base, self.profile)
    }
}

/// Runs one setting on the hardware and reports how it went. A soak runs
/// longer than a normal trial.
pub trait Rig {
    fn trial(&mut self, setting: Setting, phase: Phase) -> Trial;
}

/// Balanced AI score of `t` relative to `base`: 100 = stock.
pub fn score(t: &Trial, base: &Trial) -> f64 {
    score_for(t, base, Profile::Balanced)
}

/// AI score of `t` relative to `base` for `profile`: 100 = stock. A
/// weighted geometric mean, so a 10% gain in either counts in proportion
/// to its weight whatever the units.
///
/// For [`Profile::Efficient`] it is work per watt instead: the LLM speed
/// blend divided by the average board power, relative to stock's, scaled
/// down when speed falls under [`EFFICIENT_MIN_SPEED`] of stock.
pub fn score_for(t: &Trial, base: &Trial, profile: Profile) -> f64 {
    let speed = speed_for(t, base, profile);
    if !profile.per_watt() {
        return speed;
    }
    if t.avg_power_w <= 0.0 || base.avg_power_w <= 0.0 {
        return 0.0;
    }
    let ratio = speed / 100.0;
    let per_watt = ratio / (t.avg_power_w / base.avg_power_w);
    let floor = if ratio < EFFICIENT_MIN_SPEED { ratio / EFFICIENT_MIN_SPEED } else { 1.0 };
    100.0 * per_watt * floor
}

/// Speed of `t` relative to `base` for `profile` (the efficiency profile
/// uses the LLM blend): 100 = stock.
pub fn speed_for(t: &Trial, base: &Trial, profile: Profile) -> f64 {
    weighted(t.bandwidth_gbs, t.tensor_tflops, base.bandwidth_gbs, base.tensor_tflops, profile)
}

/// The score formula on raw numbers.
pub fn weighted(bw: f64, tensor: f64, bw0: f64, tensor0: f64, profile: Profile) -> f64 {
    if bw0 <= 0.0 || tensor0 <= 0.0 || bw <= 0.0 || tensor <= 0.0 {
        return 0.0;
    }
    let w = profile.bandwidth_weight();
    100.0 * (bw / bw0).powf(w) * (tensor / tensor0).powf(1.0 - w)
}

/// Where a temperature that is still climbing will settle, from samples
/// of (seconds, °C) taken while a constant load runs.
///
/// A card under constant power heats like a first-order system,
/// T(t) = T∞ − (T∞ − T₀)·e^(−t/τ). The later two thirds of the run are cut
/// into three equal windows; with their means T₁, T₂, T₃ the ratio
/// r = (T₃ − T₂)/(T₂ − T₁) is e^(−Δ/τ), and T∞ = T₃ + (T₃ − T₂)·r/(1 − r).
/// Falling or flat temperatures settle at the last window.
///
/// None when the run cannot tell: fewer than 12 samples over 9 s, or a
/// rise that is still a straight line (r > [`SETTLE_MAX_R`]). On a passive
/// V100 a cold card climbs linearly for minutes, and extrapolating that
/// line is a guess, not a measurement; the optimizer heat-soaks the card
/// at stock first so later trials start near their equilibrium instead.
/// The predicted rise is capped at 25 °C.
/// The largest window-to-window rise ratio [`settle`] extrapolates.
pub const SETTLE_MAX_R: f64 = 0.85;

pub fn settle(trace: &[(f64, f64)]) -> Option<f64> {
    let (first, last) = (trace.first()?.0, trace.last()?.0);
    if trace.len() < 12 || last - first < 9.0 {
        return None;
    }
    let from = first + (last - first) / 3.0;
    let width = (last - from) / 3.0;
    let mean = |k: usize| {
        let (a, b) = (from + width * k as f64, from + width * (k + 1) as f64);
        let v: Vec<f64> = trace.iter().filter(|(t, _)| *t >= a && (*t < b || k == 2)).map(|(_, c)| *c).collect();
        (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
    };
    let (t1, t2, t3) = (mean(0)?, mean(1)?, mean(2)?);
    let (d1, d2) = (t2 - t1, t3 - t2);
    let peak = trace.iter().map(|(_, c)| *c).fold(f64::MIN, f64::max);
    if d2 <= 0.05 || d1 <= 0.05 {
        // flat, falling, or a step: no further climb to predict
        return Some(t3.max(trace.last()?.1).min(peak.max(t3)));
    }
    let r = d2 / d1;
    if r > SETTLE_MAX_R {
        return None;
    }
    let rise = (d2 * r / (1.0 - r)).min(25.0);
    Some(t3 + rise)
}

/// The search result.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub baseline: Trial,
    /// The setting to keep: a soak passed with it (or it is stock).
    pub best: Trial,
    pub trials: Vec<Trial>,
    /// The user stopped the search; the caller should return to stock.
    pub stopped: bool,
}

/// Runs the search. `report` sees every trial as it finishes, with the
/// trial the scores are relative to.
/// Fails only when no setting, stock or cooled, passes (then nothing can be tuned):
/// with the stock trial when heat was the cause, else with the trial that failed.
pub fn optimize(
    rig: &mut dyn Rig,
    limits: &Limits,
    report: &mut dyn FnMut(&Trial, Phase, &Trial),
) -> Result<Outcome, Trial> {
    let mut trials = Vec::new();
    let mut run = |rig: &mut dyn Rig, s: Setting, phase: Phase, trials: &mut Vec<Trial>, base: Option<&Trial>| {
        let t = rig.trial(s, phase);
        trials.push(t);
        report(&t, phase, base.unwrap_or(&t));
        t
    };

    let base = run(rig, limits.stock(), Phase::Baseline, &mut trials, None);
    let stop = |best: Trial, trials: Vec<Trial>| Ok(Outcome { baseline: base, best, trials, stopped: true });

    // 0. too hot at stock: start from the minimums instead (the lowest
    // power limit and the lowest core clock) and climb, keeping each step
    // that holds
    let mut climb_hot_core = None;
    let start = match base.verdict {
        Verdict::Pass => base,
        Verdict::TooHot => {
            let mut ladder = limits.cores_low.clone();
            ladder.push(limits.cores[0]);
            let floor = Setting { core_mhz: ladder[0], power_w: limits.power_min_w, ..base.setting };
            let first = run(rig, floor, Phase::Climb, &mut trials, Some(&base));
            match first.verdict {
                Verdict::Pass => {}
                Verdict::Stopped => return stop(base, trials),
                Verdict::TooHot => return Err(base),
                _ => return Err(first),
            }
            let better_climb = |t: &Trial, than: &Trial| limits.score(t, &base) > limits.score(than, &base) + NOISE;
            // core up at the lowest power while it holds; the highest clock
            // that is no slower is kept (a clock the power limit holds back
            // can measure slower than a lower one)
            let mut held = first;
            for &core in &ladder[1..] {
                let t = run(rig, Setting { core_mhz: core, ..held.setting }, Phase::Climb, &mut trials, Some(&base));
                match t.verdict {
                    Verdict::Pass if limits.score(&t, &base) >= limits.score(&held, &base) - NOISE => held = t,
                    Verdict::Pass => {}
                    Verdict::Stopped => return stop(held, trials),
                    Verdict::TooHot => {
                        climb_hot_core = Some(core);
                        break;
                    }
                    _ => break,
                }
            }
            // then power up while the limit holds the clock back: a step
            // that is no faster means the limit no longer binds
            let mut power = held.setting.power_w;
            while power + POWER_STEP_W <= base.setting.power_w {
                power += POWER_STEP_W;
                let t = run(rig, Setting { power_w: power, ..held.setting }, Phase::Climb, &mut trials, Some(&base));
                match t.verdict {
                    Verdict::Pass if better_climb(&t, &held) => held = t,
                    Verdict::Stopped => return stop(held, trials),
                    _ => break,
                }
            }
            held
        }
        _ => return Err(base),
    };
    // Scores are relative to stock's measured speed even when stock ran too
    // hot: a cooled setting honestly shows as under 100.
    let reference = if base.bandwidth_gbs > 0.0 && base.tensor_tflops > 0.0 { base } else { start };
    let done = |best: Trial, trials: Vec<Trial>, stopped: bool| Ok(Outcome { baseline: reference, best, trials, stopped });
    let sc = |t: &Trial| limits.score(t, &reference);
    let better = |t: &Trial, than: &Trial| sc(t) > sc(than) + NOISE;
    // every passing trial the pick may choose from
    let mut eligible = vec![start];

    // 1. memory: the ladder, then the exact edge one NDIV at a time
    let mut passed = vec![start];
    let mut failure = None;
    for &ndiv in limits.ndivs.iter().filter(|&&n| n > start.setting.ndiv) {
        let t = run(rig, Setting { ndiv, ..start.setting }, Phase::Memory, &mut trials, Some(&reference));
        match t.verdict {
            Verdict::Pass => passed.push(t),
            Verdict::Stopped => return done(start, trials, true),
            other => {
                failure = Some((ndiv, other));
                break;
            }
        }
    }
    if let Some((failed_at, _)) = failure {
        let top = passed.last().expect("start passed").setting.ndiv;
        for ndiv in top + 1..failed_at {
            let t = run(rig, Setting { ndiv, ..start.setting }, Phase::Memory, &mut trials, Some(&reference));
            match t.verdict {
                Verdict::Pass => passed.push(t),
                Verdict::Stopped => return done(start, trials, true),
                other => {
                    failure = Some((ndiv, other));
                    break;
                }
            }
        }
    }
    if matches!(failure, Some((_, Verdict::Errors | Verdict::Unstable))) && passed.len() > 1 {
        // one NDIV of headroom below the highest clock that passed
        let keep = passed.last().expect("start passed").setting.ndiv - 1;
        passed.retain(|t| t.setting.ndiv <= keep);
        let measured = passed.last().map(|t| t.setting.ndiv);
        if keep > start.setting.ndiv && measured != Some(keep) {
            let t = run(rig, Setting { ndiv: keep, ..start.setting }, Phase::Memory, &mut trials, Some(&reference));
            match t.verdict {
                Verdict::Pass => passed.push(t),
                Verdict::Stopped => return done(start, trials, true),
                _ => {}
            }
        }
    }
    eligible.extend(passed.iter().skip(1).copied());
    let mut best = passed.iter().copied().fold(start, |b, t| if better(&t, &b) { t } else { b });
    let memory = best.setting;

    // 2. core
    let mut too_hot_at = None;
    for &core in limits.cores.iter().filter(|&&c| c > memory.core_mhz && climb_hot_core.is_none_or(|h| c < h)) {
        let t = run(rig, Setting { core_mhz: core, ..memory }, Phase::Core, &mut trials, Some(&reference));
        match t.verdict {
            Verdict::Pass => {
                eligible.push(t);
                if better(&t, &best) {
                    best = t;
                } else if limits.profile.per_watt() {
                    break; // a higher clock that costs more than it gives
                }
            }
            Verdict::Stopped => return done(best, trials, true),
            Verdict::TooHot => {
                too_hot_at = Some(core);
                break;
            }
            _ => break,
        }
    }

    // 3. power
    if limits.profile.per_watt() {
        // down from the power the best setting drew while the steps do at
        // least as much work per watt (a limit above the draw changes
        // nothing, and the first step under it may still barely bind, so a
        // step within the noise does not end the walk; a worse one does)
        let drawn = (best.avg_power_w.max(0.0) as u32 / POWER_STEP_W + 1) * POWER_STEP_W;
        let mut power = best.setting.power_w.min(drawn);
        for _ in 0..EFFICIENT_POWER_STEPS {
            if power < limits.power_min_w + POWER_STEP_W {
                break;
            }
            power -= POWER_STEP_W;
            let t = run(rig, Setting { power_w: power, ..best.setting }, Phase::Power, &mut trials, Some(&reference));
            match t.verdict {
                Verdict::Pass => {
                    eligible.push(t);
                    if better(&t, &best) {
                        best = t;
                    } else if sc(&t) < sc(&best) - NOISE {
                        break; // past the most efficient limit
                    }
                }
                Verdict::Stopped => return done(best, trials, true),
                _ => break,
            }
        }
        // refine: finer limits on both sides of the best 25 W step
        if limits.fine_step_w > 0 && limits.fine_step_w < POWER_STEP_W {
            let center = best.setting.power_w;
            let top = best.setting.power_w.max(drawn.min(start.setting.power_w));
            let mut k = 1;
            while k * limits.fine_step_w < POWER_STEP_W {
                for p in [center.saturating_sub(k * limits.fine_step_w), center + k * limits.fine_step_w] {
                    if p < limits.power_min_w || p > top || trials.iter().any(|t| t.setting == Setting { power_w: p, ..best.setting }) {
                        continue;
                    }
                    let t = run(rig, Setting { power_w: p, ..best.setting }, Phase::Power, &mut trials, Some(&reference));
                    match t.verdict {
                        Verdict::Pass => {
                            eligible.push(t);
                            if better(&t, &best) {
                                best = t;
                            }
                        }
                        Verdict::Stopped => return done(best, trials, true),
                        _ => {}
                    }
                }
                k += 1;
            }
        }
    } else if let Some(core) = too_hot_at {
        let mut power = best.setting.power_w;
        for _ in 0..POWER_STEPS {
            power = power.saturating_sub(POWER_STEP_W);
            if power < limits.power_min_w {
                break;
            }
            let t = run(rig, Setting { core_mhz: core, power_w: power, ..best.setting }, Phase::Power, &mut trials, Some(&reference));
            match t.verdict {
                Verdict::Pass => {
                    eligible.push(t);
                    if better(&t, &best) {
                        best = t;
                    }
                    break;
                }
                Verdict::Stopped => return done(best, trials, true),
                _ => {}
            }
        }
    } else if limits.power_max_w > best.setting.power_w && start.setting.power_w >= limits.power_default_w {
        // (a card cooled in step 0 already ran too hot at more power)
        let mut power = best.setting.power_w;
        for _ in 0..POWER_STEPS {
            power = (power + POWER_STEP_W).min(limits.power_max_w);
            let t = run(rig, Setting { power_w: power, ..best.setting }, Phase::Power, &mut trials, Some(&reference));
            match t.verdict {
                Verdict::Pass => eligible.push(t),
                Verdict::Stopped => return done(best, trials, true),
                _ => break,
            }
            if better(&t, &best) {
                best = t;
            } else {
                break; // no gain from more power
            }
            if power == limits.power_max_w {
                break;
            }
        }
    }

    // 4. confirm: the top candidates run once more; the pick then uses
    // each setting's average, and a setting that fails its rerun is out
    if limits.confirm > 0 {
        let mut ranked: Vec<Trial> = Vec::new();
        for t in &eligible {
            if !ranked.iter().any(|r| r.setting == t.setting) {
                ranked.push(*t);
            }
        }
        ranked.sort_by(|a, b| sc(b).total_cmp(&sc(a)));
        for c in ranked.into_iter().take(limits.confirm) {
            let t = run(rig, c.setting, Phase::Confirm, &mut trials, Some(&reference));
            match t.verdict {
                Verdict::Pass => eligible.push(t),
                Verdict::Stopped => return done(best, trials, true),
                _ => eligible.retain(|e| e.setting != c.setting),
            }
        }
        // then until the pick is a setting measured at least twice: the
        // cheapest-within-the-noise rule may land on one not in the top few
        for _ in 0..limits.confirm {
            let Some(p) = pick(&eligible, |t| sc(t)) else { break };
            if eligible.iter().filter(|e| e.setting == p.setting).count() >= 2 {
                break;
            }
            let t = run(rig, p.setting, Phase::Confirm, &mut trials, Some(&reference));
            match t.verdict {
                Verdict::Pass => eligible.push(t),
                Verdict::Stopped => return done(best, trials, true),
                _ => eligible.retain(|e| e.setting != p.setting),
            }
        }
        // only settings measured twice can win, if any are left
        let twice: Vec<Trial> =
            eligible.iter().filter(|t| eligible.iter().filter(|e| e.setting == t.setting).count() >= 2).copied().collect();
        if !twice.is_empty() {
            eligible = twice;
        }
        if eligible.is_empty() {
            eligible.push(start);
        }
    }

    // 5. pick: the cheapest of the settings as fast as the fastest
    let pick = pick(&eligible, |t| sc(t)).unwrap_or(best);

    // 6. soak, stepping down until one passes
    let mut candidate = pick.setting;
    for _ in 0..SOAK_ATTEMPTS {
        if candidate == start.setting && start.setting == base.setting {
            break;
        }
        let t = run(rig, candidate, Phase::Soak, &mut trials, Some(&reference));
        match t.verdict {
            Verdict::Pass => return done(t, trials, false),
            Verdict::Stopped => return done(start, trials, true),
            _ => candidate = step_down(candidate, limits),
        }
    }
    if start.setting == base.setting {
        return done(start, trials, false); // stock, which passed
    }
    // A cooled start only passed a short trial: it is kept only if it
    // passes a soak too (unless that soak already ran and failed).
    // (Later trials at the start setting can only be its soaks.)
    let last = trials.iter().rev().find(|t| t.setting == start.setting).copied();
    let t = match last {
        Some(t) if t.verdict != Verdict::Pass => t,
        _ => run(rig, start.setting, Phase::Soak, &mut trials, Some(&reference)),
    };
    match t.verdict {
        Verdict::Pass => done(t, trials, false),
        Verdict::Stopped => done(start, trials, true),
        // too hot even cooled: like a card too hot at every power limit
        Verdict::TooHot => Err(base),
        // failed for another reason (errors, an apply failure): say that
        _ => Err(t),
    }
}

/// Among `passed`, the fastest by `score`, except that any within
/// [`EFFICIENT_WITHIN`] of it with less power, then a lower memory clock,
/// then a lower core clock is preferred.
///
/// A setting measured more than once counts with its average score, and
/// the trial returned for it is its latest.
pub fn pick(passed: &[Trial], score: impl Fn(&Trial) -> f64) -> Option<Trial> {
    let mut groups: Vec<(Trial, f64, u32)> = Vec::new(); // (latest, sum, count)
    for t in passed {
        match groups.iter_mut().find(|g| g.0.setting == t.setting) {
            Some(g) => {
                g.0 = *t;
                g.1 += score(t);
                g.2 += 1;
            }
            None => groups.push((*t, score(t), 1)),
        }
    }
    let mean = |g: &(Trial, f64, u32)| g.1 / g.2 as f64;
    let top = groups.iter().map(mean).fold(f64::MIN, f64::max);
    groups
        .iter()
        .filter(|g| mean(g) >= top - EFFICIENT_WITHIN)
        .min_by_key(|g| (g.0.setting.power_w, g.0.setting.ndiv, g.0.setting.core_mhz))
        .map(|g| g.0)
}

/// One notch down: core clock first, then memory, then power: a raised
/// limit back to default, a default or lowered one one step lower (less heat).
pub fn step_down(s: Setting, limits: &Limits) -> Setting {
    if let Some(&core) = limits.cores.iter().chain(&limits.cores_low).filter(|&&c| c < s.core_mhz).max() {
        return Setting { core_mhz: core, ..s };
    }
    if let Some(&ndiv) = limits.ndivs.iter().rev().find(|&&n| n < s.ndiv) {
        return Setting { ndiv, ..s };
    }
    if s.power_w > limits.power_default_w {
        return Setting { power_w: limits.power_default_w, ..s };
    }
    Setting { power_w: s.power_w.saturating_sub(POWER_STEP_W).max(limits.power_min_w), ..s }
}

/// Up to `count` core clocks from `supported`: the default, the highest, and
/// evenly spaced ones between, ascending.
pub fn core_ladder(supported: &[u32], default_mhz: u32, count: usize) -> Vec<u32> {
    let mut above: Vec<u32> = supported.iter().copied().filter(|&c| c > default_mhz).collect();
    above.sort_unstable();
    above.dedup();
    let mut ladder = vec![default_mhz];
    if above.is_empty() || count < 2 {
        return ladder;
    }
    let want = (count - 1).min(above.len());
    for i in 1..=want {
        let target = default_mhz as f64 + (above[above.len() - 1] - default_mhz) as f64 * i as f64 / want as f64;
        let pick = *above
            .iter()
            .min_by_key(|&&c| (c as f64 - target).abs() as u64)
            .expect("not empty");
        if !ladder.contains(&pick) {
            ladder.push(pick);
        }
    }
    ladder.sort_unstable();
    ladder
}

/// Up to `count` core clocks from `supported` under `default_mhz`: the
/// lowest and evenly spaced ones up to the default (not included), ascending.
pub fn core_ladder_low(supported: &[u32], default_mhz: u32, count: usize) -> Vec<u32> {
    let mut below: Vec<u32> = supported.iter().copied().filter(|&c| c > 0 && c < default_mhz).collect();
    below.sort_unstable();
    below.dedup();
    let Some(&low) = below.first() else { return Vec::new() };
    let want = count.max(1).min(below.len());
    let mut ladder = Vec::new();
    for i in 0..want {
        let target = low as f64 + (default_mhz - low) as f64 * i as f64 / want as f64;
        let pick = *below.iter().min_by_key(|&&c| (c as f64 - target).abs() as u64).expect("not empty");
        if !ladder.contains(&pick) {
            ladder.push(pick);
        }
    }
    ladder.sort_unstable();
    ladder
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up card: bandwidth follows the memory clock, tensor follows
    /// the core clock (capped by power), heat follows power and clocks.
    struct Fake {
        max_temp: u32,
        errors_above_ndiv: u8,
        errors_above_core: u32,
        heat_per_mhz: f64,
        log: Vec<(Setting, Phase)>,
        stop_after: Option<usize>,
        soak_fails: usize,
        /// Draws power by its clocks (as a memory-heavy load does, under
        /// the limit) instead of always sitting at the limit.
        draws: bool,
        /// Settings with this memory clock fail when measured again.
        confirm_fails_ndiv: Option<u8>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                max_temp: 83,
                errors_above_ndiv: 82,
                errors_above_core: 2000,
                heat_per_mhz: 0.02,
                log: Vec::new(),
                stop_after: None,
                soak_fails: 0,
                draws: false,
                confirm_fails_ndiv: None,
            }
        }
    }

    impl Rig for Fake {
        fn trial(&mut self, s: Setting, phase: Phase) -> Trial {
            self.log.push((s, phase));
            let mem_w = s.ndiv as f64 - 65.0;
            let core = if self.draws {
                // draw = 100 W + 0.25 W/MHz over 1000 MHz + 1 W per NDIV
                (s.core_mhz as f64).min(1000.0 + (s.power_w as f64 - 100.0 - mem_w) / 0.25)
            } else {
                (s.core_mhz as f64).min(1230.0 + (s.power_w as f64 - 175.0) * 3.0)
            };
            let avg_power_w = if self.draws { 100.0 + (core - 1000.0) * 0.25 + mem_w } else { s.power_w as f64 };
            let temp = (60.0 + (core - 1230.0) * self.heat_per_mhz * 3.0 + (s.ndiv as f64 - 65.0) * 0.3
                + (s.power_w as f64 - 250.0) * 0.1) as u32;
            let mut verdict = if s.ndiv > self.errors_above_ndiv || s.core_mhz > self.errors_above_core {
                Verdict::Errors
            } else if temp > self.max_temp {
                Verdict::TooHot
            } else {
                Verdict::Pass
            };
            if phase == Phase::Confirm && self.confirm_fails_ndiv == Some(s.ndiv) {
                verdict = Verdict::Errors;
            }
            if phase == Phase::Soak && self.soak_fails > 0 && verdict == Verdict::Pass {
                self.soak_fails -= 1;
                verdict = Verdict::Errors;
            }
            if self.stop_after.is_some_and(|n| self.log.len() > n) {
                verdict = Verdict::Stopped;
            }
            Trial {
                setting: s,
                verdict,
                bandwidth_gbs: 800.0 * s.ndiv as f64 / 65.0,
                tensor_tflops: 90.0 * core / 1230.0,
                max_temp_c: temp,
                max_mem_temp_c: 0,
                settle_temp_c: temp,
                settle_mem_temp_c: 0,
                avg_power_w,
                avg_core_mhz: core,
            }
        }
    }

    #[test]
    fn the_memory_ladder_starts_at_each_cards_stock() {
        assert_eq!(Limits::ndiv_ladder(65), vec![65, 69, 72, 75, 78, 80, 82]);
        assert_eq!(Limits::ndiv_ladder(60), vec![60, 65, 69, 72, 75, 78, 80, 82]);
        assert_eq!(Limits::ndiv_ladder(82), vec![82]);
    }

    #[test]
    fn a_v100s_skips_the_memory_walk() {
        let mut rig = Fake::new();
        let lim = Limits { ndivs: Limits::ndiv_ladder(82), ..limits() };
        let out = optimize(&mut rig, &lim, &mut |_, _, _| {}).unwrap();
        assert!(rig.log.iter().all(|(s, _)| s.ndiv == 82));
        assert!(!rig.log.iter().any(|(_, p)| *p == Phase::Memory));
        assert!(!out.stopped);
    }

    fn limits() -> Limits {
        Limits {
            profile: Profile::Balanced,
            ndivs: Limits::NDIV_LADDER.to_vec(),
            cores: vec![1230, 1290, 1335, 1380],
            cores_low: Vec::new(),
            power_default_w: 250,
            power_min_w: 100,
            power_max_w: 250,
            fine_step_w: POWER_STEP_W,
            confirm: 0,
        }
    }

    fn search(rig: &mut Fake) -> Outcome {
        optimize(rig, &limits(), &mut |_, _, _| {}).expect("stock passes")
    }

    #[test]
    fn a_cool_stable_card_ends_at_the_top() {
        let mut rig = Fake::new();
        let out = search(&mut rig);
        assert_eq!(out.best.setting, Setting { ndiv: 82, core_mhz: 1380, power_w: 250 });
        assert_eq!(out.best.verdict, Verdict::Pass);
        assert_eq!(rig.log[0], (limits().stock(), Phase::Baseline), "starts at stock");
        assert_eq!(rig.log.last().unwrap().1, Phase::Soak, "ends with a soak");
        assert!(score(&out.best, &out.baseline) > 100.0);
    }

    #[test]
    fn memory_errors_find_the_exact_edge_and_keep_one_ndiv_of_headroom() {
        let mut rig = Fake::new();
        rig.errors_above_ndiv = 78; // 79 and up fail
        let out = search(&mut rig);
        let memory: Vec<u8> = rig.log.iter().filter(|(_, p)| *p == Phase::Memory).map(|(s, _)| s.ndiv).collect();
        assert_eq!(memory, vec![69, 72, 75, 78, 80, 79, 77], "ladder, the gap, then the headroom step");
        assert_eq!(out.best.setting.ndiv, 77);
        assert!(!rig.log.iter().any(|(s, _)| s.ndiv == 82), "never tries above the first failure");
    }

    #[test]
    fn headroom_already_measured_is_not_run_again() {
        let mut rig = Fake::new();
        rig.errors_above_ndiv = 73; // 75 fails, then 74 fails: keep 72
        let out = search(&mut rig);
        let memory: Vec<u8> = rig.log.iter().filter(|(_, p)| *p == Phase::Memory).map(|(s, _)| s.ndiv).collect();
        assert_eq!(memory, vec![69, 72, 75, 73, 74]);
        assert_eq!(out.best.setting.ndiv, 72);
    }

    #[test]
    fn the_walk_goes_up_one_step_at_a_time() {
        let mut rig = Fake::new();
        search(&mut rig);
        let memory: Vec<u8> = rig.log.iter().filter(|(_, p)| *p == Phase::Memory).map(|(s, _)| s.ndiv).collect();
        assert_eq!(memory, vec![69, 72, 75, 78, 80, 82]);
    }

    #[test]
    fn heat_trades_power_for_core_clock() {
        let mut rig = Fake::new();
        rig.heat_per_mhz = 0.2; // 1290 MHz is 96 °C at 250 W
        let out = search(&mut rig);
        assert!(rig.log.iter().any(|(_, p)| *p == Phase::Power), "tries lower power");
        assert!(out.best.max_temp_c <= 83);
        assert!(rig.log.iter().filter(|(_, p)| *p == Phase::Power).all(|(s, _)| s.power_w < 250));
    }

    #[test]
    fn core_errors_keep_the_last_good_core_clock() {
        let mut rig = Fake::new();
        rig.errors_above_core = 1300;
        let out = search(&mut rig);
        assert_eq!(out.best.setting.core_mhz, 1290);
    }

    #[test]
    fn a_failed_soak_steps_down() {
        let mut rig = Fake::new();
        rig.soak_fails = 1;
        let out = search(&mut rig);
        assert_eq!(out.best.setting, Setting { ndiv: 82, core_mhz: 1335, power_w: 250 });
    }

    #[test]
    fn stop_returns_at_once() {
        let mut rig = Fake::new();
        rig.stop_after = Some(3);
        let out = search(&mut rig);
        assert!(out.stopped);
        assert_eq!(rig.log.len(), 4);
    }

    #[test]
    fn a_card_too_hot_at_stock_climbs_from_the_minimum_power() {
        let mut rig = Fake::new();
        rig.max_temp = 50; // 150 W is the highest that stays under
        let out = search(&mut rig);
        let climb: Vec<u32> = rig.log.iter().filter(|(_, p)| *p == Phase::Climb).map(|(s, _)| s.power_w).collect();
        assert_eq!(climb, vec![100, 125, 150, 175], "up from the minimum one step at a time, to the first too hot");
        assert!(out.best.setting.power_w <= 150);
        assert!(out.best.max_temp_c <= 50);
        assert_eq!(out.best.verdict, Verdict::Pass);
        assert_eq!(out.baseline.setting, limits().stock(), "scores stay relative to stock's own speed");
        let hot = rig.log.iter().position(|(s, p)| *p == Phase::Climb && s.power_w == 175).unwrap();
        assert!(rig.log[hot + 1..].iter().all(|(s, _)| s.power_w <= 150), "never back to a power limit that ran too hot");
    }

    /// Clocks follow the core clock, capped by the power limit; too hot
    /// over 900 MHz.
    struct Low(Vec<(Setting, Phase)>);
    impl Rig for Low {
        fn trial(&mut self, s: Setting, phase: Phase) -> Trial {
            self.0.push((s, phase));
            let core = (s.core_mhz as f64).min(s.power_w as f64 / 0.1);
            Trial {
                setting: s,
                verdict: if core > 900.0 { Verdict::TooHot } else { Verdict::Pass },
                bandwidth_gbs: core,
                tensor_tflops: core / 10.0,
                max_temp_c: 70,
                max_mem_temp_c: 80,
                settle_temp_c: 0,
                settle_mem_temp_c: 0,
                avg_power_w: core * 0.1,
                avg_core_mhz: core,
            }
        }
    }

    #[test]
    fn the_climb_raises_the_core_clock_then_the_power() {
        let mut rig = Low(Vec::new());
        let lim = Limits { ndivs: vec![65], cores: vec![1230, 1380], cores_low: vec![135, 400, 700, 1000], ..limits() };
        let out = optimize(&mut rig, &lim, &mut |_, _, _| {}).unwrap();
        let climb: Vec<(u32, u32)> =
            rig.0.iter().filter(|(_, p)| *p == Phase::Climb).map(|(s, _)| (s.core_mhz, s.power_w)).collect();
        // 1000 MHz runs too hot; 125 W adds nothing at 700 MHz
        assert_eq!(climb, vec![(135, 100), (400, 100), (700, 100), (1000, 100), (700, 125)]);
        assert_eq!(out.best.setting, Setting { ndiv: 65, core_mhz: 700, power_w: 100 });
        assert!(!rig.0.iter().any(|(s, p)| *p == Phase::Core && s.core_mhz >= 1000), "no clock already too hot is tried again");
        assert_eq!(rig.0.last().unwrap().1, Phase::Soak);
    }

    #[test]
    fn the_climb_raises_the_power_while_the_limit_holds_the_clock_back() {
        let mut rig = Low(Vec::new());
        // clocks are capped at 10 MHz per W, too hot over 900 MHz
        let lim = Limits { ndivs: vec![65], cores: vec![1230], cores_low: vec![135, 600], power_min_w: 50, ..limits() };
        let out = optimize(&mut rig, &lim, &mut |_, _, _| {}).unwrap();
        let climb: Vec<(u32, u32)> =
            rig.0.iter().filter(|(_, p)| *p == Phase::Climb).map(|(s, _)| (s.core_mhz, s.power_w)).collect();
        // 50 W caps everything at 500 MHz; 75 W runs 750; 100 W runs 1000, too hot
        assert_eq!(climb, vec![(135, 50), (600, 50), (1230, 50), (1230, 75), (1230, 100)]);
        assert_eq!(out.best.setting, Setting { ndiv: 65, core_mhz: 1230, power_w: 75 });
        assert!(rig.0.iter().skip_while(|(_, p)| *p != Phase::Climb).all(|(s, _)| s.power_w <= 100));
    }

    #[test]
    fn the_climb_keeps_a_lower_clock_that_measured_faster() {
        /// Like [`Low`], but a clock over what the power limit allows
        /// throttles and runs 10% slower than the cap.
        struct Throttles(Vec<(Setting, Phase)>);
        impl Rig for Throttles {
            fn trial(&mut self, s: Setting, phase: Phase) -> Trial {
                let mut t = Low(Vec::new()).trial(s, phase);
                self.0.push((s, phase));
                if s.core_mhz as f64 > s.power_w as f64 / 0.1 {
                    t.bandwidth_gbs *= 0.9;
                    t.tensor_tflops *= 0.9;
                }
                t
            }
        }
        let mut rig = Throttles(Vec::new());
        let lim = Limits { ndivs: vec![65], cores: vec![1230], cores_low: vec![135, 500, 800], power_min_w: 50, ..limits() };
        optimize(&mut rig, &lim, &mut |_, _, _| {}).unwrap();
        let climb: Vec<(u32, u32)> =
            rig.0.iter().filter(|(_, p)| *p == Phase::Climb).map(|(s, _)| (s.core_mhz, s.power_w)).collect();
        // 500 MHz fits 50 W exactly; 800 and 1230 throttle: the power climb starts from 500
        assert_eq!(&climb[..4], &[(135, 50), (500, 50), (800, 50), (1230, 50)]);
        assert_eq!(climb[4], (500, 75));
    }

    #[test]
    fn a_failed_soak_after_the_climb_steps_down_the_low_ladder() {
        let lim = Limits { cores_low: vec![135, 400, 700], ..limits() };
        assert_eq!(step_down(Setting { ndiv: 65, core_mhz: 700, power_w: 125 }, &lim).core_mhz, 400);
        assert_eq!(step_down(Setting { ndiv: 65, core_mhz: 1290, power_w: 250 }, &lim).core_mhz, 1230);
        assert_eq!(step_down(Setting { ndiv: 65, core_mhz: 1230, power_w: 250 }, &lim).core_mhz, 700);
    }

    #[test]
    fn the_low_ladder_spreads_from_the_lowest_clock_to_the_default() {
        let supported: Vec<u32> = (135..=1380).step_by(7).collect();
        let l = core_ladder_low(&supported, 1230, 4);
        assert_eq!(l[0], 135);
        assert_eq!(l.len(), 4);
        assert!(l.windows(2).all(|w| w[0] < w[1]) && *l.last().unwrap() < 1230);
        assert!(core_ladder_low(&[1230, 1380], 1230, 4).is_empty());
    }

    #[test]
    fn a_card_too_hot_even_at_minimum_power_is_not_tuned() {
        let mut rig = Fake::new();
        rig.max_temp = 20;
        assert!(optimize(&mut rig, &limits(), &mut |_, _, _| {}).is_err());
        assert!(rig.log.iter().all(|(s, _)| s.ndiv == 65), "no clock is raised");
    }

    #[test]
    fn profiles_weigh_bandwidth_and_tensor() {
        let t = |bw: f64, tc: f64| Trial {
            setting: limits().stock(),
            verdict: Verdict::Pass,
            bandwidth_gbs: bw,
            tensor_tflops: tc,
            max_temp_c: 60,
            max_mem_temp_c: 0,
            settle_temp_c: 60,
            settle_mem_temp_c: 0,
            avg_power_w: 250.0,
            avg_core_mhz: 1230.0,
        };
        let base = t(800.0, 90.0);
        let mem = t(960.0, 88.0); // +20% bandwidth, -2% tensor
        let llm = score_for(&mem, &base, Profile::Llm);
        let bal = score_for(&mem, &base, Profile::Balanced);
        let train = score_for(&mem, &base, Profile::Training);
        assert!(llm > bal && bal > train);
        assert!((score_for(&base, &base, Profile::Llm) - 100.0).abs() < 1e-9);
        assert!((bal - 100.0 * (1.2f64 * (88.0 / 90.0)).sqrt()).abs() < 1e-9);
        assert_eq!(Profile::from_key(" LLM "), Some(Profile::Llm));
        assert_eq!(Profile::Efficient.next(), Profile::Llm);
    }

    fn trial(bw: f64, tc: f64, power: f64) -> Trial {
        Trial {
            setting: Setting { ndiv: 65, core_mhz: 1230, power_w: 250 },
            verdict: Verdict::Pass,
            bandwidth_gbs: bw,
            tensor_tflops: tc,
            max_temp_c: 60,
            max_mem_temp_c: 0,
            settle_temp_c: 60,
            settle_mem_temp_c: 0,
            avg_power_w: power,
            avg_core_mhz: 1230.0,
        }
    }

    #[test]
    fn efficiency_scores_work_per_watt() {
        let base = trial(800.0, 90.0, 150.0);
        let e = |t: &Trial| score_for(t, &base, Profile::Efficient);
        assert!((e(&base) - 100.0).abs() < 1e-9);
        // same speed for 20% less power: 25% more work per watt
        assert!((e(&trial(800.0, 90.0, 120.0)) - 125.0).abs() < 1e-9);
        // speed blend is the LLM one
        let mem = trial(960.0, 88.0, 150.0);
        assert!((e(&mem) - score_for(&mem, &base, Profile::Llm)).abs() < 1e-9);
        assert!((speed_for(&mem, &base, Profile::Efficient) - score_for(&mem, &base, Profile::Llm)).abs() < 1e-9);
        // under the speed floor the score is scaled down by the shortfall
        let slow = trial(640.0, 72.0, 75.0); // 80% speed, half the power
        assert!((e(&slow) - 100.0 * 1.6 * (0.8 / EFFICIENT_MIN_SPEED)).abs() < 1e-9);
        assert_eq!(e(&trial(800.0, 90.0, 0.0)), 0.0, "no power reading, no score");
        assert_eq!(Profile::from_key("Efficient"), Some(Profile::Efficient));
        assert_eq!(Profile::Training.next(), Profile::Efficient);
        assert_eq!(Profile::Efficient.next(), Profile::Llm);
        assert_eq!(Profile::Efficient.bandwidth_weight(), Profile::Llm.bandwidth_weight(), "LLM load mix");
    }

    #[test]
    fn efficiency_raises_memory_skips_core_and_lowers_power() {
        let mut rig = Fake::new();
        rig.draws = true;
        let lim = Limits { profile: Profile::Efficient, ..limits() };
        let out = optimize(&mut rig, &lim, &mut |_, _, _| {}).unwrap();
        let core: Vec<u32> = rig.log.iter().filter(|(_, p)| *p == Phase::Core).map(|(s, _)| s.core_mhz).collect();
        assert_eq!(core, vec![1290], "one core step costs more than it gives, so the walk stops");
        let power: Vec<u32> = rig.log.iter().filter(|(_, p)| *p == Phase::Power).map(|(s, _)| s.power_w).collect();
        assert_eq!(power.first(), Some(&150), "starts one step under the drawn 174.5 W, not under the 250 W limit");
        assert!(power.windows(2).all(|w| w[1] + POWER_STEP_W == w[0]), "walks down one step at a time");
        assert!(power.iter().all(|&p| p >= lim.power_min_w));
        assert_eq!(out.best.setting.ndiv, 82, "more bandwidth for a few watts pays");
        assert_eq!(out.best.setting.core_mhz, 1230);
        assert!(out.best.setting.power_w < 175);
        assert_eq!(out.best.verdict, Verdict::Pass);
        assert!(speed_for(&out.best, &out.baseline, Profile::Efficient) >= 100.0 * EFFICIENT_MIN_SPEED);
        assert!(score_for(&out.best, &out.baseline, Profile::Efficient) > 130.0);

        // the speed profiles never lower power on a card that is not hot
        let mut rig = Fake::new();
        rig.draws = true;
        let out = optimize(&mut rig, &Limits { profile: Profile::Llm, ..limits() }, &mut |_, _, _| {}).unwrap();
        assert_eq!(out.best.setting.power_w, 250);
    }

    /// Draws 150.2 W under any higher limit, so a 150 W limit barely binds;
    /// below that, speed falls with the square root of the power.
    struct Plateau(Vec<Setting>);

    impl Rig for Plateau {
        fn trial(&mut self, s: Setting, _: Phase) -> Trial {
            self.0.push(s);
            let w = (s.power_w as f64).min(150.2);
            Trial {
                setting: s,
                verdict: if s.ndiv > 65 { Verdict::Errors } else { Verdict::Pass },
                bandwidth_gbs: 800.0 * (w / 150.2).powf(0.3),
                tensor_tflops: 90.0 * (w / 150.2).sqrt(),
                max_temp_c: 60,
                max_mem_temp_c: 0,
                settle_temp_c: 60,
                settle_mem_temp_c: 0,
                avg_power_w: w,
                avg_core_mhz: 1230.0,
            }
        }
    }

    #[test]
    fn a_first_power_step_within_the_noise_does_not_end_the_efficiency_walk() {
        let mut rig = Plateau(Vec::new());
        let lim = Limits { profile: Profile::Efficient, cores: vec![1230], ..limits() };
        let out = optimize(&mut rig, &lim, &mut |_, _, _| {}).unwrap();
        let tried: Vec<u32> = rig.0.iter().map(|s| s.power_w).collect();
        assert!(tried.contains(&150) && tried.contains(&125), "kept going past 150 W: {tried:?}");
        assert!(out.best.setting.power_w < 150, "a real cut was kept: {:?}", out.best.setting);
    }

    #[test]
    fn depth_goes_from_fast_to_most_in_depth() {
        assert_eq!(Depth::of(0), Depth::of(1));
        assert_eq!(Depth::of(11), Depth::of(10));
        let all: Vec<Depth> = (1..=10).map(Depth::of).collect();
        for w in all.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(b.trial_s > a.trial_s && b.soak_s >= a.soak_s && b.warmup_s >= a.warmup_s);
            assert!(b.cores >= a.cores && b.confirm >= a.confirm && b.fine_step_w <= a.fine_step_w);
            assert!(b.minutes(6, true) > a.minutes(6, true));
        }
        // depth 3 is the old quick search
        let d = Depth::of(Depth::DEFAULT);
        assert_eq!((d.trial_s, d.soak_s, d.warmup_s, d.cores, d.fine_step_w, d.confirm), (25, 120, 300, 6, POWER_STEP_W, 0));
    }

    #[test]
    fn a_deeper_efficiency_search_refines_the_power_limit() {
        let lim = Limits { profile: Profile::Efficient, cores: vec![1230], ..limits() };
        let mut coarse = Plateau(Vec::new());
        let quick = optimize(&mut coarse, &lim, &mut |_, _, _| {}).unwrap();
        let mut fine = Plateau(Vec::new());
        let lim = Limits { fine_step_w: 5, ..lim };
        let deep = optimize(&mut fine, &lim, &mut |_, _, _| {}).unwrap();
        let tried: Vec<u32> = fine.0.iter().map(|s| s.power_w).collect();
        assert!(tried.iter().any(|p| p % POWER_STEP_W != 0), "finer limits were tried: {tried:?}");
        assert!(tried.iter().filter(|&&p| p != 250).all(|&p| p >= lim.power_min_w && p <= 175), "{tried:?}");
        let sc = |o: &Outcome| score_for(&o.best, &o.baseline, Profile::Efficient);
        assert!(sc(&deep) >= sc(&quick), "{} < {}", sc(&deep), sc(&quick));
        let mut seen = Vec::new();
        for s in fine.0.iter().filter(|s| s.ndiv == 65 && s.power_w != 250) {
            seen.push(*s);
        }
        let soak = seen.pop(); // the soak repeats the pick
        assert!(soak.is_some());
        for (i, a) in seen.iter().enumerate() {
            assert!(!seen[i + 1..].contains(a), "no power limit is measured twice: {seen:?}");
        }
    }

    #[test]
    fn confirm_reruns_the_top_settings_and_drops_one_that_fails() {
        let mut rig = Fake::new();
        rig.draws = true;
        let lim = Limits { profile: Profile::Efficient, confirm: 2, ..limits() };
        let first = optimize(&mut rig, &lim, &mut |_, _, _| {}).unwrap();
        let confirmed: Vec<Setting> = rig.log.iter().filter(|(_, p)| *p == Phase::Confirm).map(|(s, _)| *s).collect();
        assert!(confirmed.len() >= 2);
        assert_ne!(confirmed[0], confirmed[1]);
        assert!(confirmed.contains(&first.best.setting), "the winner was measured twice");
        let measured = rig.log.iter().filter(|(s, p)| *s == first.best.setting && *p != Phase::Soak).count();
        assert!(measured >= 2, "the pick was measured at least twice");

        // the same search where every top candidate fails its rerun
        let mut rig = Fake::new();
        rig.draws = true;
        rig.confirm_fails_ndiv = Some(first.best.setting.ndiv);
        let out = optimize(&mut rig, &lim, &mut |_, _, _| {}).unwrap();
        assert!(!rig.log.iter().any(|(s, p)| *p == Phase::Soak && s.ndiv == first.best.setting.ndiv && confirmed.contains(s)));
        assert_ne!(out.best.setting, first.best.setting);
    }

    #[test]
    fn the_pick_averages_a_setting_measured_twice() {
        let mk = |power_w: u32, bw: f64| Trial {
            setting: Setting { ndiv: 65, core_mhz: 1230, power_w },
            verdict: Verdict::Pass,
            bandwidth_gbs: bw,
            tensor_tflops: 90.0,
            max_temp_c: 60,
            max_mem_temp_c: 0,
            settle_temp_c: 60,
            settle_mem_temp_c: 0,
            avg_power_w: power_w as f64,
            avg_core_mhz: 1230.0,
        };
        let score = |t: &Trial| 100.0 * t.bandwidth_gbs / 800.0;
        let lucky = mk(200, 900.0); // 112.5, then 100 on its rerun
        let rerun = mk(200, 800.0);
        let steady = mk(225, 860.0); // 107.5
        assert_eq!(pick(&[lucky, steady], score).unwrap().setting, lucky.setting);
        assert_eq!(pick(&[lucky, steady, rerun], score).unwrap().setting, steady.setting);
        assert_eq!(pick(&[lucky, rerun], score).unwrap().bandwidth_gbs, 800.0, "the latest trial of a setting");
    }

    #[test]
    fn a_cooled_start_must_pass_a_soak_to_be_kept() {
        let mut rig = Fake::new();
        rig.max_temp = 58; // stock (60 °C) too hot; 225 W and under fit
        rig.errors_above_ndiv = 65;
        rig.errors_above_core = 1230;
        rig.soak_fails = 100;
        let out = optimize(&mut rig, &limits(), &mut |_, _, _| {});
        let err = out.expect_err("no soak passed, so nothing is kept");
        assert_eq!(err.verdict, Verdict::Errors, "the failed soak, with its own reason");
        assert!(err.setting.power_w < 250);
        let soaks: Vec<Setting> = rig.log.iter().filter(|(_, p)| *p == Phase::Soak).map(|(s, _)| *s).collect();
        assert!(!soaks.is_empty());

        // and with a soak that passes, the cooled start is kept after its soak
        let mut rig = Fake::new();
        rig.max_temp = 58;
        rig.errors_above_ndiv = 65;
        rig.errors_above_core = 1230;
        let out = optimize(&mut rig, &limits(), &mut |_, _, _| {}).unwrap();
        assert_eq!(out.best.verdict, Verdict::Pass);
        assert!(out.best.setting.power_w < 250);
        assert_eq!(rig.log.last().unwrap().1, Phase::Soak);
    }

    #[test]
    fn the_pick_prefers_less_power_at_the_same_speed() {
        let mk = |power_w: u32, ndiv: u8, bw: f64| Trial {
            setting: Setting { ndiv, core_mhz: 1230, power_w },
            verdict: Verdict::Pass,
            bandwidth_gbs: bw,
            tensor_tflops: 90.0,
            max_temp_c: 60,
            max_mem_temp_c: 0,
            settle_temp_c: 60,
            settle_mem_temp_c: 0,
            avg_power_w: power_w as f64,
            avg_core_mhz: 1230.0,
        };
        let a = mk(250, 78, 960.0);
        let b = mk(225, 78, 958.0); // within noise of a, 25 W less
        let c = mk(200, 72, 880.0); // clearly slower
        let score = |t: &Trial| 100.0 * t.bandwidth_gbs / 800.0;
        assert_eq!(pick(&[a, b, c], score).unwrap().setting, b.setting);
        assert_eq!(pick(&[a, c], score).unwrap().setting, a.setting);
    }

    #[test]
    fn settle_predicts_where_heating_ends() {
        // tau 60 s from 40 °C to 80 °C, sampled 4 times a second
        let heat = |secs: f64| -> Vec<(f64, f64)> {
            (0..(secs * 4.0) as usize).map(|i| {
                let t = i as f64 / 4.0;
                (t, (40.0 + 40.0 * (1.0 - (-t / 60.0f64).exp())).round())
            }).collect()
        };
        // 25 s of a 60 s time constant is still a straight line: no guess
        assert_eq!(settle(&heat(25.0)), None);
        let long = settle(&heat(120.0)).unwrap();
        assert!((long - 80.0).abs() < 3.0, "120 s run predicts {long}");
        assert!(heat(120.0).last().unwrap().1 < 76.0, "while the reading itself is still below");
        // a warm card (started at 70 of 80) settles from a short run
        let warm: Vec<(f64, f64)> = (0..100)
            .map(|i| {
                let t = i as f64 / 4.0;
                (t, (70.0 + 10.0 * (1.0 - (-t / 20.0f64).exp())).round())
            })
            .collect();
        let w = settle(&warm).unwrap();
        assert!((w - 80.0).abs() < 2.5, "warm 25 s run predicts {w}");
        // a flat card settles where it is
        let flat: Vec<(f64, f64)> = (0..100).map(|i| (i as f64 / 4.0, 61.0)).collect();
        assert_eq!(settle(&flat), Some(61.0));
        // too little data
        assert_eq!(settle(&heat(5.0)), None);
        // a straight climb is not extrapolated
        let line: Vec<(f64, f64)> = (0..100).map(|i| (i as f64 / 4.0, 40.0 + i as f64)).collect();
        assert_eq!(settle(&line), None);
    }

    #[test]
    fn core_ladder_spreads_from_default_to_max() {
        let supported: Vec<u32> = (0..=40).map(|i| 1380 - i * 7).collect();
        let ladder = core_ladder(&supported, 1230, 4);
        assert_eq!(ladder[0], 1230);
        assert_eq!(*ladder.last().unwrap(), 1380);
        assert_eq!(ladder.len(), 4);
        assert!(ladder.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(core_ladder(&[1230, 1100], 1230, 4), vec![1230]);
    }

    #[test]
    fn step_down_order() {
        let l = limits();
        let top = Setting { ndiv: 82, core_mhz: 1380, power_w: 225 };
        assert_eq!(step_down(top, &l).core_mhz, 1335);
        let low_core = Setting { ndiv: 82, core_mhz: 1230, power_w: 225 };
        assert_eq!(step_down(low_core, &l).ndiv, 80);
    }
}
