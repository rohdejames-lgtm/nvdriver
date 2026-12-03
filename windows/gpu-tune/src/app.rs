//! What both the window and the command line do: find the cards, tune them
//! one after another, apply a saved run.

use std::sync::atomic::Ordering;

use crate::bench::{Cuda, Device};
use crate::model::{Sample, Settings, Volt};
use crate::mvolt::{self, Mvolt};
use crate::nvml::{Gpu, Info, Nvml};
use crate::rig::{apply_settings, same_bus, HwRig, Shared};
use crate::store::{self, Run};
use crate::tune::{self, Config};

pub struct Card {
    pub gpu: Gpu,
    pub info: Info,
    /// The CUDA device for the same card (none when CUDA cannot see it).
    pub dev: Option<Device>,
}

pub struct Machine {
    pub nv: Nvml,
    pub cuda: Result<Cuda, String>,
    pub cards: Vec<Card>,
    pub driver: String,
}

impl Machine {
    pub fn scan() -> Result<Machine, String> {
        let nv = Nvml::load()?;
        let cuda = Cuda::load();
        let devices = cuda.as_ref().ok().and_then(|c| c.devices().ok()).unwrap_or_default();
        let mut cards = Vec::new();
        for i in 0..nv.count() {
            match nv.info(i) {
                Ok((gpu, info)) => {
                    let dev = devices.iter().find(|d| same_bus(&d.bus_id, &info.bus_id)).cloned();
                    cards.push(Card { gpu, info, dev });
                }
                Err(e) => eprintln!("GPU {i}: {e}"),
            }
        }
        let driver = nv.driver_version();
        Ok(Machine { nv, cuda, cards, driver })
    }

    /// Why a card cannot be tuned, if it cannot.
    pub fn blocker(&self, c: &Card) -> Option<String> {
        if let Err(e) = &self.cuda {
            return Some(format!("CUDA is not available: {e}"));
        }
        if c.dev.is_none() {
            return Some("CUDA does not list this card".into());
        }
        let caps = &c.info.caps;
        if caps.core_range.is_none() && caps.mem_range.is_none() && caps.power_max_w <= caps.power_default_w + 1.0 && !caps.can_lock_clocks {
            return Some("the driver exposes no tuning control for this card".into());
        }
        None
    }

    pub fn find(&self, key: &str) -> Option<&Card> {
        if let Ok(i) = key.parse::<usize>() {
            return self.cards.iter().find(|c| c.info.index as usize == i);
        }
        self.cards.iter().find(|c| same_bus(&c.info.bus_id, key) || c.info.uuid == key)
    }
}

/// One line per control, for the card list and `--probe`.
pub fn capability_text(c: &Card) -> String {
    let k = &c.info.caps;
    let rng = |r: Option<(i32, i32)>| r.map(|(a, b)| format!("{a}..{b}")).unwrap_or_else(|| "not available".into());
    format!(
        "power limit {:.0}-{:.0} W (default {:.0}); core offset {}; memory offset {}; clock cap {}; tensor cores {}",
        k.power_min_w,
        k.power_max_w,
        k.power_default_w,
        rng(k.core_range),
        rng(k.mem_range),
        if k.can_lock_clocks { "yes" } else { "no" },
        if k.has_tensor { "yes" } else { "no" }
    )
}

/// Whether and how to use mVolt+ for the voltage controls.
#[derive(Clone, Debug, Default)]
pub struct VoltOpts {
    pub use_volt: bool,
    pub allow_overvolt: bool,
    pub path: Option<std::path::PathBuf>,
}

impl VoltOpts {
    pub fn from_prefs(p: &store::Prefs) -> VoltOpts {
        VoltOpts {
            use_volt: p.use_volt,
            allow_overvolt: p.allow_overvolt,
            path: (!p.mvolt_path.is_empty()).then(|| p.mvolt_path.clone().into()),
        }
    }
}

/// Opens one card in mVolt+ (it must be installed, and the card name unique).
pub fn open_mvolt(m: &Machine, card: &Card, path: Option<&std::path::Path>, allow_overvolt: bool) -> Result<Mvolt, String> {
    let exe = mvolt::find_exe(path).ok_or("mVolt+.exe was not found (install mVolt+ and set its path)")?;
    let same = m.cards.iter().filter(|c| c.info.name == card.info.name).count();
    Mvolt::open(&exe, &card.info.name, same, allow_overvolt)
}

/// Tunes the given cards one after another. Each finished run is saved.
pub fn tune_cards(m: &Machine, which: &[usize], cfg: &Config, volt: &VoltOpts, shared: &Shared) -> Vec<Run> {
    let mut runs = Vec::new();
    let Ok(cuda) = &m.cuda else {
        shared.say("CUDA is not available, nothing to tune.");
        return runs;
    };
    for (n, &i) in which.iter().enumerate() {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        let Some(card) = m.cards.get(i) else { continue };
        let Some(dev) = card.dev.clone() else { continue };
        shared.say(&format!("=== Card {} of {}: {} ({}) ===", n + 1, which.len(), card.info.name, card.info.bus_id));
        shared.say("The screen may flicker or freeze for a moment while a card under test drives a display.");
        for e in m.nv.reset(card.gpu, &card.info.caps) {
            shared.say(&format!("  note: {e}"));
        }
        let mut rig = HwRig::new(&m.nv, cuda, dev, card.gpu, card.info.caps.clone(), shared);
        let mut cfg = *cfg;
        cfg.allow_overvolt = cfg.allow_overvolt && volt.allow_overvolt;
        if volt.use_volt {
            match open_mvolt(m, card, volt.path.as_deref(), cfg.allow_overvolt) {
                Ok(mv) => match mv.restore() {
                    Ok(()) => {
                        shared.say(&format!("Voltage tuning through mVolt+ ({}): core limits {:.0}-{:.0} mV, up to {} mV lower{}.",
                            mv.exe.display(), mv.base.nvvdd_min_mv, mv.base.nvvdd_max_mv, mv.caps.core_floor_mv,
                            if cfg.allow_overvolt { ", voltage boost allowed" } else { ", voltage can only go down" }));
                        rig = rig.with_mvolt(mv);
                    }
                    Err(e) => shared.say(&format!("  voltage tuning skipped: {e}. Run GpuTune as administrator.")),
                },
                Err(e) => shared.say(&format!("  voltage tuning skipped: {e}")),
            }
        }
        let out = tune::run(&mut rig, &cfg);
        drop(rig);
        let run = Run {
            when: store::now(),
            gpu: card.info.name.clone(),
            bus_id: card.info.bus_id.clone(),
            uuid: card.info.uuid.clone(),
            goal: cfg.goal,
            workload: cfg.workload,
            depth: cfg.depth,
            settings: out.settings,
            speed_gain: out.speed_gain,
            efficiency_gain: out.efficiency_gain,
            base_bandwidth: out.baseline.bandwidth_gbs,
            base_tensor: out.baseline.tensor_tflops,
            base_power: out.baseline.power_w,
            final_bandwidth: out.last.bandwidth_gbs,
            final_tensor: out.last.tensor_tflops,
            final_power: out.last.power_w,
            finished: out.finished,
            notes: out.notes.join(" "),
        };
        if out.baseline.verified {
            match store::save_run(&store::data_dir(), &run) {
                Ok(p) => shared.say(&format!("Saved: {}", p.display())),
                Err(e) => shared.say(&format!("Could not save the run: {e}")),
            }
            shared.say(&summary(&run, &out.baseline, &out.last));
            runs.push(run);
        }
    }
    runs
}

pub fn summary(run: &Run, base: &Sample, last: &Sample) -> String {
    format!(
        "Result for {}: {}\n  bandwidth {:.0} -> {:.0} GB/s, tensor {:.1} -> {:.1} TFLOPS, power {:.0} -> {:.0} W\n  speed x{:.3}, per watt x{:.3}{}",
        run.gpu,
        store::describe(&run.settings),
        base.bandwidth_gbs,
        last.bandwidth_gbs,
        base.tensor_tflops,
        last.tensor_tflops,
        base.power_w,
        last.power_w,
        run.speed_gain,
        run.efficiency_gain,
        if run.finished { "" } else { "  (run was not completed)" }
    )
}

/// Applies saved settings to the card they were made for.
pub fn apply_run(m: &Machine, run: &Run) -> Result<String, String> {
    let card = m
        .cards
        .iter()
        .find(|c| (!run.uuid.is_empty() && c.info.uuid == run.uuid) || same_bus(&c.info.bus_id, &run.bus_id))
        .ok_or_else(|| format!("{} ({}) is not in this PC any more", run.gpu, run.bus_id))?;
    apply_settings(&m.nv, card.gpu, &card.info.caps, &run.settings)?;
    let mut note = String::new();
    if run.settings.volt != Volt::default() {
        let prefs = store::Prefs::load(&store::data_dir());
        let path = (!prefs.mvolt_path.is_empty()).then(|| std::path::PathBuf::from(&prefs.mvolt_path));
        let r = open_mvolt(m, card, path.as_deref(), run.settings.volt.boost_pct > 0).and_then(|mv| mv.apply(&run.settings.volt));
        if let Err(e) = r {
            note = format!(" (voltage NOT applied: {e})");
        }
    }
    Ok(format!("{}: {}{}", card.info.name, store::describe(&run.settings), note))
}

/// Settings from `--apply-last`: the newest saved run for every card.
pub fn apply_last(m: &Machine) -> Vec<String> {
    let runs = store::list_runs(&store::data_dir());
    let mut lines = Vec::new();
    for c in &m.cards {
        match store::latest_for(&runs, &c.info.uuid, &c.info.bus_id) {
            Some(r) if r.finished || r.settings != Settings::default() => match apply_run(m, &r) {
                Ok(s) => lines.push(format!("applied  {s}")),
                Err(e) => lines.push(format!("failed   {}: {e}", c.info.name)),
            },
            _ => lines.push(format!("skipped  {}: no saved run", c.info.name)),
        }
    }
    lines
}

/// Puts the voltage controls of a card back to mVolt+'s stock values (all offsets 0).
pub fn reset_volt(m: &Machine, card: &Card, path: Option<&std::path::Path>) -> Result<(), String> {
    open_mvolt(m, card, path, false)?.reset_stock()
}
