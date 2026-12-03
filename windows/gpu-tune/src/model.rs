//! Types shared by the optimizer, the hardware layer, the store and the GUI.
//! Nothing here touches the machine.

/// One measurement of a card under the tuning load.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sample {
    /// Memory read bandwidth, GB/s (median over the passes).
    pub bandwidth_gbs: f64,
    /// FP16 tensor-core throughput, TFLOPS (0 when the card has none).
    pub tensor_tflops: f64,
    /// Mean board power, W (0 when unknown).
    pub power_w: f64,
    /// Highest GPU temperature seen, degrees C.
    pub temp_c: f64,
    /// Median graphics clock, MHz.
    pub clock_mhz: f64,
    /// Every memory word and tensor result checked out and no CUDA error.
    pub verified: bool,
    pub problem: String,
    pub passes: u32,
}

/// What a card lets us change. `None` means NVML refuses that control on this card/driver.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Caps {
    pub power_min_w: f64,
    pub power_default_w: f64,
    pub power_max_w: f64,
    pub core_range: Option<(i32, i32)>,
    pub mem_range: Option<(i32, i32)>,
    pub can_lock_clocks: bool,
    pub max_clock_mhz: u32,
    pub has_tensor: bool,
    /// Voltage controls reachable through mVolt+ (None = not used or not available).
    pub volt: Option<VoltCaps>,
}

/// What the voltage side may change on one card (from mVolt+ `--status`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VoltCaps {
    /// Most the core voltage limits may be lowered, mV (0 = no room).
    pub core_floor_mv: i32,
    /// Same for the fabric rail (0 = the card has no fabric limits).
    pub msvdd_floor_mv: i32,
    /// Largest XBAR clock offset to try, MHz (0 = not available).
    pub xbar_max_mhz: i32,
    /// Voltage boost may be raised (only with overvoltage switched on).
    pub boost_allowed: bool,
}

/// Voltage changes, as deltas from what mVolt+ reported before the first change.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Volt {
    /// Core voltage limits (REL and ALT together), mV, zero or negative.
    pub core_mv: i32,
    /// Fabric voltage limits, mV, zero or negative.
    pub msvdd_mv: i32,
    /// XBAR clock offset, MHz, zero or positive.
    pub xbar_mhz: i32,
    /// Voltage boost, percent (overvoltage; needs the switch).
    pub boost_pct: u32,
}

impl Volt {
    /// The same request forced into what `caps` allows.
    pub fn clamped(&self, c: &VoltCaps) -> Volt {
        Volt {
            core_mv: self.core_mv.clamp(-c.core_floor_mv, 0),
            msvdd_mv: self.msvdd_mv.clamp(-c.msvdd_floor_mv, 0),
            xbar_mhz: self.xbar_mhz.clamp(0, c.xbar_max_mhz),
            boost_pct: if c.boost_allowed { self.boost_pct.min(100) } else { 0 },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Goal {
    /// Highest tokens per second: power limit to the maximum, push the clocks.
    MaxSpeed,
    /// Most work per watt.
    Efficiency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Workload {
    /// LLM token generation: reads the weights, so memory bandwidth dominates.
    Llm,
    Balanced,
    /// Training / prompt processing: tensor math dominates.
    Training,
}

impl Goal {
    pub fn name(self) -> &'static str {
        match self {
            Goal::MaxSpeed => "max",
            Goal::Efficiency => "efficiency",
        }
    }
    pub fn parse(s: &str) -> Option<Goal> {
        match s {
            "max" => Some(Goal::MaxSpeed),
            "efficiency" => Some(Goal::Efficiency),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Goal::MaxSpeed => "Max tokens/sec",
            Goal::Efficiency => "Efficiency (tokens/watt)",
        }
    }
}

impl Workload {
    pub fn name(self) -> &'static str {
        match self {
            Workload::Llm => "llm",
            Workload::Balanced => "balanced",
            Workload::Training => "training",
        }
    }
    pub fn parse(s: &str) -> Option<Workload> {
        match s {
            "llm" => Some(Workload::Llm),
            "balanced" => Some(Workload::Balanced),
            "training" => Some(Workload::Training),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Workload::Llm => "LLM inference (memory-bound)",
            Workload::Balanced => "Balanced",
            Workload::Training => "Training / prompt processing (compute-bound)",
        }
    }
    /// Weights of (bandwidth, tensor) in the speed score.
    pub fn weights(self) -> (f64, f64) {
        match self {
            Workload::Llm => (0.75, 0.25),
            Workload::Balanced => (0.5, 0.5),
            Workload::Training => (0.25, 0.75),
        }
    }
    /// Share of each load round spent on tensor math.
    pub fn tensor_share(self) -> f64 {
        match self {
            Workload::Llm => 0.25,
            Workload::Balanced => 0.5,
            Workload::Training => 0.75,
        }
    }
}

/// Everything the tuner changes. Zero means "leave at stock".
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Settings {
    /// Board power limit, W. 0 = the card's default limit.
    pub power_w: f64,
    pub core_offset: i32,
    pub mem_offset: i32,
    /// Graphics clock ceiling, MHz. 0 = none.
    pub clock_cap_mhz: u32,
    pub volt: Volt,
}

/// Speed relative to the baseline (1.0 = stock): weighted geometric mean of
/// the bandwidth and tensor ratios (bandwidth only on a card without tensor cores).
pub fn speed(base: &Sample, s: &Sample, w: Workload) -> f64 {
    let ratio = |a: f64, b: f64| if b > 0.0 { (a / b).max(1e-6) } else { 1.0 };
    let bw = ratio(s.bandwidth_gbs, base.bandwidth_gbs);
    if base.tensor_tflops <= 0.0 {
        return bw;
    }
    let (wb, wt) = w.weights();
    bw.powf(wb) * ratio(s.tensor_tflops, base.tensor_tflops).powf(wt)
}

/// What the optimizer maximizes: speed, or speed per watt relative to the baseline.
pub fn score(goal: Goal, base: &Sample, s: &Sample, w: Workload) -> f64 {
    let sp = speed(base, s, w);
    match goal {
        Goal::MaxSpeed => sp,
        Goal::Efficiency if s.power_w > 0.0 && base.power_w > 0.0 => sp / (s.power_w / base.power_w),
        Goal::Efficiency => sp,
    }
}
