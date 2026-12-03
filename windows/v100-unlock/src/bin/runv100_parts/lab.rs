// The performance lab: the optional before/after benchmark, the optimizer
// and the animated "tubes" on the right of the window.
//
// Included into `mod win` of runv100.rs, so it shares its helpers (say, dbg,
// update, run_cli, the drawing functions and the palette).

// ==========================================================================
// State shown on the right panel
// ==========================================================================

#[derive(Clone, Copy, PartialEq, Debug)]
enum LabMode {
    /// The start options are on screen.
    Options,
    /// Nothing running; `lab.note` explains.
    Off,
    Bench,
    Optimize,
    Done,
}

/// Tubes: memory GB/s, tensor TFLOPS, FP32 TFLOPS, core MHz, temp °C, power W.
const T_MEM: usize = 0;
const T_TENSOR: usize = 1;
const T_FP32: usize = 2;
const T_CORE: usize = 3;
const T_TEMP: usize = 4;
const T_HBM: usize = 5;
const T_POWER: usize = 6;
const TUBE_COUNT: usize = 7;
const TUBES: [(&str, &str); TUBE_COUNT] =
    [("Memory", "GB/s"), ("Tensor", "TFLOPS"), ("FP32", "TFLOPS"), ("Core", "MHz"), ("GPU", "°C"), ("HBM", "°C"), ("Power", "W")];
const TUBE_FULL: [f64; TUBE_COUNT] = [1200.0, 130.0, 18.0, 1500.0, 100.0, 100.0, 300.0];
const TEAL: (u8, u8, u8) = (64, 208, 176);
const VIOLET: (u8, u8, u8) = (167, 128, 255);
const PANEL: (u8, u8, u8) = (24, 27, 33);

const COUNTDOWN_S: i32 = 10;
/// The core clocks a saved setting may use: a V100 lists 135 MHz up to
/// about 1530 MHz (the optimizer climbs from the lowest when stock runs hot).
const CORE_MIN_MHZ: u32 = 100;
const CORE_MAX_MHZ: u32 = 1600;
const MIN_TEMP: u32 = 60;
const MAX_TEMP: u32 = 87;
const DEFAULT_MAX_TEMP: u32 = 83;
const DEFAULT_MAX_MEM_TEMP: u32 = 85;
const MAX_MEM_TEMP: u32 = 95;

struct Lab {
    mode: LabMode,
    bench: bool,
    optimize: bool,
    /// Search depth, 1 (fast) to 10 (slow, most in depth): see tune::Depth.
    depth: u8,
    /// What the optimizer tunes for.
    profile: tune::Profile,
    max_temp: u32,
    max_mem_temp: u32,
    /// Seconds left before Start presses itself; -1 once the user touched
    /// an option (then only Start starts).
    countdown: i32,
    started: bool,
    /// The edit box should be refilled from `max_temp`.
    sync_temp: bool,
    title: String,
    lines: Vec<String>,
    note: String,
    phase: Option<tune::Phase>,
    /// Time bar for the running trial: (started, length).
    clock: Option<(Instant, Duration)>,
    values: [f64; TUBE_COUNT],
    measured: [bool; TUBE_COUNT],
    before: [Option<f64>; TUBE_COUNT],
    limit: [Option<f64>; TUBE_COUNT],
    full: [f64; TUBE_COUNT],
    score: Option<f64>,
    score_label: String,
    /// (score, verdict, best so far) per optimizer trial.
    history: Vec<(f64, tune::Verdict, bool)>,
    /// Every temperature sensor the driver reports, for the chip picture.
    chip: Chip,
    /// The card in the chip picture, "31:00.0".
    chip_card: String,
    /// The memory banks of that card, last read.
    banks: Option<Banks>,
    /// A second edit box should be refilled from `max_mem_temp`.
    sync_mem: bool,
}

const fn new_lab() -> Lab {
    Lab {
        mode: LabMode::Options,
        bench: false,
        optimize: false,
        depth: tune::Depth::DEFAULT,
        profile: tune::Profile::Balanced,
        max_temp: DEFAULT_MAX_TEMP,
        max_mem_temp: DEFAULT_MAX_MEM_TEMP,
        countdown: COUNTDOWN_S,
        started: false,
        sync_temp: true,
        title: String::new(),
        lines: Vec::new(),
        note: String::new(),
        phase: None,
        clock: None,
        values: [0.0; TUBE_COUNT],
        measured: [false; TUBE_COUNT],
        before: [None; TUBE_COUNT],
        limit: [None; TUBE_COUNT],
        full: TUBE_FULL,
        score: None,
        score_label: String::new(),
        history: Vec::new(),
        chip: NO_CHIP,
        chip_card: String::new(),
        banks: None,
        sync_mem: true,
    }
}

/// Eased tube levels and the wave phase; window thread only.
struct Anim {
    shown: [f64; TUBE_COUNT],
    t: f64,
}
static ANIM: Mutex<Anim> = Mutex::new(Anim { shown: [0.0; TUBE_COUNT], t: 0.0 });
static STOP: AtomicBool = AtomicBool::new(false);

fn anim() -> std::sync::MutexGuard<'static, Anim> {
    ANIM.lock().unwrap_or_else(|e| e.into_inner())
}

fn lab(f: impl FnOnce(&mut Lab)) {
    update(|u| f(&mut u.lab));
}

fn stop_requested() -> bool {
    STOP.load(Ordering::Relaxed)
}

/// The options the user started with.
#[derive(Clone, Copy, Debug)]
struct Options {
    bench: bool,
    optimize: bool,
    depth: u8,
    profile: tune::Profile,
    max_temp: u32,
    max_mem_temp: u32,
}

/// Temperature limits: GPU core and HBM2, °C.
#[derive(Clone, Copy, Debug)]
struct Temps {
    core: u32,
    hbm: u32,
}

impl Options {
    fn temps(&self) -> Temps {
        Temps { core: self.max_temp, hbm: self.max_mem_temp }
    }
}

/// Waits for Start (pressed, or the countdown ran out).
fn wait_for_start() -> Options {
    loop {
        {
            let u = ui();
            if u.lab.started {
                return Options {
                    bench: u.lab.bench,
                    optimize: u.lab.optimize,
                    depth: u.lab.depth,
                    profile: u.lab.profile,
                    max_temp: u.lab.max_temp,
                    max_mem_temp: u.lab.max_mem_temp,
                };
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The options are no longer offered (an early stop, or the active menu).
fn lab_off(note: &str) {
    lab(|l| {
        l.mode = LabMode::Off;
        l.note = note.to_string();
        l.started = true;
    });
}

// ==========================================================================
// GPUs: CUDA for the work, NVML for temperature, power and clocks
// ==========================================================================

struct Card {
    dev: crate::gpu::Device,
    nvml: crate::gpu::Handle,
}

struct Gpus {
    cuda: crate::gpu::Cuda,
    nvml: crate::gpu::Nvml,
    cards: Vec<Card>,
    /// The card's own HBM maximum, °C, when NVML reports it.
    mem_max: Option<u32>,
}

impl Gpus {
    /// The user's limits, with HBM kept 1 °C under the card's own maximum
    /// (a reading may touch the maximum for a few seconds, see `monitored`,
    /// but never go over it).
    fn limits(&self, temps: Temps) -> Temps {
        let hbm = match self.mem_max {
            Some(max) if max > 10 => temps.hbm.min(max - 1),
            _ => temps.hbm,
        };
        Temps { hbm, ..temps }
    }
}

fn open_gpus() -> Result<Gpus, String> {
    let cuda = crate::gpu::Cuda::load()?;
    let nvml = crate::gpu::Nvml::load()?;
    let devs = cuda.v100s()?;
    if devs.is_empty() {
        return Err("CUDA sees no Tesla V100".into());
    }
    let mut cards = Vec::new();
    for dev in devs {
        let h = nvml.handle(&dev.bus_id)?;
        dbg(&format!("cuda {}: {} at {}, {} SMs", dev.ordinal, dev.name, dev.bus_id, dev.sms));
        cards.push(Card { dev, nvml: h });
    }
    let first = cards[0].nvml;
    if let Some((lo, hi, def, cur)) = nvml.power_limits(first) {
        dbg(&format!("power limits: min {lo} W, max {hi} W, default {def} W, now {cur} W"));
        lab(|l| {
            l.limit[T_POWER] = Some(cur as f64);
            l.full[T_POWER] = (hi as f64).max(TUBE_FULL[T_POWER]);
        });
    }
    let limits = nvml.temp_limits(first);
    let hbm_now = nvml.mem_temp(first);
    dbg(&format!(
        "temperatures: HBM now {}, HBM max {}, GPU slowdown {}, GPU shutdown {}",
        hbm_text(hbm_now),
        hbm_text(limits.mem_max),
        hbm_text(limits.slowdown),
        hbm_text(limits.shutdown),
    ));
    if hbm_now.is_none() {
        say("Note: this driver does not report the HBM temperature; only the GPU temperature is watched.");
    }
    let mem_max = limits.mem_max;
    Ok(Gpus { cuda, nvml, cards, mem_max })
}

/// What NVML saw while work ran.
#[derive(Default)]
struct Watch {
    max_temp_c: u32,
    max_mem_temp_c: Option<u32>,
    power_sum: f64,
    core_sum: f64,
    samples: u32,
    too_hot: bool,
    /// (seconds, hottest GPU °C, hottest HBM °C) every sample, for [`tune::settle`].
    trace: Vec<(f64, f64, Option<f64>)>,
    /// Protective throttle reasons seen (see gpu::THROTTLE_PROTECT).
    protect: u64,
    /// Samples held at the power limit.
    power_capped: u32,
    /// (seconds, board power W) every sample, for [`Watch::late_power`].
    power_trace: Vec<(f64, f64)>,
}

/// The temperatures have levelled off: over the last 30 s (after at
/// least 60 s) the GPU rose under 1 °C and the HBM under 1.5 °C, comparing
/// the mean of the last 10 s with the mean of the 10 s from 30 s ago.
/// (seconds, GPU °C, HBM °C) and a reading picked from it.
type TraceSample = (f64, f64, Option<f64>);
type Pick<'a> = &'a dyn Fn(&TraceSample) -> Option<f64>;

fn settled(trace: &[TraceSample]) -> bool {
    let Some(&(now, _, _)) = trace.last() else { return false };
    if now < 60.0 {
        return false;
    }
    let mean = |from: f64, to: f64, f: Pick| {
        let v: Vec<f64> = trace.iter().filter(|s| s.0 >= from && s.0 < to).filter_map(f).collect();
        (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
    };
    let rise = |f: Pick| {
        Some(mean(now - 10.0, now + 1.0, f)? - mean(now - 30.0, now - 20.0, f)?)
    };
    let gpu_ok = rise(&|s| Some(s.1)).is_some_and(|r| r < 1.0);
    let hbm_ok = match rise(&|s| s.2) {
        Some(r) => r < 1.5,
        None => trace.iter().all(|s| s.2.is_none()),
    };
    gpu_ok && hbm_ok
}

impl Watch {
    /// Average board power over the last 30 s of the run (all of it if
    /// shorter): a heat soak starts cold, and a cold card draws less, so the
    /// whole-run average would understate stock's watts.
    fn late_power(&self) -> f64 {
        let Some(&(end, _)) = self.power_trace.last() else { return 0.0 };
        let late: Vec<f64> = self.power_trace.iter().filter(|(t, _)| *t >= end - 30.0).map(|(_, p)| *p).collect();
        late.iter().sum::<f64>() / late.len().max(1) as f64
    }

    /// Where the GPU and HBM temperatures were heading, °C.
    fn settle(&self) -> (Option<f64>, Option<f64>) {
        let gpu: Vec<(f64, f64)> = self.trace.iter().map(|(t, g, _)| (*t, *g)).collect();
        let hbm: Vec<(f64, f64)> = self.trace.iter().filter_map(|(t, _, h)| h.map(|h| (*t, h))).collect();
        (tune::settle(&gpu), tune::settle(&hbm))
    }
}

/// How long a temperature may stay just over its limit before a run stops.
const OVER_HOLD: Duration = Duration::from_secs(5);

/// Runs `work` on every card at once. Meanwhile samples NVML every 250 ms
/// into the tubes and the chip picture, and halts the work on Stop, over a
/// temperature limit or after `limit`.
fn monitored<T: Send>(
    g: &Gpus,
    limit: Option<Duration>,
    until_settled: bool,
    temps: Temps,
    work: impl Fn(&crate::gpu::Cuda, &crate::gpu::Device, &crate::gpu::Live, &AtomicBool) -> Result<T, String> + Sync,
) -> (Vec<Result<T, String>>, Watch) {
    use crate::gpu::Live;
    let lives: Vec<Live> = g.cards.iter().map(|_| Live::default()).collect();
    let halt = AtomicBool::new(false);
    let mut watch = Watch::default();
    let start = Instant::now();
    let mut over_since: Option<Instant> = None;
    let results = std::thread::scope(|scope| {
        let (work, halt_ref) = (&work, &halt);
        let handles: Vec<_> = g
            .cards
            .iter()
            .zip(&lives)
            .map(|(card, live)| scope.spawn(move || work(&g.cuda, &card.dev, live, halt_ref)))
            .collect();
        while !handles.iter().all(|h| h.is_finished()) {
            std::thread::sleep(Duration::from_millis(250));
            let samples: Vec<_> = g.cards.iter().filter_map(|c| g.nvml.sample(c.nvml)).collect();
            let n = lives.len().max(1) as f64;
            let avg = |f: fn(&Live) -> f64| lives.iter().map(f).sum::<f64>() / n;
            let bw = avg(|l| Live::get(&l.bandwidth));
            let tc = avg(|l| Live::get(&l.tensor));
            let fp = avg(|l| Live::get(&l.fp32));
            let temp = samples.iter().map(|s| s.temp_c).max().unwrap_or(0);
            let hbm = samples.iter().filter_map(|s| s.mem_temp_c).max();
            let power = samples.iter().map(|s| s.power_w).fold(0.0, f64::max);
            let core = samples.iter().map(|s| s.core_mhz as f64).sum::<f64>() / samples.len().max(1) as f64;
            if !samples.is_empty() && !halt.load(Ordering::Relaxed) {
                watch.trace.push((start.elapsed().as_secs_f64(), temp as f64, hbm.map(|h| h as f64)));
                for s in &samples {
                    watch.protect |= s.throttle & crate::gpu::THROTTLE_PROTECT;
                }
                if samples.iter().any(|s| s.throttle & crate::gpu::THROTTLE_POWER_CAP != 0) {
                    watch.power_capped += 1;
                }
                watch.max_temp_c = watch.max_temp_c.max(temp);
                watch.max_mem_temp_c = watch.max_mem_temp_c.max(hbm);
                watch.power_sum += power;
                watch.power_trace.push((start.elapsed().as_secs_f64(), power));
                watch.core_sum += core;
                watch.samples += 1;
            }
            lab(|l| {
                for (i, v) in [(T_MEM, bw), (T_TENSOR, tc), (T_FP32, fp)] {
                    if v > 0.0 {
                        l.values[i] = v;
                        l.measured[i] = true;
                    }
                }
                if !samples.is_empty() {
                    for (i, v) in [(T_CORE, core), (T_TEMP, temp as f64), (T_POWER, power)] {
                        l.values[i] = v;
                        l.measured[i] = true;
                    }
                }
                if let Some(h) = hbm {
                    l.values[T_HBM] = h as f64;
                    l.measured[T_HBM] = true;
                }
            });
            // a single reading 1 °C over a limit is noise on these sensors:
            // a run stops when a reading stays over its limit for
            // OVER_HOLD, or at once when it goes more than 1 °C over
            let over_now = temp > temps.core || hbm.is_some_and(|h| h > temps.hbm);
            let far_over = temp > temps.core + 1 || hbm.is_some_and(|h| h > temps.hbm + 1);
            over_since = if over_now { over_since.or(Some(Instant::now())) } else { None };
            let held = over_since.is_some_and(|t| t.elapsed() >= OVER_HOLD);
            let over = if !(far_over || held) {
                None
            } else if temp > temps.core {
                Some(format!("GPU {temp} °C is over the {} °C limit", temps.core))
            } else {
                hbm.map(|h| format!("HBM {h} °C is over the {} °C limit", temps.hbm))
            };
            if let Some(why) = over {
                if !watch.too_hot {
                    say(&format!("  {why}: stopping this run"));
                }
                watch.too_hot = true;
                halt.store(true, Ordering::Relaxed);
            }
            if stop_requested() || limit.is_some_and(|l| start.elapsed() > l) || (until_settled && settled(&watch.trace)) {
                halt.store(true, Ordering::Relaxed);
            }
        }
        handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("the GPU thread crashed".into()))).collect()
    });
    (results, watch)
}

// ==========================================================================
// Temperature sensors for the chip picture
// ==========================================================================

/// What the picture shows: every temperature the driver reports for the
/// first V100, NVIDIA's limits, and the hottest values seen this run.
#[derive(Clone, Copy, Debug)]
struct Chip {
    /// The card in the picture has answered NVML at least once.
    live: bool,
    gpu: Option<u32>,
    hbm: Option<u32>,
    gpu_peak: Option<u32>,
    hbm_peak: Option<u32>,
    limits: crate::gpu::TempLimits,
}

const NO_CHIP: Chip = Chip {
    live: false,
    gpu: None,
    hbm: None,
    gpu_peak: None,
    hbm_peak: None,
    limits: crate::gpu::TempLimits { shutdown: None, slowdown: None, mem_max: None, gpu_max: None },
};

/// Reads the first V100's sensors once a second for as long as the window
/// is open. Only reads; never changes a setting.
fn start_sensor_watch() {
    std::thread::spawn(|| {
        let nvml = match crate::gpu::Nvml::load() {
            Ok(n) => n,
            Err(e) => {
                dbg(&format!("sensors: {e}"));
                return;
            }
        };
        let Some(id) = find_v100s().into_iter().next() else {
            dbg("sensors: no Tesla V100 found");
            return;
        };
        let h = match nvml.handle(&id) {
            Ok(h) => h,
            Err(e) => {
                dbg(&format!("sensors: {id}: {e}"));
                return;
            }
        };
        let limits = nvml.temp_limits(h);
        let card = id.trim_start_matches("00000000:").trim_start_matches("0000:").to_string();
        lab(|l| {
            l.chip.limits = limits;
            l.chip_card = card;
        });
        loop {
            let s = nvml.sample(h);
            lab(|l| {
                let c = &mut l.chip;
                c.live = s.is_some();
                c.gpu = s.as_ref().map(|s| s.temp_c);
                c.hbm = s.as_ref().and_then(|s| s.mem_temp_c);
                c.gpu_peak = c.gpu_peak.max(c.gpu);
                c.hbm_peak = c.hbm_peak.max(c.hbm);
            });
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

// ==========================================================================
// The memory banks: per-PLL clock and per-partition lock, from the card
// ==========================================================================

/// The first card's banks as `status --detail` read them.
#[derive(Clone, Debug, Default)]
struct Banks {
    /// "31:00.0"
    card: String,
    /// Cards in the PC; the picture shows the first.
    cards: usize,
    /// The clock the PLLs are set to, MHz.
    target_mhz: f64,
    /// Measured clock of each of the 8 HBM PLLs, MHz.
    pll: Vec<f64>,
    /// PLL lock bit of each of the 16 memory partitions (FB0..FB15).
    locks: Vec<Option<bool>>,
    /// When they were read.
    at: String,
    /// (card, PLL MHz, partition locks) of every card after the first.
    others: Vec<(String, Vec<f64>, Vec<Option<bool>>)>,
}

/// Parses `status --detail` output.
fn parse_banks(out: &str) -> Option<Banks> {
    let mut b = Banks::default();
    let mut target = None;
    for line in out.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("banks ") {
            b.cards += 1;
            let mut parts = rest.split_whitespace();
            let card = parts.next()?.to_string();
            let (mut pll, mut locks) = (Vec::new(), Vec::new());
            for part in parts {
                if let Some(v) = part.strip_prefix("pll=") {
                    pll = v.split(',').filter_map(|x| x.parse().ok()).collect();
                } else if let Some(v) = part.strip_prefix("lock=") {
                    locks = v.chars().map(|c| match c {
                        '1' => Some(true),
                        '0' => Some(false),
                        _ => None,
                    }).collect();
                }
            }
            if b.cards > 1 {
                b.others.push((card, pll, locks));
                continue;
            }
            (b.card, b.pll, b.locks) = (card, pll, locks);
            b.target_mhz = target.unwrap_or(0.0);
        } else if target.is_none() && line.contains("(NDIV ") {
            // "31:00.0 · V100-PCIE-32GB · 1053.0 MHz (NDIV 78) · metered ..."
            target = line.split(" MHz (NDIV").next().and_then(|t| t.rsplit(' ').next()).and_then(|t| t.parse().ok());
        }
    }
    (b.cards > 0).then_some(b)
}

/// Re-reads the memory banks after a trial at `ndiv`. Some(why) when a PLL
/// is no longer at the clock that was set, or a partition lost its lock.
fn pll_backoff(ndiv: u8) -> Option<String> {
    if !read_banks() {
        return Some("the memory PLLs could not be re-read after the load".into());
    }
    let Some(b) = ui().lab.banks.clone() else {
        return Some("the memory PLLs could not be re-read after the load".into());
    };
    let want = 13.5 * ndiv as f64;
    // every card, not only the one in the picture
    let first = (b.card.clone(), b.pll.clone(), b.locks.clone());
    for (card, pll, locks) in std::iter::once(&first).chain(b.others.iter()) {
        if pll.is_empty() {
            return Some(format!("{card}: the memory PLLs could not be re-read after the load"));
        }
        if let Some((i, m)) = pll.iter().enumerate().find(|(_, m)| (**m - want).abs() > 2.0) {
            return Some(format!("{card}: HBM PLL {i} is at {m:.1} MHz after the load, not {want:.1}"));
        }
        if let Some(i) = locks.iter().position(|l| *l == Some(false)) {
            return Some(format!("{card}: memory partition FB{i} lost its PLL lock"));
        }
    }
    None
}

/// Reads the banks through the helper and shows them. Quiet: only the
/// debug log sees the tool's output. False when they could not be read.
fn read_banks() -> bool {
    let (_, out) = run_cli(&["status".into(), "--detail".into()], false);
    let Some(mut b) = parse_banks(&out) else { return false };
    {
        b.at = timestamp().split(' ').nth(1).unwrap_or("").to_string();
        let off = b.pll.iter().filter(|m| (*m - b.target_mhz).abs() > 1.0).count();
        let unlocked = b.locks.iter().filter(|l| **l != Some(true)).count();
        if off > 0 || unlocked > 0 {
            say(&format!("Memory banks on {}: {off} PLL(s) off target, {unlocked} partition(s) not locked", b.card));
        }
        lab(|l| l.banks = Some(b));
    }
    true
}

// ==========================================================================
// Benchmark
// ==========================================================================

#[derive(Clone, Copy, Debug, Default)]
struct BenchResult {
    bandwidth_gbs: f64,
    tensor_tflops: f64,
    fp32_tflops: f64,
    core_mhz: f64,
    max_temp_c: u32,
    max_mem_temp_c: Option<u32>,
    power_w: f64,
}

fn run_bench(g: &Gpus, label: &str, temps: Temps) -> Result<BenchResult, String> {
    let temps = g.limits(temps);
    lab(|l| {
        l.mode = LabMode::Bench;
        l.title = format!("Benchmark: {label}");
        l.lines = vec![
            "Memory: device-to-device copies (HBM2 bandwidth)".into(),
            "Tensor: FP16 matrix multiply on the tensor cores".into(),
            "FP32: fused multiply-add on every core".into(),
        ];
        l.phase = None;
        l.clock = None;
        l.measured = [false; TUBE_COUNT];
        l.values = [0.0; TUBE_COUNT];
        l.limit[T_TEMP] = Some(temps.core as f64);
        l.limit[T_HBM] = Some(temps.hbm as f64);
    });
    say(&format!("Benchmark ({label}) on {} card{}...", g.cards.len(), if g.cards.len() == 1 { "" } else { "s" }));
    let (results, watch) = monitored(g, None, false, temps, crate::gpu::bench);
    if stop_requested() {
        return Err("stopped".into());
    }
    if watch.too_hot {
        return Err(format!("too hot: GPU {} °C, HBM {}", watch.max_temp_c, hbm_text(watch.max_mem_temp_c)));
    }
    let mut out = BenchResult { bandwidth_gbs: f64::MAX, tensor_tflops: f64::MAX, fp32_tflops: f64::MAX, ..Default::default() };
    for (card, r) in g.cards.iter().zip(results) {
        let r = r.map_err(|e| format!("{}: {e}", card.dev.bus_id))?;
        say(&format!(
            "  {}: memory {:.0} GB/s, tensor {:.1} TFLOPS, FP32 {:.2} TFLOPS",
            card.dev.bus_id, r.bandwidth_gbs, r.tensor_tflops, r.fp32_tflops
        ));
        out.bandwidth_gbs = out.bandwidth_gbs.min(r.bandwidth_gbs);
        out.tensor_tflops = out.tensor_tflops.min(r.tensor_tflops);
        out.fp32_tflops = out.fp32_tflops.min(r.fp32_tflops);
    }
    let n = watch.samples.max(1) as f64;
    out.core_mhz = watch.core_sum / n;
    out.power_w = watch.power_sum / n;
    out.max_temp_c = watch.max_temp_c;
    out.max_mem_temp_c = watch.max_mem_temp_c;
    lab(|l| {
        l.values = bench_values(&out);
        l.measured = [true; TUBE_COUNT];
        l.measured[T_HBM] = out.max_mem_temp_c.is_some();
    });
    Ok(out)
}

fn hbm_text(t: Option<u32>) -> String {
    t.map_or("not reported".into(), |t| format!("{t} °C"))
}

fn bench_values(b: &BenchResult) -> [f64; TUBE_COUNT] {
    [
        b.bandwidth_gbs,
        b.tensor_tflops,
        b.fp32_tflops,
        b.core_mhz,
        b.max_temp_c as f64,
        b.max_mem_temp_c.unwrap_or(0) as f64,
        b.power_w,
    ]
}

fn ai_score(bw: f64, tensor: f64, bw0: f64, tensor0: f64) -> f64 {
    if bw0 <= 0.0 || tensor0 <= 0.0 {
        return 0.0;
    }
    100.0 * ((bw / bw0) * (tensor / tensor0)).sqrt()
}

fn pct(now: f64, before: f64) -> String {
    if before <= 0.0 {
        return String::new();
    }
    format!("{:+.0}%", (now / before - 1.0) * 100.0)
}

/// Before/after lines for the log, and a one-line summary for the banner.
fn compare(before: &BenchResult, after: &BenchResult) -> (Vec<String>, String) {
    let rows = [
        ("Memory bandwidth", before.bandwidth_gbs, after.bandwidth_gbs, "GB/s", 0),
        ("Tensor FP16", before.tensor_tflops, after.tensor_tflops, "TFLOPS", 1),
        ("FP32", before.fp32_tflops, after.fp32_tflops, "TFLOPS", 2),
        ("Core clock", before.core_mhz, after.core_mhz, "MHz", 0),
        ("Power", before.power_w, after.power_w, "W", 0),
    ];
    let mut lines = vec!["Before / after:".to_string()];
    for (name, b, a, unit, digits) in rows {
        lines.push(format!("  {name:<17} {b:>8.digits$} -> {a:>8.digits$} {unit:<7}{}", pct(a, b)));
    }
    lines.push(format!("  {:<17} {:>8} -> {:>8} °C", "Hottest GPU", before.max_temp_c, after.max_temp_c));
    if let (Some(b), Some(a)) = (before.max_mem_temp_c, after.max_mem_temp_c) {
        lines.push(format!("  {:<17} {b:>8} -> {a:>8} °C", "Hottest HBM"));
    }
    let score = ai_score(after.bandwidth_gbs, after.tensor_tflops, before.bandwidth_gbs, before.tensor_tflops);
    lines.push(format!("  AI score {score:.0} (stock = 100)"));
    let summary = format!(
        "Memory {:.0} -> {:.0} GB/s ({}), tensor {} -> AI score {score:.0}.",
        before.bandwidth_gbs,
        after.bandwidth_gbs,
        pct(after.bandwidth_gbs, before.bandwidth_gbs),
        pct(after.tensor_tflops, before.tensor_tflops)
    );
    (lines, summary)
}

/// `RunV100 --bench <file>`: the stock benchmark only, written to a file.
/// Changes nothing (no clocks, no power), so it runs without the helper.
fn bench_cli(args: &[String]) -> i32 {
    let path = args.first().cloned().unwrap_or_else(|| data_dir().join("bench.txt").display().to_string());
    let text = match open_gpus().and_then(|g| {
        let r = run_bench(&g, "now", Temps { core: 90, hbm: MAX_MEM_TEMP })?;
        Ok(format!(
            "memory_gbs={:.1}\r\ntensor_tflops={:.2}\r\nfp32_tflops={:.3}\r\ncore_mhz={:.0}\r\nmax_temp_c={}\r\nmax_mem_temp_c={}\r\nmem_temp_max_c={}\r\npower_w={:.1}\r\n",
            r.bandwidth_gbs,
            r.tensor_tflops,
            r.fp32_tflops,
            r.core_mhz,
            r.max_temp_c,
            r.max_mem_temp_c.map_or("none".into(), |t| t.to_string()),
            g.mem_max.map_or("none".into(), |t| t.to_string()),
            r.power_w
        ))
    }) {
        Ok(text) => text,
        Err(e) => format!("error={e}\r\n"),
    };
    let debug = ui().debug.clone();
    let ok = !text.starts_with("error=");
    let _ = std::fs::write(&path, format!("{text}\r\n{debug}"));
    if ok {
        0
    } else {
        2
    }
}

/// `RunV100 --load <file> [seconds]`: the optimizer's AI load at the
/// current settings until the temperatures level off or `seconds` (default
/// 60) pass, under the default limits, written to a file: memory
/// test coverage and result, read bandwidth, tensor throughput, the
/// temperature trace and where it was heading, throttle reasons. Changes
/// nothing (no clocks, no power), so it runs without the helper.
fn load_cli(args: &[String]) -> i32 {
    let path = args.first().cloned().unwrap_or_else(|| data_dir().join("load.txt").display().to_string());
    let secs: u64 = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(60).clamp(10, 1800);
    let text = match open_gpus() {
        Err(e) => format!("error={e}\r\n"),
        Ok(g) => {
            let temps = g.limits(Temps { core: DEFAULT_MAX_TEMP, hbm: DEFAULT_MAX_MEM_TEMP });
            // like the optimizer's heat soak: stops early once the temperatures level off
            let share = tensor_share(tune::Profile::Balanced);
            let (results, watch) = monitored(&g, Some(Duration::from_secs(secs)), true, temps, |c, d, l, h| {
                crate::gpu::load(c, d, l, h, share)
            });
            let (settle, settle_hbm) = watch.settle();
            let mut t = String::new();
            for (card, r) in g.cards.iter().zip(&results) {
                match r {
                    Ok(r) => t += &format!(
                        "card={} read_gbs={:.1} tensor_tflops={:.2} verified={} passes={} tested_gb={:.2} problem={}\r\n",
                        card.dev.bus_id, r.bandwidth_gbs, r.tensor_tflops, r.verified, r.passes, r.tested_gb, r.problem
                    ),
                    Err(e) => t += &format!("card={} error={e}\r\n", card.dev.bus_id),
                }
            }
            let n = watch.samples.max(1) as f64;
            t += &format!(
                "seconds={secs}\r\nran_s={:.0}\r\nlevelled_off={}\r\nlimits=GPU {} °C, HBM {} °C\r\nmax_temp_c={}\r\nmax_mem_temp_c={}\r\nsettle_temp_c={}\r\nsettle_mem_temp_c={}\r\n\
                 avg_power_w={:.1}\r\navg_core_mhz={:.0}\r\npower_capped_pct={}\r\nprotective_throttle={}\r\ntoo_hot={}\r\n",
                watch.trace.last().map_or(0.0, |t| t.0),
                settled(&watch.trace),
                temps.core,
                temps.hbm,
                watch.max_temp_c,
                hbm_text(watch.max_mem_temp_c),
                settle.map_or("unknown".into(), |v| format!("{v:.1}")),
                settle_hbm.map_or("unknown".into(), |v| format!("{v:.1}")),
                watch.power_sum / n,
                watch.core_sum / n,
                100 * watch.power_capped / watch.samples.max(1),
                if watch.protect == 0 { "none".into() } else { crate::gpu::throttle_text(watch.protect) },
                watch.too_hot,
            );
            t += "trace (s, GPU °C, HBM °C):\r\n";
            for (sec, gpu, hbm) in watch.trace.iter().step_by(4) {
                t += &format!("{sec:.1} {gpu:.0} {}\r\n", hbm.map_or("-".into(), |h| format!("{h:.0}")));
            }
            t
        }
    };
    let debug = ui().debug.clone();
    let ok = !text.starts_with("error=") && !text.contains("verified=false") && !text.contains(" error=");
    let _ = std::fs::write(&path, format!("{text}\r\n{debug}"));
    if ok {
        0
    } else {
        2
    }
}

/// `RunV100 --efficiency [file] [depth 1-10]`: the efficiency search (most LLM
/// work per watt) with the memory clock at stock, so it needs only NVML and
/// no helper driver or test signing. Power and clocks go back to stock
/// afterwards and nothing is saved: it reports what would be kept. Writes
/// the result and the full log to `file` (default efficiency.txt in the
/// data folder). Exit 0 when a setting was found, 2 otherwise.
fn efficiency_cli(args: &[String]) -> i32 {
    // [file] [depth]: a lone number is the depth; "thorough" means depth 9
    let depth_of = |a: &str| -> Option<u8> {
        let a = a.trim().to_ascii_lowercase();
        if a == "thorough" {
            return Some(9);
        }
        a.parse::<u32>().ok().map(|d| d.clamp(1, 10) as u8)
    };
    let (path, depth) = match args {
        [] => (None, None),
        [one] => match depth_of(one) {
            Some(d) => (None, Some(d)),
            None => (Some(one.clone()), None),
        },
        [file, d, ..] => match depth_of(d) {
            Some(d) => (Some(file.clone()), Some(d)),
            None => {
                let _ = std::fs::write(file, format!("result=none\r\nerror=depth must be 1-10, not '{d}'\r\n"));
                return 2;
            }
        },
    };
    let path = path.unwrap_or_else(|| data_dir().join("efficiency.txt").display().to_string());
    let depth = depth.unwrap_or(tune::Depth::DEFAULT);
    let opts = Options {
        bench: false,
        optimize: true,
        depth,
        profile: tune::Profile::Efficient,
        max_temp: DEFAULT_MAX_TEMP,
        max_mem_temp: DEFAULT_MAX_MEM_TEMP,
    };
    NO_HELPER.store(true, Ordering::Relaxed); // memory stays at stock: no helper calls
    let models = detect_models();
    say(&format!("Efficiency test on {models} (memory at stock; nothing is saved)"));
    // the run takes up to hours: the file shows the log so far while it
    // runs (the lock keeps a late progress write off the final result)
    let done = std::sync::Arc::new(std::sync::Mutex::new(false));
    {
        let (done, path) = (done.clone(), path.clone());
        std::thread::spawn(move || loop {
            {
                let finished = done.lock().unwrap_or_else(|e| e.into_inner());
                if *finished {
                    return;
                }
                let debug = ui().debug.clone();
                let _ = std::fs::write(&path, format!("result=running\r\n\r\n{debug}"));
            }
            std::thread::sleep(Duration::from_secs(15));
        });
    }
    let (text, ok) = match open_gpus() {
        Err(e) => (format!("error={e}\r\n"), false),
        Ok(g) => match run_optimizer(&g, &opts, false) {
            Ok(Some((best, stock, score, base))) => (
                format!(
                    "result={}\r\nwork_per_watt_pct={score:.1}\r\nllm_speed_pct={:.1}\r\navg_power_w={:.1} (stock {:.1})\r\nkeep=power_w {} core_mhz {} (stock: power_w {} core_mhz {})\r\n\
                     note=power and clocks are back at stock; nothing was saved\r\n",
                    if best.setting == stock { "stock (nothing beat stock)" } else { "found" },
                    tune::speed_for(&best, &base, tune::Profile::Efficient),
                    best.avg_power_w,
                    base.avg_power_w,
                    best.setting.power_w, best.setting.core_mhz, stock.power_w, stock.core_mhz
                ),
                true,
            ),
            Ok(None) => ("result=stopped\r\n".into(), false),
            Err(e) => (format!("result=none\r\nerror={e}\r\n"), false),
        },
    };
    reset_board_knobs();
    let mut finished = done.lock().unwrap_or_else(|e| e.into_inner());
    *finished = true;
    let debug = ui().debug.clone();
    let _ = std::fs::write(&path, format!("{text}\r\n{debug}"));
    drop(finished);
    if ok {
        0
    } else {
        2
    }
}

// ==========================================================================
// Optimizer
// ==========================================================================

struct WinRig<'a> {
    g: &'a Gpus,
    temps: Temps,
    /// The memory clock the cards ship at.
    stock: u8,
    trial_s: u64,
    soak_s: u64,
    /// The longest the stock heat soak runs.
    warmup_s: u64,
    /// The last trial ran too hot: let the card cool before the next.
    was_hot: bool,
    /// What the load imitates.
    profile: tune::Profile,
    /// The memory clock the cards are at now.
    ndiv: u8,
    power_w: u32,
    /// The card's default power limit, W.
    power_default: u32,
    core_mhz: u32,
    trials: usize,
    /// A restore failed: stop everything.
    broken: Option<String>,
}

fn setting_text(s: &tune::Setting) -> String {
    format!("memory {} MHz (NDIV {}), core {} MHz, {} W", mhz(s.ndiv as u32), s.ndiv, s.core_mhz, s.power_w)
}

/// "depth 3 of 10 (25 s steps, 2 min soak, about 20 min)" for the log.
fn depth_text(d: &tune::Depth, memory: bool, per_watt: bool) -> String {
    format!(
        "depth {} of 10 ({} steps, {} soak, {} core clocks, {} W fine power steps, {} reruns, about {} min)",
        d.level,
        duration_text(d.trial_s),
        duration_text(d.soak_s),
        d.cores,
        d.fine_step_w,
        d.confirm,
        d.minutes(if memory { 6 } else { 0 }, per_watt)
    )
}

fn phase_name(p: tune::Phase) -> &'static str {
    match p {
        tune::Phase::Baseline => "Stock",
        tune::Phase::Memory => "Memory",
        tune::Phase::Core => "Core",
        tune::Phase::Power => "Power",
        tune::Phase::Climb => "Climb",
        tune::Phase::Confirm => "Confirm",
        tune::Phase::Soak => "Soak",
    }
}

impl WinRig<'_> {
    /// Puts the setting on every card. Err is the verdict to report.
    fn apply(&mut self, s: tune::Setting) -> Result<(), (tune::Verdict, String)> {
        use tune::Verdict;
        if s.power_w != self.power_w {
            for c in &self.g.cards {
                self.g.nvml.set_power(c.nvml, s.power_w).map_err(|e| (Verdict::Unstable, e))?;
            }
            self.power_w = s.power_w;
            lab(|l| l.limit[T_POWER] = Some(s.power_w as f64));
        }
        if s.core_mhz != self.core_mhz {
            for c in &self.g.cards {
                self.g.nvml.set_core(c.nvml, s.core_mhz).map_err(|e| (Verdict::Unstable, e))?;
            }
            self.core_mhz = s.core_mhz;
        }
        if s.ndiv != self.ndiv {
            // never jump straight from one raised clock to another lower one
            if s.ndiv < self.ndiv && self.ndiv != self.stock {
                self.restore_memory()?;
            }
            if s.ndiv != self.stock {
                let (code, out) = run_cli(&apply_args(s.ndiv as u32), false);
                match code {
                    0 => self.ndiv = s.ndiv,
                    2 | 3 => {
                        let last = out.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
                        return Err((Verdict::Errors, format!("the memory clock did not take ({last})")));
                    }
                    _ => {
                        self.ndiv = 0; // unknown
                        self.restore_memory()?;
                        return Err((Verdict::Errors, format!("the memory clock change ended badly (exit {code})")));
                    }
                }
            }
        }
        Ok(())
    }

    fn restore_memory(&mut self) -> Result<(), (tune::Verdict, String)> {
        if restore_with_retries(&mut |line| dbg(line)) == 0 {
            self.ndiv = self.stock;
            Ok(())
        } else {
            let why = "restoring the stock memory clock failed".to_string();
            self.broken = Some(why.clone());
            STOP.store(true, Ordering::Relaxed);
            Err((tune::Verdict::Stopped, why))
        }
    }

    /// Back to stock: memory, core application clocks and power.
    fn reset(&mut self, power_default: u32) -> Result<(), String> {
        for c in &self.g.cards {
            if let Err(e) = self.g.nvml.reset_core(c.nvml) {
                say(&format!("  {}: {e}", c.dev.bus_id));
            }
            if let Err(e) = self.g.nvml.set_power(c.nvml, power_default) {
                say(&format!("  {}: {e}", c.dev.bus_id));
            }
        }
        if self.ndiv != self.stock {
            self.restore_memory().map_err(|(_, e)| e)?;
        }
        Ok(())
    }

    /// Lets a card that just ran too hot come back well under its limits,
    /// so the next trial is not failed by the last one's heat. HBM2 drops
    /// several degrees within a second of the load stopping while the heat
    /// sink stays hot, so it waits at least COOL_MIN and to 6 °C under the
    /// limits, and a missing HBM reading on a card that reports HBM counts as
    /// still hot.
    fn cool_down(&self) {
        const COOL_MIN: Duration = Duration::from_secs(30);
        let target = self.temps.core.saturating_sub(6);
        let hbm_target = self.temps.hbm.saturating_sub(6);
        let begin = Instant::now();
        let until = begin + Duration::from_secs(240);
        let reports_hbm = self.g.mem_max.is_some();
        loop {
            let samples: Vec<_> = self.g.cards.iter().filter_map(|c| self.g.nvml.sample(c.nvml)).collect();
            let temp = samples.iter().map(|s| s.temp_c).max().unwrap_or(0);
            let hbm = samples.iter().filter_map(|s| s.mem_temp_c).max();
            lab(|l| {
                l.values[T_TEMP] = temp as f64;
                if let Some(h) = hbm {
                    l.values[T_HBM] = h as f64;
                }
                for i in [T_MEM, T_TENSOR] {
                    l.values[i] = 0.0;
                }
            });
            let hbm_cool = match hbm {
                Some(h) => h <= hbm_target,
                None => !reports_hbm,
            };
            let cool = temp <= target && hbm_cool && begin.elapsed() >= COOL_MIN;
            if cool || Instant::now() > until || stop_requested() {
                say(&format!(
                    "  cooled {:.0} s: GPU {temp} °C, HBM {}{}",
                    begin.elapsed().as_secs_f64(),
                    hbm_text(hbm),
                    if cool { "" } else { " (still warm at the time limit)" }
                ));
                return;
            }
            let hbm_note = hbm.map_or(String::new(), |h| format!(", HBM {h} °C"));
            lab(|l| l.lines = vec![format!("Cooling to {target} °C before the next step ({temp} °C now{hbm_note})")]);
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

impl tune::Rig for WinRig<'_> {
    fn trial(&mut self, s: tune::Setting, phase: tune::Phase) -> tune::Trial {
        use tune::Verdict;
        let mut t = tune::Trial {
            setting: s,
            verdict: Verdict::Stopped,
            bandwidth_gbs: 0.0,
            tensor_tflops: 0.0,
            max_temp_c: 0,
            max_mem_temp_c: 0,
            settle_temp_c: 0,
            settle_mem_temp_c: 0,
            avg_power_w: 0.0,
            avg_core_mhz: 0.0,
        };
        if stop_requested() {
            return t;
        }
        self.trials += 1;
        say(&format!("Trial {} ({}): {}", self.trials, phase_name(phase), setting_text(&s)));
        if std::mem::take(&mut self.was_hot) {
            self.cool_down();
        }
        let seconds = match phase {
            tune::Phase::Soak => self.soak_s,
            tune::Phase::Baseline => self.warmup_s,
            _ => self.trial_s,
        };
        let doing = match phase {
            tune::Phase::Baseline => "measuring stock first".to_string(),
            tune::Phase::Memory => "trying a higher memory clock".to_string(),
            tune::Phase::Core => "trying a higher core clock".to_string(),
            tune::Phase::Climb => format!("stock ran too hot: climbing from the minimums, {} MHz at {} W", s.core_mhz, s.power_w),
            tune::Phase::Power if self.profile.per_watt() => format!("trying a {} W power limit for more work per watt", s.power_w),
            tune::Phase::Power if s.power_w < self.power_default => format!("trying a {} W power limit to stay under the temperature limits", s.power_w),
            tune::Phase::Power => format!("trying a {} W power limit for more speed", s.power_w),
            tune::Phase::Confirm => "measuring a top candidate again to be sure".to_string(),
            tune::Phase::Soak => "proving the best setting holds".to_string(),
        };
        step(S_OPT, St::Busy, &format!("trial {}: {doing}", self.trials));
        say(&format!("Trial {}: {doing}", self.trials));
        lab(|l| {
            l.title = format!("Optimizing: trial {} · {doing}", self.trials);
            l.phase = Some(phase);
            l.lines = vec![
                format!("Memory {} MHz  ·  NDIV {}", mhz(s.ndiv as u32), s.ndiv),
                format!("Core {} MHz  ·  power limit {} W", s.core_mhz, s.power_w),
                if phase == tune::Phase::Soak {
                    format!("Soak: the winner runs {} to prove it holds", duration_text(seconds))
                } else if phase == tune::Phase::Baseline {
                    format!("Heat soak at stock: runs until the temperatures level off (up to {})", duration_text(seconds))
                } else {
                    format!("AI load: memory test over most of the HBM2 + tensor math, every word checked, {}", duration_text(seconds))
                },
            ];
            l.clock = None;
        });
        if let Err((verdict, why)) = self.apply(s) {
            say(&format!("  -> {why}"));
            t.verdict = verdict;
            return t;
        }
        if !no_helper() {
            read_banks();
        }
        let ecc_before: Vec<_> = self.g.cards.iter().map(|c| self.g.nvml.ecc(c.nvml)).collect();
        lab(|l| l.clock = Some((Instant::now(), Duration::from_secs(seconds))));
        // the stock baseline heat-soaks the card: it runs until the
        // temperatures level off, so every later trial starts warm
        let soak_in = phase == tune::Phase::Baseline;
        let share = tensor_share(self.profile);
        let (results, watch) = monitored(self.g, Some(Duration::from_secs(seconds)), soak_in, self.temps, |c, d, l, h| {
            crate::gpu::load(c, d, l, h, share)
        });
        if soak_in {
            let s = watch.trace.last().map_or(0.0, |t| t.0);
            say(&format!(
                "  heat soak: {s:.0} s, GPU {} °C, HBM {}{}",
                watch.trace.last().map_or(0.0, |t| t.1),
                hbm_text(watch.trace.last().and_then(|t| t.2).map(|h| h as u32)),
                if settled(&watch.trace) { ", levelled off" } else { ", still rising at the time limit" }
            ));
        }
        lab(|l| l.clock = None);

        let n = watch.samples.max(1) as f64;
        t.max_temp_c = watch.max_temp_c;
        t.max_mem_temp_c = watch.max_mem_temp_c.unwrap_or(0);
        let (settle, settle_hbm) = watch.settle();
        t.settle_temp_c = settle.map_or(0, |v| v.round() as u32);
        t.settle_mem_temp_c = settle_hbm.map_or(0, |v| v.round() as u32);
        let heading_hot = if settle.is_some_and(|v| v > self.temps.core as f64 + 0.5) {
            Some(format!("GPU heading for {} °C (limit {})", t.settle_temp_c, self.temps.core))
        } else if settle_hbm.is_some_and(|v| v > self.temps.hbm as f64 + 0.5) {
            Some(format!("HBM heading for {} °C (limit {})", t.settle_mem_temp_c, self.temps.hbm))
        } else if watch.protect != 0 {
            Some(format!("the card throttled itself ({})", crate::gpu::throttle_text(watch.protect)))
        } else {
            None
        };
        let capped = 100 * watch.power_capped / watch.samples.max(1);
        dbg(&format!(
            "  settle: GPU {}, HBM {}; at the power limit {capped}% of the time",
            settle.map_or("?".into(), |v| format!("{v:.0} °C")),
            settle_hbm.map_or("?".into(), |v| format!("{v:.0} °C")),
        ));
        t.avg_power_w = watch.late_power();
        t.avg_core_mhz = watch.core_sum / n;
        t.bandwidth_gbs = f64::MAX;
        t.tensor_tflops = f64::MAX;
        let mut problem = None;
        for (card, r) in self.g.cards.iter().zip(&results) {
            match r {
                Ok(r) => {
                    dbg(&format!("  {}: {} passes over {:.1} GB, all words checked", card.dev.bus_id, r.passes, r.tested_gb));
                    t.bandwidth_gbs = t.bandwidth_gbs.min(r.bandwidth_gbs);
                    t.tensor_tflops = t.tensor_tflops.min(r.tensor_tflops);
                    if !r.verified && problem.is_none() {
                        problem = Some((Verdict::Errors, format!("{}: {}", card.dev.bus_id, r.problem)));
                    }
                }
                Err(e) => {
                    if problem.is_none() {
                        problem = Some((Verdict::Unstable, format!("{}: {e}", card.dev.bus_id)));
                    }
                }
            }
        }
        if t.bandwidth_gbs == f64::MAX {
            t.bandwidth_gbs = 0.0;
            t.tensor_tflops = 0.0;
        }
        for (card, before) in self.g.cards.iter().zip(&ecc_before) {
            // only what changed during this trial: a page retirement stays
            // pending (and counts stay up) until the driver reloads, and must
            // not fail every later trial
            if let (Some((c0, u0, p0)), Some((c1, u1, p1))) = (before, self.g.nvml.ecc(card.nvml)) {
                if (c1 > *c0 || u1 > *u0 || (p1 && !*p0)) && problem.is_none() {
                    let pending = if p1 && !*p0 { ", a memory page retirement is now pending" } else { "" };
                    problem = Some((
                        Verdict::Errors,
                        format!("{}: ECC corrected {c0} -> {c1}, uncorrected {u0} -> {u1}{pending}", card.dev.bus_id),
                    ));
                }
            }
        }
        // the memory clock must still be where it was put: an HBM PLL that
        // backed off under load is a failure, not a pass at a lower clock
        if problem.is_none() && s.ndiv != self.stock && !stop_requested() {
            if let Some(why) = pll_backoff(s.ndiv) {
                problem = Some((Verdict::Errors, why));
            }
        }
        t.verdict = if stop_requested() {
            Verdict::Stopped
        } else if watch.too_hot {
            self.was_hot = true;
            Verdict::TooHot
        } else if let Some(why) = heading_hot.filter(|_| problem.is_none()) {
            say(&format!("  -> {why}"));
            self.was_hot = true;
            Verdict::TooHot
        } else if let Some((verdict, why)) = problem {
            say(&format!("  -> {why}"));
            verdict
        } else {
            Verdict::Pass
        };
        t
    }
}

/// The memory clock the cards ship at (NDIV); 65 for most V100s, 60 for the
/// FHHL, 82 for the V100S. Set from the PCI device IDs at start.
static STOCK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(65);

fn stock_ndiv() -> u8 {
    STOCK.load(Ordering::Relaxed)
}

/// Finds the V100 models from their PCI device IDs: sets [`STOCK`] and
/// returns a name for the header, like "Tesla V100-SXM2-16GB" or
/// "2 x Tesla V100-PCIE-32GB".
fn detect_models() -> String {
    let Some((0, out)) = run_timed(
        "nvidia-smi",
        &["--query-gpu=pci.bus_id,pci.device_id,name", "--format=csv,noheader"],
        SMI_TIMEOUT,
    ) else {
        return "Tesla V100".into();
    };
    let mut names = Vec::new();
    let mut stock = 0u8;
    for row in out.lines() {
        let f: Vec<&str> = row.split(',').map(str::trim).collect();
        if f.len() < 3 || !f[2].contains("V100") {
            continue;
        }
        let id = u32::from_str_radix(f[1].trim_start_matches("0x").trim_start_matches("0X"), 16).unwrap_or(0) >> 16;
        match v100_unlock::card::model_for(id as u16) {
            Some(m) => {
                dbg(&format!("{}: {} (device {id:04x}), ships at NDIV {}", f[0], m.name, m.stock_ndiv));
                stock = stock.max(m.stock_ndiv);
            }
            None => dbg(&format!("{}: device {id:04x} is not in the V100 table", f[0])),
        }
        names.push(f[2].to_string());
    }
    if stock > 0 {
        STOCK.store(stock, Ordering::Relaxed);
    }
    match names.as_slice() {
        [] => "Tesla V100".into(),
        [one] => one.clone(),
        many if many.iter().all(|n| *n == many[0]) => format!("{} x {}", many.len(), many[0]),
        many => many.join(" + "),
    }
}

/// Runs the search, then puts every card back to stock. Returns the best
/// setting found (None: keep the current config).
/// Share of each load round on tensor math for a profile: the
/// complement of the score's bandwidth weight, so the heat the trial makes
/// matches the work it scores.
fn tensor_share(profile: tune::Profile) -> f64 {
    1.0 - profile.bandwidth_weight()
}

/// Start of the optimizer's error when even stock runs too hot.
const TOO_HOT_AT_STOCK: &str = "too hot at stock";

fn duration_text(seconds: u64) -> String {
    if seconds >= 120 && seconds.is_multiple_of(60) {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

/// `memory` false keeps the HBM2 at stock: only NVML's power limit and core
/// clocks are tuned, which needs no helper driver (and so no test signing).
fn run_optimizer(g: &Gpus, opts: &Options, memory: bool) -> Result<Option<(tune::Trial, tune::Setting, f64, tune::Trial)>, String> {
    let temps = g.limits(opts.temps());
    let stock = stock_ndiv();
    let (power_min, power_max, power_default, _) =
        g.nvml.power_limits(g.cards[0].nvml).ok_or("NVML cannot read the power limits")?;
    let (core_default, supported) = g.nvml.core_clocks(g.cards[0].nvml).ok_or("NVML cannot read the supported core clocks")?;
    let depth = tune::Depth::of(opts.depth);
    let limits = tune::Limits {
        profile: opts.profile,
        ndivs: if memory { tune::Limits::ndiv_ladder(stock) } else { vec![stock] },
        cores: tune::core_ladder(&supported, core_default, depth.cores),
        cores_low: tune::core_ladder_low(&supported, core_default, depth.cores),
        power_default_w: power_default,
        power_min_w: power_min,
        power_max_w: power_max,
        fine_step_w: depth.fine_step_w,
        confirm: depth.confirm,
    };
    say(&format!(
        "Optimizer for {}: max GPU {} °C, HBM {} °C, {}. Memory NDIV {:?} (stock {stock}), core {:?} MHz (if stock runs too hot, the climb starts at {:?} MHz), power {power_min}..{power_max} W (default {power_default} W)",
        opts.profile.label(),
        temps.core,
        temps.hbm,
        depth_text(&depth, memory && !no_helper(), opts.profile.per_watt()),
        limits.ndivs,
        limits.cores,
        limits.cores_low
    ));
    if !memory {
        say("The memory clock stays at stock (that needs the helper driver); core clock and power limit are tuned.");
    } else if limits.ndivs.len() < 2 {
        say("These cards already ship at the top of the memory ladder; the optimizer tunes core and power only.");
    }
    lab(|l| {
        l.mode = LabMode::Optimize;
        l.history.clear();
        l.before = [None; TUBE_COUNT];
        l.limit[T_TEMP] = Some(temps.core as f64);
        l.limit[T_HBM] = Some(temps.hbm as f64);
        l.limit[T_POWER] = Some(power_default as f64);
        l.full[T_POWER] = (power_max as f64).max(TUBE_FULL[T_POWER]);
        l.score_label = if opts.profile.per_watt() {
            "best work per watt, % of stock".into()
        } else {
            format!("best, % of stock · {}", opts.profile.key())
        };
    });
    let mut rig = WinRig {
        g,
        temps,
        stock,
        trial_s: depth.trial_s,
        soak_s: depth.soak_s,
        warmup_s: depth.warmup_s,
        was_hot: false,
        profile: opts.profile,
        ndiv: stock,
        power_w: power_default,
        power_default,
        core_mhz: core_default,
        trials: 0,
        broken: None,
    };
    let mut best_score = 0.0f64;
    let mut report = |t: &tune::Trial, phase: tune::Phase, base: &tune::Trial| {
        let score = tune::score_for(t, base, opts.profile);
        let pass = t.verdict == tune::Verdict::Pass;
        if pass {
            best_score = best_score.max(score);
        }
        say(&format!(
            "  -> {:?}: {:.0} GB/s, {:.1} TFLOPS, GPU {} °C, HBM {}, {:.0} W, {:.0} MHz, score {score:.0}",
            t.verdict,
            t.bandwidth_gbs,
            t.tensor_tflops,
            t.max_temp_c,
            hbm_text((t.max_mem_temp_c > 0).then_some(t.max_mem_temp_c)),
            t.avg_power_w,
            t.avg_core_mhz
        ));
        let new_best = pass && score >= best_score;
        lab(|l| {
            l.history.push((score, t.verdict, new_best));
            if phase == tune::Phase::Baseline && pass {
                l.before = trial_marks(t);
            }
            l.score = Some(best_score);
        });
    };
    let result = tune::optimize(&mut rig, &limits, &mut report);
    say("Optimizer: putting stock clocks and power back...");
    let reset = rig.reset(power_default);
    if let Some(why) = rig.broken.take() {
        return Err(why);
    }
    reset?;
    match result {
        Err(base) if base.verdict == tune::Verdict::TooHot => Err(format!(
            "{TOO_HOT_AT_STOCK}: under sustained AI load this card goes over your limits even at stock \
             and at its lowest power limit and core clock (GPU {} °C, HBM {} on the stock run; limits {} °C and {} °C). \
             The HBM2 stacks are usually the hot part on a passive V100: more airflow over the card \
             is needed before any overclock",
            base.max_temp_c,
            hbm_text((base.max_mem_temp_c > 0).then_some(base.max_mem_temp_c)),
            temps.core,
            temps.hbm
        )),
        Err(t) if t.setting != limits.stock() => Err(format!(
            "stock was too hot, and the lower power limit {} W that fit it failed its soak ({:?}), so nothing can be tuned",
            t.setting.power_w, t.verdict
        )),
        Err(base) => Err(format!("stock settings did not pass ({:?}), so nothing can be tuned", base.verdict)),
        Ok(out) if out.stopped => {
            say("Optimizer stopped. Your saved settings are unchanged.");
            Ok(None)
        }
        Ok(out) => {
            let score = limits.score(&out.best, &out.baseline);
            let what = if opts.profile.per_watt() {
                format!(
                    "work per watt {score:.0}% of stock, at {:.0}% of stock's LLM speed and {:.0} W (stock {:.0} W)",
                    tune::speed_for(&out.best, &out.baseline, opts.profile),
                    out.best.avg_power_w,
                    out.baseline.avg_power_w
                )
            } else {
                format!("AI score {score:.0} (stock = 100)")
            };
            say(&format!(
                "Best: {} -> {what}, hottest GPU {} °C, HBM {}, {} trials",
                setting_text(&out.best.setting),
                out.best.max_temp_c,
                hbm_text((out.best.max_mem_temp_c > 0).then_some(out.best.max_mem_temp_c)),
                out.trials.len()
            ));
            lab(|l| {
                l.score = Some(score);
                l.before = trial_marks(&out.baseline);
                let fp32 = l.values[T_FP32];
                l.values = trial_marks(&out.best).map(|v| v.unwrap_or(0.0));
                l.values[T_FP32] = fp32;
            });
            Ok(Some((out.best, limits.stock(), score, out.baseline)))
        }
    }
}

/// What the optimizer's pick changes against stock, for the log and the
/// keep-or-stock question: settings, measured speed, power, temperatures,
/// and LLM work per watt (tokens per watt, estimated from the measured
/// read bandwidth and tensor speed per watt of board power).
fn result_text(best: &tune::Trial, base: &tune::Trial, stock: tune::Setting, profile: tune::Profile) -> String {
    let s = best.setting;
    let per_w = |bw: f64, w: f64| if w > 0.0 { bw / w } else { 0.0 };
    let mut t = String::new();
    t += &format!("Tuned for: {}\n\n", profile.label());
    t += "Settings (stock -> new):\n";
    t += &format!("  Memory clock: {} -> {} MHz\n", mhz(stock.ndiv as u32), mhz(s.ndiv as u32));
    t += &format!("  Core clock: {} -> {} MHz\n", stock.core_mhz, s.core_mhz);
    t += &format!("  Power limit: {} -> {} W\n\n", stock.power_w, s.power_w);
    t += "Measured (stock -> new):\n";
    t += &format!("  Power drawn: {:.0} -> {:.0} W\n", base.avg_power_w, best.avg_power_w);
    t += &format!("  Memory read: {:.0} -> {:.0} GB/s\n", base.bandwidth_gbs, best.bandwidth_gbs);
    t += &format!("  Tensor: {:.1} -> {:.1} TFLOPS\n", base.tensor_tflops, best.tensor_tflops);
    t += &format!(
        "  Read per watt: {:.2} -> {:.2} GB/s per W\n",
        per_w(base.bandwidth_gbs, base.avg_power_w),
        per_w(best.bandwidth_gbs, best.avg_power_w)
    );
    t += &format!(
        "  Hottest GPU / HBM: {} / {} -> {} / {} °C\n\n",
        base.max_temp_c,
        hbm_text((base.max_mem_temp_c > 0).then_some(base.max_mem_temp_c)),
        best.max_temp_c,
        hbm_text((best.max_mem_temp_c > 0).then_some(best.max_mem_temp_c))
    );
    let speed = tune::speed_for(best, base, tune::Profile::Llm);
    t += &format!("LLM speed: {speed:.0}% of stock\n");
    // plain speed per watt, without the efficiency profile's speed floor
    if best.avg_power_w > 0.0 && base.avg_power_w > 0.0 && speed > 0.0 {
        let per_watt = speed / (best.avg_power_w / base.avg_power_w);
        t += &format!("LLM tokens per watt (estimate): {:+.0}% vs stock\n", per_watt - 100.0);
    } else {
        t += "LLM tokens per watt: unknown (no power reading)\n";
    }
    if !profile.per_watt() {
        t += &format!("AI score ({}): {:.0} (stock = 100)\n", profile.key(), tune::score_for(best, base, profile));
    }
    t
}

/// A trial as tube values (FP32 is not part of the AI load).
fn trial_marks(t: &tune::Trial) -> [Option<f64>; TUBE_COUNT] {
    [
        Some(t.bandwidth_gbs),
        Some(t.tensor_tflops),
        None,
        Some(t.avg_core_mhz),
        Some(t.max_temp_c as f64),
        (t.max_mem_temp_c > 0).then_some(t.max_mem_temp_c as f64),
        Some(t.avg_power_w),
    ]
}

/// Puts NVIDIA's own knobs back to default on every V100: application
/// clocks and power limit. Used after a failure or a restore.
fn reset_board_knobs() {
    let Ok(nvml) = crate::gpu::Nvml::load() else { return };
    for id in find_v100s() {
        let Ok(h) = nvml.handle(&id) else { continue };
        let _ = nvml.reset_core(h);
        if let Some((_, _, def, cur)) = nvml.power_limits(h) {
            if cur != def {
                match nvml.set_power(h, def) {
                    Ok(()) => say(&format!("{id}: power limit back to {def} W")),
                    Err(e) => say(&format!("{id}: {e}")),
                }
            }
        }
    }
}

/// The name of the startup task that reapplies the saved settings.
const AUTOSTART_TASK: &str = "RunV100 apply saved settings";

/// The copy of RunV100 the startup task runs, with its RunV100.cfg beside
/// it. The task runs as SYSTEM before anyone logs in, when a drive such as
/// X: may not be there yet, so the copy lives on C:, in Program Files: only
/// administrators can write there, so no user can plant a program or DLL
/// next to it that SYSTEM would then load.
fn autostart_dir() -> PathBuf {
    let root = std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into());
    Path::new(&root).join("V100Unlock")
}

fn autostart_exe() -> PathBuf {
    autostart_dir().join("RunV100-apply.exe")
}

fn schtasks(args: &[&str]) -> Option<(i32, String)> {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let exe = Path::new(&root).join("System32\\schtasks.exe");
    run_timed(&exe.display().to_string(), args, Duration::from_secs(30))
}

/// Turns the startup task on (copying this exe and `cfg_text` to
/// [`autostart_dir`]) or off (removing the task and the copy). Needs
/// administrator rights.
fn set_autostart(on: Option<&str>) -> Result<String, String> {
    let exe = autostart_exe();
    let cfg = exe.with_file_name("RunV100.cfg");
    if let Some(cfg_text) = on {
        let dir = autostart_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        if exe_path() != exe {
            // replaced, not overwritten in place, so no old owner or ACL carries over
            let _ = std::fs::remove_file(&exe);
            std::fs::copy(exe_path(), &exe).map_err(|e| format!("cannot copy RunV100 to {}: {e}", exe.display()))?;
        }
        let _ = std::fs::remove_file(&cfg);
        std::fs::write(&cfg, cfg_text).map_err(|e| format!("cannot write {}: {e}", cfg.display()))?;
        let run = format!("\"{}\" --apply-saved", exe.display());
        match schtasks(&["/Create", "/TN", AUTOSTART_TASK, "/SC", "ONSTART", "/DELAY", "0001:00", "/RU", "SYSTEM", "/RL", "HIGHEST", "/F", "/TR", &run]) {
            Some((0, _)) => Ok(format!("at every startup, task \"{AUTOSTART_TASK}\" applies {}", cfg.display())),
            Some((code, out)) => Err(format!("schtasks failed ({code}): {}", out.trim())),
            None => Err("schtasks did not run".into()),
        }
    } else {
        let exists = matches!(schtasks(&["/Query", "/TN", AUTOSTART_TASK]), Some((0, _)));
        let removed = if !exists {
            Ok("no startup task to remove".into())
        } else {
            match schtasks(&["/Delete", "/TN", AUTOSTART_TASK, "/F"]) {
                Some((0, _)) => Ok(format!("startup task \"{AUTOSTART_TASK}\" removed")),
                Some((code, out)) => Err(format!("schtasks failed ({code}): {}", out.trim())),
                None => Err("schtasks did not run".into()),
            }
        };
        if removed.is_ok() && exe_path() != exe {
            let _ = std::fs::remove_file(&cfg);
            let _ = std::fs::remove_file(&exe);
        }
        removed
    }
}

/// A startup-task change waiting for the run's final check (Some(None):
/// remove the task; Some(Some(cfg text)): create it).
static PENDING_AUTOSTART: Mutex<Option<Option<String>>> = Mutex::new(None);

/// Carries out the pending startup-task change. Called once the run passed.
fn finish_autostart() -> String {
    let Some(change) = PENDING_AUTOSTART.lock().unwrap_or_else(|e| e.into_inner()).take() else { return String::new() };
    match set_autostart(change.as_deref()) {
        Ok(t) => {
            say(&format!("Startup: {t}"));
            if change.is_some() {
                if let Some(why) = tripped() {
                    say(&format!("Note: the watchdog trip flag is set ({why}); the startup task skips until it is cleared (run RunV100 with test signing on)."));
                    return "\nThe startup task is set, but it skips while the watchdog trip flag is set.".into();
                }
                "\nThese settings are applied at every startup (no test).".into()
            } else {
                String::new()
            }
        }
        Err(e) => {
            say(&format!("Startup task not changed: {e}"));
            format!("\nStartup task not changed: {e}")
        }
    }
}

/// After a failure: drops a pending change and removes the startup task,
/// so settings that failed are not applied at the next startup.
fn cancel_autostart() {
    PENDING_AUTOSTART.lock().unwrap_or_else(|e| e.into_inner()).take();
    match set_autostart(None) {
        Ok(t) => say(&format!("Startup: {t}")),
        Err(e) => say(&format!("Startup task could not be removed: {e}")),
    }
}

/// `RunV100 --autostart on|off`: turns the startup task on (with the
/// settings in RunV100.cfg next to this exe) or off. Exit 0 on success.
fn autostart_cli(args: &[String]) -> i32 {
    let result = match args.first().map(|a| a.to_ascii_lowercase()) {
        Some(a) if a == "on" => match Config::load() {
            Ok(cfg) => set_autostart(Some(&cfg.text(" (applied at every startup by RunV100 --apply-saved)"))),
            Err(e) => Err(e),
        },
        Some(a) if a == "off" => set_autostart(None),
        _ => Err("usage: RunV100 --autostart on|off".into()),
    };
    let text = match &result {
        Ok(t) => format!("ok={t}\r\n"),
        Err(e) => format!("error={e}\r\n"),
    };
    let _ = std::fs::write(data_dir().join("autostart.txt"), &text);
    if result.is_ok() {
        0
    } else {
        2
    }
}

/// `RunV100 --apply-saved`: applies the power limit and core clock from the
/// RunV100.cfg next to this exe to every V100, through NVML, without any
/// test. Run by the startup task. The memory clock is not applied here (that
/// needs the helper driver). Skipped when the watchdog tripped. Waits up to
/// two minutes for the NVIDIA driver to come up. Logs to apply-saved.txt in
/// the data folder. Exit 0 when everything applied.
fn apply_saved_cli() -> i32 {
    let ok = (|| -> Result<(), String> {
        let cfg = Config::load()?;
        say(&format!("Saved settings from {}: core_mhz={} power_w={} (0 = leave alone)", Config::path().display(), cfg.core_mhz, cfg.power_w));
        if let Some(why) = tripped() {
            return Err(format!("not applied: the watchdog tripped ({why}); run RunV100 to check the cards"));
        }
        if cfg.core_mhz == 0 && cfg.power_w == 0 {
            say("Nothing to apply: both are at stock.");
            return Ok(());
        }
        let until = Instant::now() + Duration::from_secs(120);
        let (nvml, ids) = loop {
            let ids = find_v100s();
            match crate::gpu::Nvml::load() {
                Ok(n) if !ids.is_empty() => break (n, ids),
                r => {
                    if Instant::now() >= until {
                        return Err(match r {
                            Err(e) => format!("NVML not ready after 2 minutes: {e}"),
                            Ok(_) => "no V100 found after 2 minutes".into(),
                        });
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        };
        // like a normal run: no change on a card with uncorrected errors
        // this boot or a page retirement pending
        for id in &ids {
            match read_ecc(id) {
                Some(e) if e.uncorrected > 0 || e.pending => {
                    return Err(format!("not applied: {id} has uncorrected ECC errors or a page retirement pending; run RunV100 to check the cards"));
                }
                Some(_) => {}
                None => return Err(format!("not applied: cannot read the ECC counters of {id}")),
            }
        }
        let mut failed = 0;
        for id in &ids {
            let h = match nvml.handle(id) {
                Ok(h) => h,
                Err(e) => {
                    say(&format!("{id}: {e}"));
                    failed += 1;
                    continue;
                }
            };
            if cfg.power_w > 0 {
                match nvml.set_power(h, cfg.power_w) {
                    Ok(()) => say(&format!("{id}: power limit {} W", cfg.power_w)),
                    Err(e) => {
                        say(&format!("{id}: power limit not set: {e}"));
                        failed += 1;
                    }
                }
            }
            if cfg.core_mhz > 0 {
                match nvml.set_core(h, cfg.core_mhz) {
                    Ok(()) => say(&format!("{id}: core clock {} MHz", cfg.core_mhz)),
                    Err(e) => {
                        say(&format!("{id}: core clock not set: {e}"));
                        failed += 1;
                    }
                }
            }
        }
        if failed > 0 {
            Err(format!("{failed} setting(s) not applied"))
        } else {
            Ok(())
        }
    })();
    if let Err(e) = &ok {
        say(&e.to_string());
    }
    let debug = ui().debug.clone();
    let _ = std::fs::write(data_dir().join("apply-saved.txt"), format!("result={}\r\n\r\n{debug}", if ok.is_ok() { "ok" } else { "failed" }));
    if ok.is_ok() {
        0
    } else {
        2
    }
}

/// Sets the saved power limit on every V100 (daily runs).
fn apply_power(watts: u32, ids: &[String]) {
    let nvml = match crate::gpu::Nvml::load() {
        Ok(n) => n,
        Err(e) => {
            say(&format!("power limit not set: {e}"));
            return;
        }
    };
    for id in ids {
        match nvml.handle(id).and_then(|h| nvml.set_power(h, watts)) {
            Ok(()) => say(&format!("{id}: power limit {watts} W")),
            Err(e) => say(&format!("{id}: power limit not set (continuing): {e}")),
        }
    }
}

// ==========================================================================
// Window: controls, timers, drawing
// ==========================================================================

const ID_BENCH: i32 = 31;
const ID_OPT: i32 = 32;
const ID_TEMP: i32 = 33;
const ID_START: i32 = 34;
const ID_STOP: i32 = 35;
const ID_DEPTH: i32 = 36;
const ID_HBM: i32 = 37;
const ID_PROFILE: i32 = 38;
const ID_MPOWER: i32 = 39;
const ID_MCORE: i32 = 40;
const ID_MSAVE: i32 = 41;
const TIMER_ANIM: usize = 1;
const TIMER_COUNT: usize = 2;
const EN_SETFOCUS: u32 = 0x0100;
const EN_CHANGE: u32 = 0x0300;
const ES_NUMBER_: u32 = 0x2000;
const ES_CENTER_: u32 = 0x0001;

// Right column, at 96 dpi.
const LW: i32 = 660;
const RX: i32 = 680;
const RR: i32 = CHIP_X - 20;
const OPT_Y: i32 = 194;
const PROFILE_Y: i32 = OPT_Y + 96;
const TEMP_ROW_Y: i32 = OPT_Y + 130;
const TUBE_TOP: i32 = 424;
const TUBE_BOTTOM: i32 = 556;
const SCORE_Y: i32 = 610;
// Third column: the chip picture and the memory banks.
const CHIP_X: i32 = 1060;
const CHIP_R: i32 = CW - 20;

/// `make(class, text, style, x, y, w, h, id, font)` from create_children.
type MakeChild<'a> = &'a dyn Fn(&str, &str, u32, i32, i32, i32, i32, i32, usize) -> HWND;

fn create_lab_controls(make: MakeChild, g: &Gdi) {
    let button = BS_OWNERDRAW | WS_TABSTOP;
    make("BUTTON", "Benchmark before and after", button, RX, OPT_Y, RR - RX, 30, ID_BENCH, g.body);
    make("BUTTON", "Optimize for AI (finds the fastest safe settings)", button, RX, OPT_Y + 32, RR - RX, 30, ID_OPT, g.body);
    make("BUTTON", "", button, RX, OPT_Y + 64, RR - RX, 30, ID_DEPTH, g.body);
    for (id, x, value) in [(ID_TEMP, GPU_EDIT_X, DEFAULT_MAX_TEMP), (ID_HBM, HBM_EDIT_X, DEFAULT_MAX_MEM_TEMP)] {
        let edit = make("EDIT", &value.to_string(), WS_TABSTOP | ES_NUMBER_ | ES_CENTER_, x + 4, TEMP_ROW_Y + 5, 44, 22, id, g.bold);
        unsafe { SendMessageW(edit, EM_SETLIMITTEXT, 2, 0) };
    }
    make("BUTTON", "", button, RX, PROFILE_Y, RR - RX, 30, ID_PROFILE, g.body);
    make("BUTTON", "Start", button, RX, OPT_Y + 166, RR - RX, 34, ID_START, g.bold);
    make("BUTTON", "Stop", button, RX, BUTTON_Y, 120, 34, ID_STOP, g.bold);
    for (id, x, w) in [(ID_MPOWER, MAN_POWER_X, 52), (ID_MCORE, MAN_CORE_X, 60)] {
        let edit = make("EDIT", "", WS_TABSTOP | ES_NUMBER_ | ES_CENTER_, x + 4, BUTTON_Y + 6, w - 8, 22, id, g.bold);
        unsafe {
            SendMessageW(edit, EM_SETLIMITTEXT, 4, 0);
            ShowWindow(edit, SW_HIDE);
        }
    }
    let save = make("BUTTON", "Save", button, MAN_SAVE_X, BUTTON_Y, 96, 34, ID_MSAVE, g.bold);
    unsafe { ShowWindow(save, SW_HIDE) };
}

/// Left edges of the two temperature boxes.
const GPU_EDIT_X: i32 = RX + 92;
const HBM_EDIT_X: i32 = RX + 262;

fn lab_rect() -> RECT {
    rect(RX - 6, HEADER_H + 2, CW, BUTTON_Y - 6)
}

/// Shows or hides the lab's controls to match the state.
fn apply_lab_update(hwnd: HWND) {
    let (mode, sync, temp, sync_mem, mem_temp) = {
        let mut u = ui();
        let sync = std::mem::take(&mut u.lab.sync_temp);
        let sync_mem = std::mem::take(&mut u.lab.sync_mem);
        (u.lab.mode, sync, u.lab.max_temp, sync_mem, u.lab.max_mem_temp)
    };
    let options = mode == LabMode::Options;
    unsafe {
        for id in [ID_BENCH, ID_OPT, ID_DEPTH, ID_PROFILE, ID_TEMP, ID_HBM, ID_START] {
            ShowWindow(child(id), if options { SW_SHOW } else { SW_HIDE });
        }
        let running = matches!(mode, LabMode::Bench | LabMode::Optimize);
        ShowWindow(child(ID_STOP), if running { SW_SHOW } else { SW_HIDE });
        EnableWindow(child(ID_STOP), (!stop_requested()) as i32);
        if sync {
            let t = wide(&temp.to_string());
            SetWindowTextW(child(ID_TEMP), t.as_ptr());
        }
        if sync_mem {
            let t = wide(&mem_temp.to_string());
            SetWindowTextW(child(ID_HBM), t.as_ptr());
        }
        for id in [ID_BENCH, ID_OPT, ID_DEPTH, ID_PROFILE, ID_START, ID_STOP] {
            InvalidateRect(child(id), std::ptr::null(), 0);
        }
        apply_manual_update(hwnd);
        let r = lab_rect();
        InvalidateRect(hwnd, &r, 0);
    }
}

fn read_temp_edit(id: i32, default: u32) -> u32 {
    let mut buf = [0u16; 8];
    let n = unsafe { GetWindowTextW(child(id), buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize]).trim().parse().unwrap_or(default)
}

/// WM_COMMAND for the lab's controls. True if handled.
fn lab_command(hwnd: HWND, id: i32, code: u32) -> bool {
    match id {
        ID_BENCH | ID_OPT => {
            lab(|l| {
                match id {
                    ID_BENCH => l.bench = !l.bench,
                    _ => l.optimize = !l.optimize,
                }
                l.countdown = -1;
            });
            true
        }
        ID_DEPTH => {
            // the left third of the control lowers the depth, the rest raises it
            let lower = unsafe {
                let mut p = POINT { x: 0, y: 0 };
                let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                let h = child(ID_DEPTH);
                GetCursorPos(&mut p) != 0
                    && ScreenToClient(h, &mut p) != 0
                    && GetClientRect(h, &mut r) != 0
                    && (0..r.right / 3).contains(&p.x)
                    && (0..r.bottom).contains(&p.y)
            };
            // a click on the right, or Space/Enter, raises it; past 10 it
            // wraps to 1, so the keyboard reaches every depth
            lab(|l| {
                l.depth = if lower { l.depth.saturating_sub(1).max(1) } else if l.depth >= 10 { 1 } else { l.depth + 1 };
                l.countdown = -1;
            });
            unsafe { InvalidateRect(child(ID_DEPTH), std::ptr::null(), 0) };
            true
        }
        ID_PROFILE => {
            lab(|l| {
                l.profile = l.profile.next();
                l.countdown = -1;
            });
            true
        }
        ID_TEMP | ID_HBM => {
            if code == EN_SETFOCUS || code == EN_CHANGE {
                let touched = ui().lab.countdown >= 0 && code == EN_SETFOCUS;
                if touched {
                    lab(|l| l.countdown = -1);
                }
            }
            true
        }
        ID_START => {
            start_lab(hwnd);
            true
        }
        ID_MPOWER | ID_MCORE => true,
        ID_MSAVE => {
            manual_save_clicked();
            true
        }
        ID_STOP => {
            STOP.store(true, Ordering::Relaxed);
            say("Stop pressed: finishing the current step safely...");
            lab(|l| l.title = "Stopping...".into());
            true
        }
        _ => false,
    }
}

fn start_lab(hwnd: HWND) {
    let typed = read_temp_edit(ID_TEMP, DEFAULT_MAX_TEMP);
    let max_temp = typed.clamp(MIN_TEMP, MAX_TEMP);
    if max_temp != typed {
        say(&format!("Max GPU temperature {typed} °C is outside {MIN_TEMP}..{MAX_TEMP} °C; using {max_temp} °C"));
    }
    let typed = read_temp_edit(ID_HBM, DEFAULT_MAX_MEM_TEMP);
    let max_mem_temp = typed.clamp(MIN_TEMP, MAX_MEM_TEMP);
    if max_mem_temp != typed {
        say(&format!("Max HBM temperature {typed} °C is outside {MIN_TEMP}..{MAX_MEM_TEMP} °C; using {max_mem_temp} °C"));
    }
    unsafe { KillTimer(hwnd, TIMER_COUNT) };
    lab(|l| {
        if l.started {
            return;
        }
        l.max_temp = max_temp;
        l.max_mem_temp = max_mem_temp;
        l.started = true;
        l.limit[T_TEMP] = Some(max_temp as f64);
        l.limit[T_HBM] = Some(max_mem_temp as f64);
        l.mode = LabMode::Off;
        let limits = format!("max GPU {max_temp} °C, HBM {max_mem_temp} °C");
        l.note = match (l.bench, l.optimize) {
            (false, false) => "Benchmark and optimizer are off for this run.".into(),
            (true, false) => "Benchmark before and after: waiting for the setup steps.".into(),
            (false, true) => format!("Optimizer ({limits}): waiting for the setup steps."),
            (true, true) => format!("Benchmark and optimizer ({limits}): waiting for the setup steps."),
        };
    });
    let line = {
        let u = ui();
        format!(
            "options: benchmark {}, optimize {}, depth {}, profile {}, max GPU {} °C, max HBM {} °C",
            u.lab.bench,
            u.lab.optimize,
            u.lab.depth,
            u.lab.profile.key(),
            u.lab.max_temp,
            u.lab.max_mem_temp
        )
    };
    dbg(&line);
}

/// Timers: the start countdown (1 s) and the tube animation (33 ms).
fn lab_timer(hwnd: HWND, id: usize) {
    if id == TIMER_COUNT {
        let go = {
            let mut u = ui();
            if u.lab.mode != LabMode::Options || u.lab.started {
                true
            } else if ASKING.load(Ordering::Relaxed) {
                false // a question is open: wait for the answer
            } else if u.lab.countdown > 0 {
                u.lab.countdown -= 1;
                u.lab.countdown == 0
            } else {
                false
            }
        };
        if go {
            if ui().lab.mode == LabMode::Options {
                start_lab(hwnd);
            }
            unsafe { KillTimer(hwnd, TIMER_COUNT) };
        }
        unsafe { InvalidateRect(child(ID_START), std::ptr::null(), 0) };
        return;
    }
    let (targets, full, live) = {
        let u = ui();
        (u.lab.values, u.lab.full, matches!(u.lab.mode, LabMode::Bench | LabMode::Optimize))
    };
    let mut a = anim();
    let mut moving = live;
    for i in 0..TUBE_COUNT {
        let d = targets[i] - a.shown[i];
        if d.abs() > full[i] * 0.0005 {
            a.shown[i] += d * 0.12;
            moving = true;
        } else {
            a.shown[i] = targets[i];
        }
    }
    if moving {
        a.t += 0.033;
        drop(a);
        let r = lab_rect();
        unsafe { InvalidateRect(hwnd, &r, 0) };
    }
}

/// Owner-drawn lab buttons. False if `id` is not one of them.
fn draw_lab_button(item: &DRAWITEMSTRUCT, g: &Gdi) -> bool {
    let id = item.CtlID as i32;
    let (hdc, r) = (item.hDC, item.rcItem);
    let down = item.itemState & ODS_SELECTED != 0;
    match id {
        ID_DEPTH => {
            let (depth, profile, active) = {
                let u = ui();
                (tune::Depth::of(u.lab.depth), u.lab.profile, u.lab.optimize)
            };
            fill(hdc, r, rgb(PANEL));
            let face = if down { (34, 38, 46) } else { LOG_BG };
            rounded(hdc, r, s(8), rgb(face), rgb((70, 76, 88)));
            let pad = RECT { left: r.left + s(12), right: r.right - s(12), ..r };
            text(hdc, "‹ slower is finer", pad, g.small, rgb(GOLD), DT_SINGLELINE | DT_VCENTER | DT_LEFT);
            let kind = match depth.level {
                1..=3 => "fast",
                4..=7 => "finer",
                _ => "most in depth",
            };
            let label = format!("Depth {} of 10 · {kind} · about {} min", depth.level, depth.minutes(if no_helper() { 0 } else { 6 }, profile.per_watt()));
            text(hdc, &label, pad, g.bold, rgb(if active { TEXT } else { MUTED }), DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_END_ELLIPSIS);
            text(hdc, "›", pad, g.bold, rgb(GOLD), DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
            true
        }
        ID_BENCH | ID_OPT => {
            let on = {
                let u = ui();
                match id {
                    ID_BENCH => u.lab.bench,
                    _ => u.lab.optimize,
                }
            };
            fill(hdc, r, rgb(PANEL));
            let h = r.bottom - r.top;
            let (tw, th) = (s(40), s(22));
            let track = RECT { left: r.left + s(2), top: r.top + (h - th) / 2, right: r.left + s(2) + tw, bottom: r.top + (h + th) / 2 };
            let (face, edge) = if on { (GOLD, GOLD) } else { ((44, 49, 58), (70, 76, 88)) };
            rounded(hdc, track, th, rgb(face), rgb(edge));
            let d = th - s(6);
            let kx = if on { track.right - s(3) - d } else { track.left + s(3) };
            let knob = RECT { left: kx, top: track.top + s(3), right: kx + d, bottom: track.top + s(3) + d };
            let knob_c = if on { (24, 20, 14) } else { MUTED };
            rounded(hdc, knob, d, rgb(knob_c), rgb(knob_c));
            let mut buf = [0u16; 96];
            let n = unsafe { GetWindowTextW(item.hwndItem, buf.as_mut_ptr(), buf.len() as i32) };
            let label = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            let tr = RECT { left: track.right + s(12), top: r.top, right: r.right, bottom: r.bottom };
            text(hdc, &label, tr, if on { g.bold } else { g.body }, rgb(if on { TEXT } else { MUTED }),
                DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS);
            true
        }
        ID_PROFILE => {
            let (profile, active) = {
                let u = ui();
                (u.lab.profile, u.lab.optimize)
            };
            fill(hdc, r, rgb(PANEL));
            let face = if down { (34, 38, 46) } else { LOG_BG };
            rounded(hdc, r, s(8), rgb(face), rgb((70, 76, 88)));
            let pad = RECT { left: r.left + s(12), right: r.right - s(12), ..r };
            text(hdc, "Tune for", pad, g.body, rgb(MUTED), DT_SINGLELINE | DT_VCENTER | DT_LEFT);
            let mid = RECT { left: r.left + s(84), ..pad };
            text(hdc, profile.label(), mid, g.bold, rgb(if active { TEXT } else { MUTED }),
                DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS);
            text(hdc, "change ›", pad, g.small, rgb(GOLD), DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
            true
        }
        ID_MSAVE => {
            let saving = manual().saving;
            fill(hdc, r, rgb(BG));
            let face = if saving { (70, 64, 50) } else if down { (170, 140, 86) } else { GOLD };
            rounded(hdc, r, s(10), rgb(face), rgb(face));
            text(hdc, if saving { "Saving..." } else { "Save" }, r, g.bold, rgb((20, 18, 14)), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            true
        }
        ID_START => {
            let (n, any) = {
                let u = ui();
                (u.lab.countdown, u.lab.bench || u.lab.optimize)
            };
            let label = match (n > 0, any) {
                (true, _) => format!("Start in {n} s"),
                (false, true) => "Start".to_string(),
                (false, false) => "Start (setup only)".to_string(),
            };
            fill(hdc, r, rgb(PANEL));
            rounded(hdc, r, s(10), rgb(if down { (170, 140, 86) } else { GOLD }), rgb(GOLD));
            text(hdc, &label, r, g.bold, rgb((20, 18, 14)), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            if n > 0 {
                // the countdown: a dark line along the bottom that shrinks
                let w = (r.right - r.left - s(24)) * n / COUNTDOWN_S;
                let y = r.bottom - s(6);
                fill(hdc, RECT { left: r.left + s(12), top: y, right: r.left + s(12) + w, bottom: y + s(2) }, rgb((120, 98, 58)));
            }
            true
        }
        ID_STOP => {
            let disabled = item.itemState & ODS_DISABLED != 0;
            fill(hdc, r, rgb(BG));
            let (face, ink) = if disabled {
                (BUTTON, DIM)
            } else {
                (if down { (92, 38, 36) } else { (70, 30, 30) }, (255, 190, 186))
            };
            rounded(hdc, r, s(10), rgb(face), rgb(if disabled { BUTTON } else { RED }));
            let label = if disabled { "Stopping" } else { "Stop" };
            text(hdc, label, r, g.bold, rgb(ink), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            true
        }
        _ => false,
    }
}

fn tube_color(i: usize, value: f64, limit: Option<f64>) -> (u8, u8, u8) {
    match i {
        T_MEM => GOLD,
        T_TENSOR => TEAL,
        T_FP32 => BLUE,
        T_CORE => VIOLET,
        T_TEMP | T_HBM => {
            let max = limit.unwrap_or(if i == T_TEMP { DEFAULT_MAX_TEMP } else { DEFAULT_MAX_MEM_TEMP } as f64);
            if value >= max - 3.0 {
                RED
            } else if value >= max - 12.0 {
                AMBER
            } else {
                GREEN
            }
        }
        _ => (232, 128, 64),
    }
}

fn shade(c: (u8, u8, u8), k: f64) -> (u8, u8, u8) {
    let f = |x: u8| (x as f64 * k).clamp(0.0, 255.0) as u8;
    (f(c.0), f(c.1), f(c.2))
}

fn value_text(i: usize, v: f64) -> String {
    match i {
        T_TENSOR => format!("{v:.1}"),
        T_FP32 => format!("{v:.2}"),
        _ => format!("{v:.0}"),
    }
}

/// One glass tube with its liquid, bubbles, markers and number.
#[allow(clippy::too_many_arguments)]
fn draw_tube(hdc: HDC, g: &Gdi, i: usize, area: RECT, value: f64, measured: bool, l: &Lab, t: f64, live: bool) {
    let w = area.right - area.left;
    let full = l.full[i].max(1.0);
    rounded(hdc, area, w, rgb((20, 23, 28)), rgb((66, 72, 84)));
    let inner = RECT { left: area.left + s(3), top: area.top + s(3), right: area.right - s(3), bottom: area.bottom - s(3) };
    let ih = inner.bottom - inner.top;
    let iw = inner.right - inner.left;
    let frac = (value / full).clamp(0.0, 1.0);
    let level = inner.bottom - (ih as f64 * frac) as i32;
    let base = tube_color(i, value, l.limit[i]);
    unsafe {
        let rgn = CreateRoundRectRgn(inner.left, inner.top, inner.right + 1, inner.bottom + 1, iw, iw);
        SelectClipRgn(hdc, rgn);
        if frac > 0.002 {
            for x in inner.left..inner.right {
                let u = (x - inner.left) as f64 / iw.max(1) as f64;
                // a cylinder: dark edges, a bright band left of centre
                let k = 0.55 + 0.45 * (std::f64::consts::PI * u).sin() + 0.25 * (-((u - 0.32) * 9.0).powi(2)).exp();
                let wave = if live { ((t * 3.0 + x as f64 * 0.35 + i as f64).sin() * s(2) as f64) as i32 } else { 0 };
                let top = (level + wave).max(inner.top);
                fill(hdc, RECT { left: x, top, right: x + 1, bottom: inner.bottom }, rgb(shade(base, k)));
                fill(hdc, RECT { left: x, top, right: x + 1, bottom: top + s(2) }, rgb(shade(base, 1.45)));
            }
            let height = inner.bottom - level;
            if live && height > s(16) {
                let bubble = rgb(shade(base, 1.6));
                for k in 0..6 {
                    let speed = (14 + k * 9) as f64 * s(1) as f64;
                    let travel = (t * speed + (k * 53) as f64) % height as f64;
                    let y = inner.bottom - s(4) - travel as i32;
                    let x = inner.left + s(3) + ((k * 11 + i * 7) as i32 * s(1)) % (iw - s(8)).max(1);
                    let d = s(2) + (k as i32 % 3);
                    if y > level + s(3) {
                        let b = CreateSolidBrush(bubble);
                        let p = CreatePen(PS_SOLID, 1, bubble);
                        let (ob, op) = (SelectObject(hdc, b), SelectObject(hdc, p));
                        Ellipse(hdc, x, y, x + d, y + d);
                        SelectObject(hdc, ob);
                        SelectObject(hdc, op);
                        DeleteObject(b);
                        DeleteObject(p);
                    }
                }
            }
        }
        SelectClipRgn(hdc, std::ptr::null_mut());
        DeleteObject(rgn);
    }
    // glass highlight
    let hx = area.left + w * 22 / 100;
    fill(hdc, RECT { left: hx, top: area.top + w / 2, right: hx + s(2), bottom: area.bottom - w / 2 }, rgb((88, 96, 110)));

    let y_of = |v: f64| inner.bottom - (ih as f64 * (v / full).clamp(0.0, 1.0)) as i32;
    if let Some(limit) = l.limit[i].filter(|_| matches!(i, T_TEMP | T_HBM | T_POWER)) {
        let y = y_of(limit);
        let c = if i == T_POWER { AMBER } else { RED };
        let mut x = area.left - s(5);
        while x < area.right + s(5) {
            fill(hdc, RECT { left: x, top: y, right: x + s(4), bottom: y + s(2) }, rgb(c));
            x += s(7);
        }
    }
    if let Some(before) = l.before[i] {
        let y = y_of(before);
        fill(hdc, RECT { left: area.left - s(6), top: y - s(1), right: area.right + s(6), bottom: y + s(1) }, rgb(TEXT));
        fill(hdc, RECT { left: area.left - s(6), top: y - s(3), right: area.left - s(4), bottom: y + s(3) }, rgb(TEXT));
    }

    // the number, in the tube just under the surface
    let label = if measured { value_text(i, value) } else { "—".to_string() };
    // in the middle of the liquid, or just above it when the level is low
    let ty = if inner.bottom - level > s(40) { (level + inner.bottom) / 2 - s(9) } else { level - s(22) };
    let ty = ty.clamp(inner.top + s(6), inner.bottom - s(22));
    let tr = RECT { left: area.left - s(8), top: ty, right: area.right + s(8), bottom: ty + s(18) };
    let shadow = RECT { left: tr.left + 1, top: tr.top + 1, right: tr.right + 1, bottom: tr.bottom + 1 };
    text(hdc, &label, shadow, g.small, rgb((6, 7, 9)), DT_CENTER | DT_SINGLELINE);
    text(hdc, &label, tr, g.small, rgb(TEXT), DT_CENTER | DT_SINGLELINE);
}

fn paint_lab(hdc: HDC, g: &Gdi, u: &Ui) {
    let l = &u.lab;
    let (shown, t) = {
        let a = anim();
        (a.shown, a.t)
    };
    rounded(hdc, rect(RX - 6, HEADER_H + 10, RR + 6, BUTTON_Y - 10), s(14), rgb(PANEL), rgb((40, 44, 52)));
    text(hdc, "PERFORMANCE LAB", rect(RX + 6, HEADER_H + 20, RR, HEADER_H + 40), g.bold, rgb(GOLD), DT_SINGLELINE | DT_LEFT);
    let title = match l.mode {
        LabMode::Options => "All off by default. The optimizer starts at stock.".to_string(),
        _ if l.title.is_empty() => String::new(),
        _ => l.title.clone(),
    };
    text(hdc, &title, rect(RX + 6, HEADER_H + 40, RR, HEADER_H + 60), g.body, rgb(TEXT), DT_SINGLELINE | DT_LEFT | DT_END_ELLIPSIS);

    let live = matches!(l.mode, LabMode::Bench | LabMode::Optimize);
    match l.mode {
        LabMode::Options => {
            // the temperature limits (the edit boxes are child windows)
            let y = TEMP_ROW_Y;
            let ink = rgb(if l.optimize || l.bench { TEXT } else { MUTED });
            for (label, x) in [("Max GPU", GPU_EDIT_X), ("Max HBM", HBM_EDIT_X)] {
                text(hdc, label, rect(x - 90, y, x - 6, y + 32), g.body, ink, DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
                rounded(hdc, rect(x, y + 1, x + 52, y + 31), s(8), rgb(LOG_BG), rgb((70, 76, 88)));
                text(hdc, "°C", rect(x + 56, y, x + 84, y + 32), g.body, rgb(MUTED), DT_SINGLELINE | DT_VCENTER | DT_LEFT);
            }
        }
        _ => {
            let mut y = OPT_Y - 4;
            if l.mode == LabMode::Optimize || l.phase.is_some() {
                // phase pills
                let phases = [tune::Phase::Baseline, tune::Phase::Climb, tune::Phase::Memory, tune::Phase::Core, tune::Phase::Power, tune::Phase::Confirm, tune::Phase::Soak];
                let pw = (RR - RX - 6 * (phases.len() as i32 - 1)) / phases.len() as i32;
                let current = phases.iter().position(|p| Some(*p) == l.phase);
                for (k, p) in phases.iter().enumerate() {
                    let x = RX + k as i32 * (pw + 6);
                    let r = rect(x, y, x + pw, y + 24);
                    let (face, ink) = match current {
                        Some(c) if c == k => (GOLD, (20, 18, 14)),
                        Some(c) if k < c => ((52, 58, 46), (186, 200, 160)),
                        _ => ((34, 38, 46), MUTED),
                    };
                    rounded(hdc, r, s(12), rgb(face), rgb(face));
                    text(hdc, phase_name(*p), r, g.tiny, rgb(ink), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
                y += 34;
            }
            let lines: Vec<&str> = if l.lines.is_empty() || l.mode == LabMode::Off { vec![l.note.as_str()] } else { l.lines.iter().map(String::as_str).collect() };
            for line in lines.iter().take(4) {
                text(hdc, line, rect(RX + 6, y, RR, y + 40), g.body, rgb(MUTED), DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS);
                y += if line.len() > 52 { 38 } else { 21 };
            }
            if let Some((start, len)) = l.clock {
                let done = (start.elapsed().as_secs_f64() / len.as_secs_f64()).clamp(0.0, 1.0);
                let track = rect(RX + 6, TUBE_TOP - 28, RR - 60, TUBE_TOP - 22);
                rounded(hdc, track, s(6), rgb((38, 42, 50)), rgb((38, 42, 50)));
                let w = ((track.right - track.left) as f64 * done) as i32;
                if w > s(6) {
                    rounded(hdc, RECT { right: track.left + w, ..track }, s(6), rgb(GOLD), rgb(GOLD));
                }
                let left = len.as_secs().saturating_sub(start.elapsed().as_secs());
                text(hdc, &format!("{left} s"), rect(RR - 54, TUBE_TOP - 36, RR, TUBE_TOP - 14), g.tiny, rgb(MUTED), DT_SINGLELINE | DT_RIGHT);
            }
        }
    }

    // the tubes
    let slot = (RR - RX) / TUBE_COUNT as i32;
    let tw = 30;
    for i in 0..TUBE_COUNT {
        let x = RX + slot * i as i32 + (slot - tw) / 2;
        let area = rect(x, TUBE_TOP, x + tw, TUBE_BOTTOM);
        draw_tube(hdc, g, i, area, shown[i], l.measured[i], l, t, live);
        let (name, unit) = TUBES[i];
        let col = rect(RX + slot * i as i32 - 4, TUBE_BOTTOM + 4, RX + slot * (i as i32 + 1) + 4, TUBE_BOTTOM + 26);
        text(hdc, name, col, g.small, rgb(TEXT), DT_CENTER | DT_SINGLELINE);
        let col = RECT { top: col.top + s(21), bottom: col.bottom + s(16), ..col };
        text(hdc, unit, col, g.tiny, rgb(MUTED), DT_CENTER | DT_SINGLELINE);
    }

    // score and trial history
    fill(hdc, rect(RX + 6, SCORE_Y - 10, RR - 6, SCORE_Y - 9), rgb((44, 48, 56)));
    text(hdc, "AI SCORE", rect(RX + 6, SCORE_Y, RX + 130, SCORE_Y + 16), g.tiny, rgb(MUTED), DT_SINGLELINE | DT_LEFT);
    let (score, color) = match l.score {
        Some(v) => (format!("{v:.0}"), if v >= 100.5 { GREEN } else { TEXT }),
        None => ("—".to_string(), DIM),
    };
    text(hdc, &score, rect(RX + 4, SCORE_Y + 12, RX + 130, SCORE_Y + 56), g.title, rgb(color), DT_SINGLELINE | DT_LEFT);
    let label = if l.score_label.is_empty() { "stock = 100" } else { l.score_label.as_str() };
    text(hdc, label, rect(RX + 6, SCORE_Y + 52, RX + 140, SCORE_Y + 68), g.tiny, rgb(MUTED), DT_SINGLELINE | DT_LEFT);

    let chart = rect(RX + 140, SCORE_Y + 2, RR - 6, SCORE_Y + 62);
    if l.history.is_empty() {
        let hint = if l.mode == LabMode::Options { "Optimizer trials appear here" } else { "" };
        text(hdc, hint, chart, g.tiny, rgb(DIM), DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    } else {
        let top = l.history.iter().map(|h| h.0).fold(110.0, f64::max);
        let n = l.history.len().max(12) as i32;
        let bw = ((chart.right - chart.left) / n).max(s(4));
        for (k, (score, verdict, best)) in l.history.iter().enumerate() {
            let x = chart.left + k as i32 * bw;
            let hgt = ((chart.bottom - chart.top) as f64 * (score / top).clamp(0.05, 1.0)) as i32;
            let c = match verdict {
                tune::Verdict::Pass => GREEN,
                tune::Verdict::TooHot => AMBER,
                tune::Verdict::Errors | tune::Verdict::Unstable => RED,
                tune::Verdict::Stopped => DIM,
            };
            let bar = RECT { left: x + 1, top: chart.bottom - hgt, right: x + bw - s(2), bottom: chart.bottom };
            fill(hdc, bar, rgb(shade(c, 0.8)));
            if *best {
                fill(hdc, RECT { bottom: bar.top + s(3), ..bar }, rgb(GOLD));
            }
        }
        // 100 = stock
        let y = chart.bottom - ((chart.bottom - chart.top) as f64 * (100.0 / top)) as i32;
        fill(hdc, RECT { left: chart.left, top: y, right: chart.right, bottom: y + 1 }, rgb(MUTED));
    }
    paint_manual(hdc, g);
    paint_chip(hdc, g, l);
}

// ==========================================================================
// The chip picture: every temperature sensor, and the memory banks
// ==========================================================================

/// Heat colour for a reading against its limit: blue when cool, green,
/// amber near the limit, red at it.
fn heat(t: u32, limit: u32) -> (u8, u8, u8) {
    let f = ((t as f64 - 30.0) / (limit.max(40) as f64 - 30.0)).clamp(0.0, 1.0);
    let stops = [(0.0, (52, 120, 200)), (0.5, GREEN), (0.82, AMBER), (1.0, RED)];
    for w in stops.windows(2) {
        let ((a, ca), (b, cb)) = (w[0], w[1]);
        if f <= b {
            let k = ((f - a) / (b - a) * 1000.0) as i32;
            return mix(ca, cb, k, 1000);
        }
    }
    RED
}

fn temp_text(t: Option<u32>) -> String {
    t.map_or("—".into(), |t| format!("{t} °C"))
}

/// A thin dashed outline: a sensor that exists but is not reported.
fn dashed(hdc: HDC, r: RECT, color: u32) {
    let (dash, gap) = (s(3), s(3));
    let mut x = r.left;
    while x < r.right {
        let e = (x + dash).min(r.right);
        fill(hdc, RECT { left: x, top: r.top, right: e, bottom: r.top + 1 }, color);
        fill(hdc, RECT { left: x, top: r.bottom - 1, right: e, bottom: r.bottom }, color);
        x += dash + gap;
    }
    let mut y = r.top;
    while y < r.bottom {
        let e = (y + dash).min(r.bottom);
        fill(hdc, RECT { left: r.left, top: y, right: r.left + 1, bottom: e }, color);
        fill(hdc, RECT { left: r.right - 1, top: y, right: r.right, bottom: e }, color);
        y += dash + gap;
    }
}

fn paint_chip(hdc: HDC, g: &Gdi, l: &Lab) {
    let (x0, x1) = (CHIP_X, CHIP_R);
    rounded(hdc, rect(x0 - 6, HEADER_H + 10, x1 + 6, BUTTON_Y - 10), s(14), rgb(PANEL), rgb((40, 44, 52)));
    text(hdc, "SENSORS", rect(x0 + 6, HEADER_H + 20, x1, HEADER_H + 40), g.bold, rgb(GOLD), DT_SINGLELINE | DT_LEFT);
    let c = &l.chip;
    let who = if l.chip_card.is_empty() { "Tesla V100".to_string() } else { format!("Card {}", l.chip_card) };
    let src = if c.live { "live, every second" } else { "waiting for NVIDIA's driver" };
    text(hdc, &format!("{who} · {src}"), rect(x0 + 6, HEADER_H + 40, x1, HEADER_H + 58), g.tiny, rgb(MUTED),
        DT_SINGLELINE | DT_LEFT | DT_END_ELLIPSIS);

    // -- the package: GV100 in the middle, two HBM2 stacks on each side
    let gpu_limit = c.limits.gpu_max.map_or(l.max_temp, |m| m.min(l.max_temp));
    let hbm_limit = l.max_mem_temp;
    let pkg = rect(x0 + 4, 196, x1 - 4, 352);
    rounded(hdc, pkg, s(10), rgb((30, 44, 38)), rgb((58, 84, 70)));
    // solder-ball dots along the substrate edge
    let mut x = pkg.left + s(8);
    while x < pkg.right - s(8) {
        for y in [pkg.top + s(4), pkg.bottom - s(6)] {
            fill(hdc, RECT { left: x, top: y, right: x + s(2), bottom: y + s(2) }, rgb((88, 112, 98)));
        }
        x += s(7);
    }
    let (die_l, die_r) = (x0 + 72, x1 - 72);
    let (die_t, die_b) = (214, 334);
    let die = rect(die_l, die_t, die_r, die_b);
    let die_c = c.gpu.map_or((60, 66, 76), |t| heat(t, gpu_limit));
    rounded(hdc, die, s(4), rgb(shade(die_c, 0.55)), rgb(shade(die_c, 1.1)));
    // SM blocks: 6 GPCs of 7 TPCs, drawn as a grid
    let (cols, rows) = (7, 6);
    let cw = (die.right - die.left - s(12)) / cols;
    let ch = (die.bottom - die.top - s(12)) / rows;
    for r in 0..rows {
        for k in 0..cols {
            let bx = die.left + s(6) + k * cw;
            let by = die.top + s(6) + r * ch;
            fill(hdc, RECT { left: bx + 1, top: by + 1, right: bx + cw - 1, bottom: by + ch - 1 }, rgb(shade(die_c, 0.72)));
        }
    }
    let label = rect(die_l, die_t + 26, die_r, die_t + 56);
    let shadow = RECT { left: label.left + 1, top: label.top + 1, right: label.right + 1, bottom: label.bottom + 1 };
    let reading = temp_text(c.gpu);
    text(hdc, &reading, shadow, g.title, rgb((6, 7, 9)), DT_CENTER | DT_SINGLELINE);
    text(hdc, &reading, label, g.title, rgb(TEXT), DT_CENTER | DT_SINGLELINE);
    text(hdc, "GV100 die", rect(die_l, die_t + 64, die_r, die_t + 80), g.tiny, rgb(TEXT), DT_CENTER | DT_SINGLELINE);
    // the hotspot inside the die exists but is not reported: a dashed ring
    let hot = rect(die_l + 22, die_t + 88, die_r - 22, die_b - 8);
    dashed(hdc, hot, rgb(shade(TEXT, 0.6)));
    text(hdc, "hotspot: n/a", hot, g.tiny, rgb(shade(TEXT, 0.75)), DT_CENTER | DT_VCENTER | DT_SINGLELINE);

    let stack_c = c.hbm.map_or((60, 66, 76), |t| heat(t, hbm_limit));
    let stacks = [
        rect(x0 + 14, 214, x0 + 64, 270),
        rect(x0 + 14, 278, x0 + 64, 334),
        rect(x1 - 64, 214, x1 - 14, 270),
        rect(x1 - 64, 278, x1 - 14, 334),
    ];
    for (n, st) in stacks.iter().enumerate() {
        rounded(hdc, *st, s(3), rgb(shade(stack_c, 0.6)), rgb(shade(stack_c, 1.1)));
        // the stacked DRAM dies
        let h = st.bottom - st.top;
        for k in 1..8 {
            let y = st.top + h * k / 8;
            fill(hdc, RECT { left: st.left + s(3), top: y, right: st.right - s(3), bottom: y + 1 }, rgb(shade(stack_c, 0.42)));
        }
        let num = RECT { top: st.top + s(4), bottom: st.top + s(18), ..*st };
        text(hdc, &format!("HBM{}", n + 1), num, g.tiny, rgb(TEXT), DT_CENTER | DT_SINGLELINE);
        let v = RECT { top: st.top + s(20), bottom: st.bottom - s(4), ..*st };
        let t = c.hbm.map_or("—".into(), |t| format!("{t}°"));
        text(hdc, &t, v, g.bold, rgb(TEXT), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
    text(hdc, "All four stacks share one HBM reading", rect(x0, 356, x1, 372), g.tiny, rgb(MUTED), DT_CENTER | DT_SINGLELINE);

    // -- every sensor, read or not
    struct Row {
        name: &'static str,
        value: String,
        note: String,
        read: bool,
        color: (u8, u8, u8),
    }
    let limit = |name: &str, v: Option<u32>| v.map(|t| format!("{name} {t}"));
    let gpu_note = [
        c.gpu_peak.map(|t| format!("peak {t}")),
        limit("slowdown", c.limits.slowdown),
        limit("shutdown", c.limits.shutdown),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    let hbm_note = [c.hbm_peak.map(|t| format!("peak {t}")), limit("max", c.limits.mem_max)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    let rows = [
        Row {
            name: "GPU die",
            value: temp_text(c.gpu),
            note: if gpu_note.is_empty() { "NVML GPU sensor".into() } else { format!("{gpu_note} °C") },
            read: true,
            color: c.gpu.map_or(DIM, |t| heat(t, gpu_limit)),
        },
        Row {
            name: "HBM2 memory",
            value: temp_text(c.hbm),
            note: if hbm_note.is_empty() { "NVML memory sensor".into() } else { format!("{hbm_note} °C") },
            read: true,
            color: c.hbm.map_or(DIM, |t| heat(t, hbm_limit)),
        },
        Row { name: "Die hotspot", value: "n/a".into(), note: "on the chip, not reported for V100".into(), read: false, color: DIM },
        Row { name: "Each HBM2 stack", value: "n/a".into(), note: "one per stack, driver gives one value".into(), read: false, color: DIM },
        Row { name: "Power stages", value: "n/a".into(), note: "not reported by the card".into(), read: false, color: DIM },
    ];
    let mut y = 380;
    for r in rows {
        let dot = rect(x0 + 8, y + 5, x0 + 18, y + 15);
        if r.read {
            rounded(hdc, dot, s(10), rgb(r.color), rgb(r.color));
        } else {
            rounded(hdc, dot, s(10), rgb(PANEL), rgb(DIM));
        }
        let ink = if r.read { TEXT } else { MUTED };
        text(hdc, r.name, rect(x0 + 26, y, x1 - 60, y + 20), g.small, rgb(ink), DT_SINGLELINE | DT_LEFT | DT_VCENTER);
        text(hdc, &r.value, rect(x1 - 70, y, x1 - 4, y + 20), if r.read { g.bold } else { g.small }, rgb(ink),
            DT_SINGLELINE | DT_RIGHT | DT_VCENTER);
        text(hdc, &r.note, rect(x0 + 26, y + 18, x1 - 4, y + 34), g.tiny, rgb(if r.read { MUTED } else { DIM }),
            DT_SINGLELINE | DT_LEFT | DT_END_ELLIPSIS);
        y += 36;
    }

    // -- memory banks
    let y = 566;
    fill(hdc, rect(x0 + 6, y - 6, x1 - 6, y - 5), rgb((44, 48, 56)));
    let (title, note) = match &l.banks {
        Some(b) => ("MEMORY BANKS", format!("{:.0} MHz · {}", b.target_mhz, b.at)),
        None => ("MEMORY BANKS", "via the helper".to_string()),
    };
    text(hdc, title, rect(x0 + 6, y, x1, y + 16), g.tiny, rgb(MUTED), DT_SINGLELINE | DT_LEFT);
    text(hdc, &note, rect(x0 + 6, y, x1 - 4, y + 16), g.tiny, rgb(DIM), DT_SINGLELINE | DT_RIGHT);
    // 8 HBM PLLs with their measured clock
    let pw = (x1 - x0 - 12) / 4;
    for k in 0..8 {
        let bx = x0 + 6 + (k % 4) * pw;
        let by = y + 18 + (k / 4) * 22;
        let cell = rect(bx + 1, by, bx + pw - 2, by + 20);
        let mhz = l.banks.as_ref().and_then(|b| b.pll.get(k as usize).map(|m| (*m, b.target_mhz)));
        let (face, ink, v) = match mhz {
            Some((m, target)) if (m - target).abs() <= 1.0 => ((30, 66, 48), TEXT, format!("{m:.0}")),
            Some((m, _)) => ((86, 34, 32), TEXT, format!("{m:.0}")),
            None => ((34, 38, 46), DIM, "—".to_string()),
        };
        rounded(hdc, cell, s(5), rgb(face), rgb(face));
        text(hdc, &format!("PLL{k} {v}"), cell, g.tiny, rgb(ink), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
    // 16 memory partitions with their PLL lock bit
    let fw = (x1 - x0 - 12) / 8;
    for k in 0..16 {
        let bx = x0 + 6 + (k % 8) * fw;
        let by = y + 64 + (k / 8) * 20;
        let cell = rect(bx + 1, by, bx + fw - 2, by + 18);
        let lock = l.banks.as_ref().and_then(|b| b.locks.get(k as usize).copied().flatten());
        let (face, ink) = match lock {
            Some(true) => ((30, 66, 48), TEXT),
            Some(false) => ((86, 34, 32), TEXT),
            None => ((34, 38, 46), DIM),
        };
        rounded(hdc, cell, s(4), rgb(face), rgb(face));
        text(hdc, &format!("FB{k}"), cell, g.tiny, rgb(ink), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
}

/// Preview states for the lab: "lab" (options), "bench", "optimize", "result".
fn demo_lab(mode: &str, u: &mut Ui) {
    let l = &mut u.lab;
    let set = |l: &mut Lab, v: [f64; TUBE_COUNT]| {
        l.values = v;
        l.measured = [true; TUBE_COUNT];
        anim().shown = v;
    };
    l.limit[T_TEMP] = Some(83.0);
    l.limit[T_HBM] = Some(85.0);
    l.limit[T_POWER] = Some(250.0);
    // sample sensors and banks so every preview shows the chip picture
    let (gpu, hbm, target, plls) = match mode {
        "optimize" => (76, 74, 1053.0, [1053.0, 1053.0, 1053.0, 1053.0, 1053.0, 1053.0, 1053.0, 1053.0]),
        "result" => (52, 50, 1053.0, [1053.0; 8]),
        "bench" => (61, 58, 877.5, [877.5; 8]),
        _ => (41, 38, 877.5, [877.5; 8]),
    };
    l.chip = Chip {
        live: true,
        gpu: Some(gpu),
        hbm: Some(hbm),
        gpu_peak: Some(gpu.max(66)),
        hbm_peak: Some(hbm.max(63)),
        limits: crate::gpu::TempLimits { shutdown: Some(90), slowdown: Some(87), mem_max: Some(95), gpu_max: Some(83) },
    };
    l.chip_card = "31:00.0".into();
    l.banks = Some(Banks {
        card: "31:00.0".into(),
        cards: 1,
        target_mhz: target,
        pll: plls.to_vec(),
        locks: vec![Some(true); 16],
        at: "14:02:31".into(),
        others: Vec::new(),
    });
    match mode {
        "bench" => {
            l.mode = LabMode::Bench;
            l.title = "Benchmark: before (stock)".into();
            l.lines = vec![
                "Memory: device-to-device copies (HBM2 bandwidth)".into(),
                "Tensor: FP16 matrix multiply on the tensor cores".into(),
                "FP32: fused multiply-add on every core".into(),
            ];
            set(l, [742.0, 91.3, 0.0, 1230.0, 61.0, 58.0, 214.0]);
            l.measured[T_FP32] = false;
            anim().t = 1.3;
        }
        "optimize" => {
            l.mode = LabMode::Optimize;
            l.title = "Optimizing: trial 6".into();
            l.phase = Some(tune::Phase::Core);
            l.lines = vec![
                "Memory 1053.0 MHz  ·  NDIV 78".into(),
                "Core 1290 MHz  ·  power limit 250 W".into(),
                "AI load: memory test over most of the HBM2 + tensor math, every word checked, 25 s".into(),
            ];
            l.clock = Some((Instant::now() - Duration::from_secs(11), Duration::from_secs(25)));
            l.before = [Some(742.0), Some(91.3), None, Some(1230.0), Some(66.0), Some(63.0), Some(221.0)];
            set(l, [889.0, 95.8, 13.9, 1290.0, 76.0, 74.0, 238.0]);
            l.score = Some(111.0);
            l.score_label = "best, % of stock".into();
            use tune::Verdict::*;
            l.history = vec![(100.0, Pass, true), (104.0, Pass, true), (107.5, Pass, true), (109.0, Pass, true),
                (111.0, Pass, true), (0.0, Errors, false), (110.2, Pass, false)];
            anim().t = 2.1;
        }
        "result" => {
            l.mode = LabMode::Done;
            l.title = "Done: AI score 114".into();
            l.note = "Saved: memory 1053.0 MHz, core 1290 MHz, 250 W. Before/after is in the log.".into();
            l.before = [Some(742.0), Some(91.3), Some(13.4), Some(1230.0), Some(66.0), Some(63.0), Some(221.0)];
            set(l, [889.0, 96.4, 14.1, 1290.0, 78.0, 75.0, 243.0]);
            l.score = Some(114.0);
            l.score_label = "after vs before".into();
        }
        _ => {
            l.mode = LabMode::Options;
            l.bench = true;
            l.countdown = 7;
        }
    }
}

// ==========================================================================
// Manual power limit and core clock: typed in the bottom bar, Save applies
// them now, writes RunV100.cfg and sets the startup task, so they stay
// ==========================================================================

/// Left edges in the bottom bar (96 dpi): power box, core box, Save.
const MAN_POWER_X: i32 = 506;
const MAN_CORE_X: i32 = 640;
const MAN_SAVE_X: i32 = 760;
/// Where the note after Save starts.
const MAN_NOTE_X: i32 = 866;

struct Manual {
    /// The card's limits were read: the panel can show.
    ready: bool,
    /// The panel is on screen (it shows whenever RunV100 is not busy).
    shown: bool,
    power_min: u32,
    power_max: u32,
    power_default: u32,
    core_default: u32,
    cores: Vec<u32>,
    /// Values for the boxes, put there by the window thread.
    fill: Option<(String, String)>,
    saving: bool,
    /// One line to the right of Save: the range, or the last save's result.
    note: String,
    /// The last save failed: the note shows in red.
    failed: bool,
}

/// The window is a preview picture: no card is read.
static PREVIEW: AtomicBool = AtomicBool::new(false);

static MANUAL: Mutex<Manual> = Mutex::new(Manual {
    ready: false,
    shown: false,
    power_min: 0,
    power_max: 0,
    power_default: 0,
    core_default: 0,
    cores: Vec::new(),
    fill: None,
    saving: false,
    note: String::new(),
    failed: false,
});

fn manual() -> std::sync::MutexGuard<'static, Manual> {
    MANUAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// For the window previews: a panel with typical V100 PCIe values.
fn manual_demo() {
    let mut m = manual();
    m.ready = true;
    m.shown = true;
    (m.power_min, m.power_max, m.power_default, m.core_default) = (100, 250, 250, 1230);
    m.cores = vec![1230, 1290, 1380];
    m.fill = Some(("200".into(), "1290".into()));
    m.note = "100–250 W, 135–1530 MHz · stock 250 W, 1230 MHz".into();
}

/// Reads the card's limits and what is set now (or saved) into the boxes.
fn manual_read() {
    std::thread::spawn(|| {
        if manual_load().is_ok() {
            refresh();
        }
    });
}

fn manual_load() -> Result<(), String> {
    {
        let nvml = crate::gpu::Nvml::load()?;
        let id = find_v100s().into_iter().next().ok_or("no Tesla V100 found")?;
        let h = nvml.handle(&id)?;
        let (lo, hi, def, cur) = nvml.power_limits(h).ok_or("NVML cannot read the power limits")?;
        let (core_def, cores) = nvml.core_clocks(h).unwrap_or((0, Vec::new()));
        let saved = Config::load().ok();
        let power = saved.as_ref().map_or(0, |c| c.power_w);
        let core = saved.as_ref().map_or(0, |c| c.core_mhz);
        // what the card runs at now; the saved value when the card cannot say
        let power_box = if cur > 0 { cur } else if power > 0 { power } else { def };
        let core_box = nvml.core_now(h).unwrap_or(if core > 0 { core } else { core_def });
        let listed = cores.iter().copied().filter(|c| (CORE_MIN_MHZ..=CORE_MAX_MHZ).contains(c));
        let core_range = match (listed.clone().min(), listed.max()) {
            (Some(a), Some(b)) => format!(", {a}–{b} MHz"),
            _ => String::new(),
        };
        {
            let mut m = manual();
            m.ready = true;
            (m.power_min, m.power_max, m.power_default, m.core_default) = (lo, hi, def, core_def);
            m.cores = cores;
            m.fill = Some((power_box.to_string(), if core_box > 0 { core_box.to_string() } else { String::new() }));
            if !m.failed && !m.note.starts_with("Saved") {
                m.note = format!("{lo}–{hi} W{core_range} · stock {def} W, {core_def} MHz");
            }
        }
    }
    Ok(())
}

/// `RunV100 --set <W|stock> <MHz|stock> [file]`: what Save does in the
/// window: applies the power limit and core clock now, saves them to
/// RunV100.cfg and sets the startup task. The result goes to `file`
/// (default set.txt in the data folder). Exit 0 on success.
fn set_cli(args: &[String]) -> i32 {
    let value = |i: usize| {
        let v = args.get(i).map(|a| a.trim().to_ascii_lowercase()).unwrap_or_default();
        if v == "stock" { String::new() } else { v }
    };
    let path = args.get(2).cloned().unwrap_or_else(|| data_dir().join("set.txt").display().to_string());
    let result = if args.len() < 2 {
        Err("usage: RunV100 --set <watts|stock> <core MHz|stock> [file]".to_string())
    } else {
        manual_load().and_then(|()| manual_save(&value(0), &value(1)))
    };
    let debug = ui().debug.clone();
    let (text, code) = match result {
        Ok(note) => (format!("result=saved\r\nnote={note}\r\n"), 0),
        Err(e) => (format!("result=none\r\nerror={e}\r\n"), 2),
    };
    let _ = std::fs::write(&path, format!("{text}\r\n{debug}"));
    code
}

/// Shows the panel whenever RunV100 is not busy, and fills the boxes.
fn apply_manual_update(hwnd: HWND) {
    // a preview picture always shows the panel
    let busy = ui().busy && !PREVIEW.load(Ordering::Relaxed);
    let (show, fill, newly, saving) = {
        let mut m = manual();
        let show = !busy && m.ready;
        // each time the panel comes back (a run finished) it reads the card again
        let newly = !busy && !m.shown;
        m.shown = !busy;
        (show, m.fill.take(), newly, m.saving)
    };
    if newly && !PREVIEW.load(Ordering::Relaxed) {
        manual_read();
    }
    unsafe {
        for id in [ID_MPOWER, ID_MCORE, ID_MSAVE] {
            ShowWindow(child(id), if show { SW_SHOW } else { SW_HIDE });
            EnableWindow(child(id), (!saving) as i32);
        }
        if let Some((power, core)) = fill {
            let (p, c) = (wide(&power), wide(&core));
            SetWindowTextW(child(ID_MPOWER), p.as_ptr());
            SetWindowTextW(child(ID_MCORE), c.as_ptr());
        }
        InvalidateRect(child(ID_MSAVE), std::ptr::null(), 0);
        let r = RECT { left: s(MAN_POWER_X - 70), top: s(BUTTON_Y - 2), right: s(CW - 140), bottom: s(BUTTON_Y + 38) };
        InvalidateRect(hwnd, &r, 0);
    }
}

/// The labels around the boxes and the note.
fn paint_manual(hdc: HDC, g: &Gdi) {
    let (ready, note, failed) = {
        let m = manual();
        (m.ready && m.shown, m.note.clone(), m.failed)
    };
    if !ready {
        return;
    }
    let y = BUTTON_Y;
    text(hdc, "Power", rect(MAN_POWER_X - 64, y, MAN_POWER_X - 6, y + 34), g.body, rgb(TEXT), DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
    rounded(hdc, rect(MAN_POWER_X, y + 2, MAN_POWER_X + 52, y + 32), s(8), rgb(LOG_BG), rgb((70, 76, 88)));
    text(hdc, "W", rect(MAN_POWER_X + 56, y, MAN_POWER_X + 76, y + 34), g.body, rgb(MUTED), DT_SINGLELINE | DT_VCENTER | DT_LEFT);
    text(hdc, "Core", rect(MAN_CORE_X - 50, y, MAN_CORE_X - 6, y + 34), g.body, rgb(TEXT), DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
    rounded(hdc, rect(MAN_CORE_X, y + 2, MAN_CORE_X + 60, y + 32), s(8), rgb(LOG_BG), rgb((70, 76, 88)));
    text(hdc, "MHz", rect(MAN_CORE_X + 64, y, MAN_CORE_X + 104, y + 34), g.body, rgb(MUTED), DT_SINGLELINE | DT_VCENTER | DT_LEFT);
    text(hdc, &note, rect(MAN_NOTE_X, y, CW - 140, y + 34), g.small, rgb(if failed { RED } else { MUTED }),
        DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS);
}

fn read_edit(id: i32) -> String {
    let mut buf = [0u16; 16];
    let n = unsafe { GetWindowTextW(child(id), buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize]).trim().to_string()
}

fn manual_save_clicked() {
    if ui().busy || manual().saving {
        return;
    }
    let (power, core) = (read_edit(ID_MPOWER), read_edit(ID_MCORE));
    {
        let mut m = manual();
        m.saving = true;
        m.failed = false;
        m.note = "Saving...".into();
    }
    refresh();
    std::thread::spawn(move || {
        let result = manual_save(&power, &core);
        {
            let mut m = manual();
            m.saving = false;
            match &result {
                Ok(note) => m.note = note.clone(),
                Err(e) => {
                    m.failed = true;
                    m.note = format!("Not saved: {e}");
                }
            }
        }
        match result {
            Ok(note) => say(&note),
            Err(e) => say(&format!("Power/core not saved: {e}")),
        }
        manual_read();
    });
}

/// What a typed value means: (power W, core MHz), 0 = stock. Errors are
/// shown to the user as they are.
fn manual_values(power: &str, core: &str, m: &Manual) -> Result<(u32, u32, Option<u32>), String> {
    let number = |t: &str, what: &str| -> Result<u32, String> {
        if t.is_empty() {
            Ok(0)
        } else {
            t.parse::<u32>().map_err(|_| format!("{what} '{t}' is not a number"))
        }
    };
    let mut watts = number(power, "power")?;
    if watts != 0 && !(m.power_min..=m.power_max).contains(&watts) {
        return Err(format!("the power limit must be {}–{} W, not {watts} W", m.power_min, m.power_max));
    }
    if watts == m.power_default {
        watts = 0;
    }
    let typed = number(core, "core clock")?;
    let (mut mhz, mut snapped) = (0, None);
    if typed != 0 {
        // NVIDIA accepts only the clocks the card lists: the nearest one
        let near = m.cores.iter().copied().min_by_key(|c| c.abs_diff(typed)).ok_or("the card did not list its core clocks")?;
        if !(CORE_MIN_MHZ..=CORE_MAX_MHZ).contains(&near) {
            return Err(format!("{near} MHz is outside {CORE_MIN_MHZ}–{CORE_MAX_MHZ} MHz"));
        }
        if near != typed {
            snapped = Some(near);
        }
        mhz = if near == m.core_default { 0 } else { near };
    }
    Ok((watts, mhz, snapped))
}

/// Applies the values on every V100 now, saves them to RunV100.cfg and sets
/// (or, at stock, removes) the startup task. Returns the line to show.
fn manual_save(power: &str, core: &str) -> Result<String, String> {
    let (watts, mhz, snapped, def_w) = {
        let m = manual();
        let (w, c, snapped) = manual_values(power, core, &m)?;
        (w, c, snapped, m.power_default)
    };
    if let Some(near) = snapped {
        say(&format!("The card does not support a core clock of {core} MHz; the nearest it supports is {near} MHz."));
    }
    let nvml = crate::gpu::Nvml::load()?;
    let ids = find_v100s();
    if ids.is_empty() {
        return Err("no Tesla V100 found".into());
    }
    // no change on a card with uncorrected errors (a page retirement
    // pending after corrected errors is the driver's normal protection and
    // takes effect at the next reboot: power and core clock may still change)
    for id in &ids {
        match read_ecc(id) {
            Some(e) if e.uncorrected > 0 => {
                return Err(format!("{id} has uncorrected ECC errors this boot; reboot first"));
            }
            Some(_) => {}
            None => return Err(format!("cannot read the ECC counters of {id}")),
        }
    }
    for id in &ids {
        let h = nvml.handle(id)?;
        nvml.set_power(h, if watts > 0 { watts } else { def_w })?;
        if mhz > 0 {
            nvml.set_core(h, mhz)?;
        } else {
            nvml.reset_core(h)?;
        }
    }
    let shown = |v: u32, unit: &str| if v > 0 { format!("{v} {unit}") } else { "stock".to_string() };
    say(&format!("Set on {} card(s): power limit {}, core clock {}", ids.len(), shown(watts, "W"), shown(mhz, "MHz")));
    let mut cfg = Config::load()?;
    cfg.power_w = watts;
    cfg.core_mhz = mhz;
    let path = cfg.save().map_err(|e| format!("cannot write RunV100.cfg: {e}"))?;
    say(&format!("Saved to {path}"));
    let startup = if watts > 0 || mhz > 0 {
        set_autostart(Some(&cfg.text(" (applied at every startup by RunV100 --apply-saved)")))
    } else {
        set_autostart(None)
    };
    let when = match &startup {
        Ok(t) => {
            say(&format!("Startup: {t}"));
            if watts > 0 || mhz > 0 { "now and at every startup" } else { "nothing is applied at startup" }
        }
        Err(e) => {
            say(&format!("Startup task not changed: {e}"));
            "now; the startup task could not be set (see the log)"
        }
    };
    let note = format!("Saved: {} · {when}", knobs_text(watts, mhz));
    if startup.is_ok() {
        if let Some(why) = tripped() {
            return Ok(format!("{note}. The startup task skips while the watchdog trip flag is set ({why})."));
        }
    }
    Ok(note)
}
