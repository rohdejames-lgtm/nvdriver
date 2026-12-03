//! The optimizer. It only talks to a `Rig`, so it runs the same against a
//! real card and against the simulated one in the tests.
//!
//! Order: baseline at stock -> power limit -> memory offset -> core offset ->
//! (efficiency only) clock-cap sweep -> soak -> back off until the soak is
//! clean. A step is accepted only when every memory word and tensor result
//! verified, the temperature stayed in bounds, and the score improved.
//! GDDR6/6X corrects its own errors, so a memory clock that is too high
//! shows up as *lower bandwidth*, not as wrong data: the score catches it.

use crate::model::{score, speed, Caps, Goal, Sample, Settings, Workload};

pub trait Rig {
    fn caps(&self) -> Caps;
    /// Sets power limit, offsets and clock cap together (zeros = stock).
    fn apply(&mut self, s: &Settings) -> Result<(), String>;
    /// Runs the load for `secs` and measures. Failures come back as `verified == false`.
    fn measure(&mut self, secs: f64, tensor_share: f64) -> Sample;
    fn say(&mut self, msg: &str);
    fn progress(&mut self, done_secs: f64, total_secs: f64);
    fn stopped(&self) -> bool;
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub goal: Goal,
    pub workload: Workload,
    /// 1 (quick) ..= 10 (most thorough).
    pub depth: u32,
    pub max_temp_c: f64,
    /// Voltage boost (the only way up) may be tried. Off unless the user switched it on.
    pub allow_overvolt: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub trial_secs: f64,
    pub coarse_steps: u32,
    pub refine_rounds: u32,
    pub soak_secs: f64,
    pub cap_points: u32,
    /// Which voltage controls depth unlocks: 0 none, 1 core voltage limits,
    /// 2 + XBAR offset, 3 + fabric voltage limits, 4 + voltage boost (overvoltage only).
    pub volt_level: u32,
}

pub fn plan(depth: u32) -> Plan {
    let d = depth.clamp(1, 10);
    Plan {
        trial_secs: [3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 12.0, 15.0, 18.0, 22.0][d as usize - 1],
        coarse_steps: 3 + d,
        refine_rounds: (d / 2 + 1).min(6),
        soak_secs: 15.0 + 30.0 * (d - 1) as f64,
        cap_points: 2 + d,
        volt_level: match d {
            1..=3 => 0,
            4..=5 => 1,
            6..=7 => 2,
            8..=9 => 3,
            _ => 4,
        },
    }
}

/// Rough wall-clock estimate for one card, seconds.
pub fn estimate_secs(cfg: &Config, caps: &Caps) -> f64 {
    let p = plan(cfg.depth);
    let mut trials = 2.0; // baseline + final check
    if caps.mem_range.is_some() {
        trials += (p.coarse_steps / 2 + p.refine_rounds + 2) as f64;
    }
    if caps.core_range.is_some() {
        trials += (p.coarse_steps / 2 + p.refine_rounds + 2) as f64;
    }
    if cfg.goal == Goal::Efficiency && caps.can_lock_clocks {
        trials += p.cap_points as f64;
    }
    if let Some(v) = caps.volt {
        let walk = (p.coarse_steps / 2 + p.refine_rounds + 2) as f64;
        trials += [
            (p.volt_level >= 1 && v.core_floor_mv > 0),
            (p.volt_level >= 2 && v.xbar_max_mhz > 0),
            (p.volt_level >= 3 && v.msvdd_floor_mv > 0),
            (p.volt_level >= 4 && v.boost_allowed && cfg.allow_overvolt),
        ]
        .iter()
        .filter(|&&on| on)
        .count() as f64
            * walk;
    }
    trials * (p.trial_secs + 2.0) + p.soak_secs
}

#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub baseline: Sample,
    pub last: Sample,
    pub settings: Settings,
    pub speed_gain: f64,
    pub efficiency_gain: f64,
    pub finished: bool,
    pub notes: Vec<String>,
}

const MEM_LIMIT: i32 = 2000;
const CORE_LIMIT: i32 = 300;
const BOOST_LIMIT: i32 = 100;

struct Ctx<'a, R: Rig> {
    rig: &'a mut R,
    cfg: Config,
    plan: Plan,
    base: Sample,
    done: f64,
    total: f64,
    trials: u32,
}

impl<R: Rig> Ctx<'_, R> {
    fn trial(&mut self, s: &Settings, secs: f64) -> Option<(Sample, f64)> {
        if self.rig.stopped() {
            return None;
        }
        if let Err(e) = self.rig.apply(s) {
            self.rig.say(&format!("  could not apply the settings: {e}"));
            return Some((Sample { problem: e, ..Sample::default() }, 0.0));
        }
        let m = self.rig.measure(secs, self.cfg.workload.tensor_share());
        self.done += secs + 2.0;
        self.trials += 1;
        self.rig.progress(self.done, self.total.max(self.done));
        let sc = if m.verified { score(self.cfg.goal, &self.base, &m, self.cfg.workload) } else { 0.0 };
        Some((m, sc))
    }

    fn ok(&self, m: &Sample) -> bool {
        m.verified && (m.temp_c <= 0.0 || m.temp_c <= self.cfg.max_temp_c)
    }
}

/// Which setting a walk moves. Every walk goes outward from stock: `with`/`get`
/// work in magnitudes, so a voltage that is lowered walks 0, 20, 40, ... mV.
#[derive(Clone, Copy, PartialEq)]
enum Axis {
    Mem,
    Core,
    CoreVolt,
    MsvddVolt,
    Xbar,
    Boost,
}

impl Axis {
    fn name(self) -> &'static str {
        match self {
            Axis::Mem => "memory",
            Axis::Core => "core",
            Axis::CoreVolt => "core voltage limit",
            Axis::MsvddVolt => "fabric voltage limit",
            Axis::Xbar => "XBAR",
            Axis::Boost => "voltage boost",
        }
    }
    fn unit(self) -> &'static str {
        match self {
            Axis::CoreVolt | Axis::MsvddVolt => " mV lower",
            Axis::Boost => " %",
            Axis::Xbar => " MHz",
            _ => "",
        }
    }
}

fn with(s: &Settings, axis: Axis, mag: i32) -> Settings {
    let mut o = *s;
    match axis {
        Axis::Mem => o.mem_offset = mag,
        Axis::Core => o.core_offset = mag,
        Axis::CoreVolt => o.volt.core_mv = -mag,
        Axis::MsvddVolt => o.volt.msvdd_mv = -mag,
        Axis::Xbar => o.volt.xbar_mhz = mag,
        Axis::Boost => o.volt.boost_pct = mag.max(0) as u32,
    }
    o
}

fn get(s: &Settings, axis: Axis) -> i32 {
    match axis {
        Axis::Mem => s.mem_offset,
        Axis::Core => s.core_offset,
        Axis::CoreVolt => -s.volt.core_mv,
        Axis::MsvddVolt => -s.volt.msvdd_mv,
        Axis::Xbar => s.volt.xbar_mhz,
        Axis::Boost => s.volt.boost_pct as i32,
    }
}

fn round_step(v: i32) -> i32 {
    let v = v.max(1);
    if v >= 20 {
        v / 5 * 5
    } else {
        v
    }
}

/// Moves one setting outward while it keeps paying off; returns the best magnitude and its score.
fn walk<R: Rig>(c: &mut Ctx<'_, R>, st: &Settings, axis: Axis, limit: i32, best_score: f64) -> (i32, f64) {
    let (name, unit) = (axis.name(), axis.unit());
    if limit <= 0 {
        return (get(st, axis), best_score);
    }
    let step = round_step(limit / c.plan.coarse_steps as i32);
    let efficiency_core = c.cfg.goal == Goal::Efficiency && axis == Axis::Core;
    let (mut good, mut best) = (get(st, axis), best_score);
    let mut bad: Option<i32> = None;
    let mut flat = 0;
    let mut at = good;
    c.rig.say(&format!("Tuning {name} (step {step}{unit}, up to {limit}{unit})"));
    while at + step <= limit {
        at += step;
        let Some((m, sc)) = c.trial(&with(st, axis, at), c.plan.trial_secs) else { return (good, best) };
        if !c.ok(&m) {
            let why = if m.verified { format!("{:.0} C is over the limit", m.temp_c) } else { m.problem.clone() };
            c.rig.say(&format!("  {name} {at}{unit}: stop ({why})"));
            bad = Some(at);
            break;
        }
        c.rig.say(&format!("  {name} {at}{unit}: score {sc:.3} ({:.0} GB/s, {:.1} TFLOPS, {:.0} MHz, {:.0} W)", m.bandwidth_gbs, m.tensor_tflops, m.clock_mhz, m.power_w));
        // Efficiency core walk only needs "still stable and not slower": the
        // clock-cap sweep afterwards turns that headroom into watts saved.
        let min_ok = if efficiency_core { best * 0.985 } else { best * 0.998 };
        if sc >= min_ok {
            if sc > best * 1.002 || efficiency_core {
                good = at;
                best = best.max(sc);
                flat = 0;
            } else {
                flat += 1;
            }
        } else {
            bad = Some(at);
            c.rig.say(&format!("  {name} {at}{unit}: slower than before, stopping"));
            break;
        }
        if flat >= 2 {
            c.rig.say(&format!("  {name}: no more gain"));
            break;
        }
    }
    if let Some(mut b) = bad {
        for _ in 0..c.plan.refine_rounds {
            if b - good <= 1 || c.rig.stopped() {
                break;
            }
            let mid = good + (b - good) / 2;
            let Some((m, sc)) = c.trial(&with(st, axis, mid), c.plan.trial_secs) else { break };
            if c.ok(&m) && sc >= best * 0.998 {
                good = mid;
                best = best.max(sc);
            } else {
                b = mid;
            }
        }
        // one notch of headroom under the edge
        let head = round_step(step / 4);
        good = (good - head).max(get(st, axis).min(0)).max(0);
        if good < get(st, axis) {
            good = get(st, axis);
        }
    }
    c.rig.say(&format!("  {name} chosen: {good}{unit}"));
    (good, best)
}

pub fn run<R: Rig>(rig: &mut R, cfg: &Config) -> Outcome {
    let caps = rig.caps();
    let plan = plan(cfg.depth);
    let total = estimate_secs(cfg, &caps);
    let mut out = Outcome::default();
    let mut c = Ctx { rig, cfg: *cfg, plan, base: Sample::default(), done: 0.0, total, trials: 0 };

    // ---- baseline
    c.rig.say("Baseline at stock settings");
    let stock = Settings::default();
    let Some((base, _)) = c.trial(&stock, plan.trial_secs + 2.0) else { return out };
    if !base.verified {
        c.rig.say(&format!("The card failed the stock baseline: {}", base.problem));
        out.notes.push(format!("Stock baseline failed: {}", base.problem));
        out.baseline = base;
        return out;
    }
    c.rig.say(&format!(
        "  baseline: {:.0} GB/s, {:.1} TFLOPS tensor, {:.0} MHz, {:.0} W, {:.0} C",
        base.bandwidth_gbs, base.tensor_tflops, base.clock_mhz, base.power_w, base.temp_c
    ));
    c.base = base.clone();
    out.baseline = base.clone();
    let mut best = score(cfg.goal, &base, &base, cfg.workload);
    let mut st = stock;

    // ---- power limit
    if cfg.goal == Goal::MaxSpeed {
        if caps.power_max_w > caps.power_default_w + 1.0 {
            st.power_w = caps.power_max_w;
            c.rig.say(&format!("Power limit raised to {:.0} W (stock {:.0} W, card maximum)", caps.power_max_w, caps.power_default_w));
        } else {
            c.rig.say("The power limit cannot go above stock on this card (the vBIOS maximum equals the default).");
            out.notes.push("Power limit is already at the vBIOS maximum.".into());
        }
        if let Some((m, sc)) = c.trial(&st, plan.trial_secs) {
            if c.ok(&m) {
                best = sc.max(best);
            }
        }
    }

    // ---- memory
    if let Some((_, max)) = caps.mem_range {
        let (v, sc) = walk(&mut c, &st, Axis::Mem, max.min(MEM_LIMIT), best);
        st.mem_offset = v;
        best = best.max(sc);
    } else {
        out.notes.push("This card/driver does not allow a memory offset.".into());
    }
    if c.rig.stopped() {
        return finish(c, out, st, false);
    }

    // ---- core
    if let Some((_, max)) = caps.core_range {
        let (v, sc) = walk(&mut c, &st, Axis::Core, max.min(CORE_LIMIT), best);
        st.core_offset = v;
        best = best.max(sc);
    } else {
        out.notes.push("This card/driver does not allow a core offset.".into());
    }
    if c.rig.stopped() {
        return finish(c, out, st, false);
    }

    // ---- voltage (through mVolt+), unlocked by depth
    if let Some(vc) = caps.volt {
        let steps: [(u32, Axis, i32); 4] = [
            (1, Axis::CoreVolt, vc.core_floor_mv),
            (2, Axis::Xbar, vc.xbar_max_mhz),
            (3, Axis::MsvddVolt, vc.msvdd_floor_mv),
            (4, Axis::Boost, if vc.boost_allowed && cfg.allow_overvolt { BOOST_LIMIT } else { 0 }),
        ];
        for (level, axis, limit) in steps {
            if plan.volt_level < level || limit <= 0 {
                continue;
            }
            if c.rig.stopped() {
                break;
            }
            let (v, sc) = walk(&mut c, &st, axis, limit, best);
            st = with(&st, axis, v);
            best = best.max(sc);
        }
        if plan.volt_level == 0 {
            out.notes.push("Voltage tuning starts at depth 4.".into());
        }
    }
    if c.rig.stopped() {
        return finish(c, out, st, false);
    }

    // ---- efficiency: clock-cap sweep
    if cfg.goal == Goal::Efficiency && caps.can_lock_clocks {
        let top = caps.max_clock_mhz.max(1) as f64;
        let n = plan.cap_points;
        c.rig.say("Sweeping the clock ceiling for the best speed per watt");
        let mut best_cap = (0u32, best);
        for i in 1..=n {
            let cap = (top * (1.0 - 0.45 * i as f64 / n as f64) / 15.0).round() as u32 * 15;
            let Some((m, sc)) = c.trial(&Settings { clock_cap_mhz: cap, ..st }, plan.trial_secs) else { break };
            c.rig.say(&format!("  cap {cap} MHz: score {sc:.3} ({:.0} W, {:.1} TFLOPS)", m.power_w, m.tensor_tflops));
            if c.ok(&m) && sc > best_cap.1 {
                best_cap = (cap, sc);
            }
        }
        st.clock_cap_mhz = best_cap.0;
    }
    finish(c, out, st, true)
}

/// Soak the result and back off until it is clean.
fn finish<R: Rig>(mut c: Ctx<'_, R>, mut out: Outcome, mut st: Settings, complete: bool) -> Outcome {
    if !complete {
        c.rig.say("Stopped by you: leaving the best settings found so far applied.");
    }
    let mut last = Sample::default();
    let mut clean = false;
    for attempt in 0..4 {
        c.rig.say(&format!("Soak test of the final settings ({:.0} s)", c.plan.soak_secs));
        let Some((m, _)) = c.trial(&st, c.plan.soak_secs) else { break };
        last = m.clone();
        if c.ok(&m) {
            clean = true;
            break;
        }
        c.rig.say(&format!("  soak failed ({}); backing off", if m.verified { "too hot".to_string() } else { m.problem }));
        if attempt == 3 {
            break;
        }
        st.mem_offset = (st.mem_offset * 3 / 4).max(0);
        st.core_offset = (st.core_offset * 3 / 4).max(0);
        st.volt.core_mv = st.volt.core_mv * 3 / 4;
        st.volt.msvdd_mv = st.volt.msvdd_mv * 3 / 4;
        st.volt.xbar_mhz = st.volt.xbar_mhz * 3 / 4;
        st.volt.boost_pct = st.volt.boost_pct * 3 / 4;
    }
    if !clean && !c.rig.stopped() {
        c.rig.say("Could not find a clean setting beyond stock: returning to stock.");
        out.notes.push("No overclock passed the soak test; stock settings kept.".into());
        st = Settings::default();
    }
    let _ = c.rig.apply(&st);
    out.settings = st;
    if clean {
        out.speed_gain = speed(&c.base, &last, c.cfg.workload);
        out.efficiency_gain = score(Goal::Efficiency, &c.base, &last, c.cfg.workload);
    } else {
        out.speed_gain = 1.0;
        out.efficiency_gain = 1.0;
    }
    out.last = last;
    out.finished = complete && clean;
    c.rig.progress(c.total, c.total);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Volt, VoltCaps};

    /// A fake card: memory is stable to `mem_fail`, bandwidth stops rising at
    /// `mem_knee` and falls after it (error correction); the core is stable to
    /// `core_fail`; power-limit bound above a clock.
    struct Sim {
        mem: i32,
        core: i32,
        cap: u32,
        power: f64,
        mem_knee: i32,
        mem_fail: i32,
        core_fail: i32,
        stop_after: Option<u32>,
        n: u32,
        log: Vec<String>,
        volt: Volt,
        volt_fail: i32,
        xbar_fail: i32,
        volt_caps: Option<VoltCaps>,
    }

    impl Sim {
        fn new() -> Sim {
            Sim { mem: 0, core: 0, cap: 0, power: 0.0, mem_knee: 900, mem_fail: 1400, core_fail: 150, stop_after: None, n: 0, log: vec![], volt: Volt::default(), volt_fail: 90, xbar_fail: 200, volt_caps: Some(VoltCaps { core_floor_mv: 150, msvdd_floor_mv: 100, xbar_max_mhz: 300, boost_allowed: true }) }
        }
    }

    impl Rig for Sim {
        fn caps(&self) -> Caps {
            Caps {
                power_min_w: 100.0,
                power_default_w: 320.0,
                power_max_w: 370.0,
                core_range: Some((-200, 250)),
                mem_range: Some((-500, 1500)),
                can_lock_clocks: true,
                max_clock_mhz: 2000,
                has_tensor: true,
                volt: self.volt_caps,
            }
        }
        fn apply(&mut self, s: &Settings) -> Result<(), String> {
            self.volt = s.volt;
            self.mem = s.mem_offset;
            self.core = s.core_offset;
            self.cap = s.clock_cap_mhz;
            self.power = s.power_w;
            Ok(())
        }
        fn measure(&mut self, _secs: f64, _share: f64) -> Sample {
            self.n += 1;
            let mut s = Sample { temp_c: 60.0, passes: 10, ..Sample::default() };
            if self.mem > self.mem_fail {
                s.problem = "memory words read back wrong".into();
                return s;
            }
            if self.core > self.core_fail {
                s.problem = "tensor results wrong".into();
                return s;
            }
            if -self.volt.core_mv > self.volt_fail || self.volt.xbar_mhz > self.xbar_fail || self.volt.msvdd_mv < -60 {
                s.problem = "tensor results wrong".into();
                return s;
            }
            let eff_mem = if self.mem <= self.mem_knee { self.mem } else { self.mem_knee - (self.mem - self.mem_knee) / 2 };
            s.bandwidth_gbs = 700.0 * (1.0 + 0.0002 * eff_mem as f64);
            let limit = if self.power > 0.0 { self.power } else { 320.0 };
            let natural = 1800.0 + self.core as f64;
            let mut clock = natural.min(1800.0 + (limit - 320.0) * 3.0 + 20.0 * (self.core.max(0) as f64).min(60.0) / 60.0 * 0.0);
            clock = clock.max(1500.0);
            if self.cap > 0 {
                clock = clock.min(self.cap as f64);
            }
            s.clock_mhz = clock;
            s.tensor_tflops = 60.0 * clock / 1800.0;
            s.power_w = (80.0 + 240.0 * (clock / 1800.0).powi(3).min(1.6)) * (1.0 + (self.volt.core_mv + self.volt.msvdd_mv / 2) as f64 / 800.0);
            s.bandwidth_gbs *= 1.0 + 0.0001 * self.volt.xbar_mhz as f64;
            s.verified = true;
            s
        }
        fn say(&mut self, m: &str) {
            self.log.push(m.to_string());
        }
        fn progress(&mut self, _d: f64, _t: f64) {}
        fn stopped(&self) -> bool {
            self.stop_after.is_some_and(|k| self.n >= k)
        }
    }

    fn cfg(goal: Goal, depth: u32) -> Config {
        Config { goal, workload: Workload::Llm, depth, max_temp_c: 85.0, allow_overvolt: false }
    }

    #[test]
    fn max_speed_finds_the_memory_knee_and_stays_stable() {
        let mut sim = Sim::new();
        let out = run(&mut sim, &cfg(Goal::MaxSpeed, 7));
        assert!(out.finished, "{:?}", sim.log);
        assert_eq!(out.settings.power_w, 370.0);
        assert!(out.settings.mem_offset >= 600 && out.settings.mem_offset <= 950, "mem {}", out.settings.mem_offset);
        assert!(out.settings.core_offset <= 150, "core {}", out.settings.core_offset);
        assert!(out.speed_gain > 1.1, "gain {}", out.speed_gain);
    }

    #[test]
    fn quick_run_is_safe_and_cheaper_than_deep_run() {
        let mut a = Sim::new();
        let mut b = Sim::new();
        let qa = run(&mut a, &cfg(Goal::MaxSpeed, 1));
        let qb = run(&mut b, &cfg(Goal::MaxSpeed, 10));
        assert!(qa.settings.mem_offset <= 1400 && qa.settings.core_offset <= 150);
        assert!(a.n < b.n);
        assert!(qb.speed_gain >= qa.speed_gain - 0.02);
    }

    #[test]
    fn efficiency_uses_a_clock_cap_and_beats_stock_per_watt() {
        let mut sim = Sim::new();
        let out = run(&mut sim, &cfg(Goal::Efficiency, 5));
        assert!(out.finished);
        assert_eq!(out.settings.power_w, 0.0);
        assert!(out.settings.clock_cap_mhz > 0, "{:?}", sim.log);
        assert!(out.efficiency_gain > 1.1, "eff {}", out.efficiency_gain);
    }

    #[test]
    fn a_failing_baseline_changes_nothing() {
        let mut sim = Sim::new();
        sim.mem_fail = -1000;
        let out = run(&mut sim, &cfg(Goal::MaxSpeed, 3));
        assert!(!out.finished);
        assert_eq!(out.settings, Settings::default());
    }

    #[test]
    fn stopping_midway_keeps_a_verified_setting() {
        let mut sim = Sim::new();
        sim.stop_after = Some(6);
        let out = run(&mut sim, &cfg(Goal::MaxSpeed, 5));
        assert!(!out.finished);
        assert!(out.settings.mem_offset <= 1400);
    }

    #[test]
    fn estimate_grows_with_depth() {
        let caps = Sim::new().caps();
        let t: Vec<f64> = (1..=10).map(|d| estimate_secs(&cfg(Goal::MaxSpeed, d), &caps)).collect();
        assert!(t.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn undervolting_saves_power_and_stops_before_the_failure_edge() {
        let mut sim = Sim::new();
        let out = run(&mut sim, &cfg(Goal::Efficiency, 5));
        assert!(out.finished, "{:?}", sim.log);
        let v = out.settings.volt.core_mv;
        assert!(v < 0 && v >= -90, "core voltage {v}: {:?}", sim.log);
        assert_eq!(out.settings.volt.boost_pct, 0);
        assert!(out.efficiency_gain > 1.1);
    }

    #[test]
    fn voltage_starts_at_depth_four() {
        let mut sim = Sim::new();
        let out = run(&mut sim, &cfg(Goal::Efficiency, 3));
        assert_eq!(out.settings.volt, Volt::default());
        assert!(out.notes.iter().any(|n| n.contains("depth 4")));
    }

    #[test]
    fn deeper_runs_also_tune_xbar_and_fabric_voltage() {
        let mut sim = Sim::new();
        let out = run(&mut sim, &cfg(Goal::MaxSpeed, 9));
        assert!(out.finished, "{:?}", sim.log);
        assert!(out.settings.volt.xbar_mhz > 0 && out.settings.volt.xbar_mhz <= 200, "{:?}", out.settings.volt);
        assert!(out.settings.volt.msvdd_mv <= 0 && out.settings.volt.msvdd_mv >= -60);
    }

    #[test]
    fn boost_is_only_tried_with_overvolt_on() {
        let mut off = Sim::new();
        let a = run(&mut off, &cfg(Goal::MaxSpeed, 10));
        assert_eq!(a.settings.volt.boost_pct, 0);
        assert!(!off.log.iter().any(|l| l.contains("voltage boost")));
        let mut on = Sim::new();
        let c = Config { allow_overvolt: true, ..cfg(Goal::MaxSpeed, 10) };
        run(&mut on, &c);
        assert!(on.log.iter().any(|l| l.contains("voltage boost")));
    }

    #[test]
    fn without_mvolt_nothing_voltage_related_happens() {
        let mut sim = Sim::new();
        sim.volt_caps = None;
        let out = run(&mut sim, &cfg(Goal::Efficiency, 10));
        assert_eq!(out.settings.volt, Volt::default());
    }
}
