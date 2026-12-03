//! The real card behind the optimizer, plus the shared state the worker thread
//! and the window use to talk to each other.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use crate::bench::{Cuda, Device, Reading, Session};
use crate::model::{Caps, Sample, Settings};
use crate::mvolt::Mvolt;
use crate::nvml::{Gpu, Nvml};
use crate::store;
use crate::tune::Rig;

/// State shared between the worker thread and the window / console.
#[derive(Default)]
pub struct Shared {
    pub log: Mutex<Vec<String>>,
    pub stop: AtomicBool,
    pub done_secs: AtomicU64,
    pub total_secs: AtomicU64,
    pub live: Mutex<String>,
    pub echo: bool,
}

impl Shared {
    pub fn say(&self, m: &str) {
        if self.echo {
            println!("{m}");
        }
        self.log.lock().unwrap().push(m.to_string());
    }
    pub fn set_progress(&self, done: f64, total: f64) {
        self.done_secs.store(done.to_bits(), Ordering::Relaxed);
        self.total_secs.store(total.to_bits(), Ordering::Relaxed);
    }
    pub fn progress(&self) -> f64 {
        let (d, t) = (f64::from_bits(self.done_secs.load(Ordering::Relaxed)), f64::from_bits(self.total_secs.load(Ordering::Relaxed)));
        if t > 0.0 { (d / t).clamp(0.0, 1.0) } else { 0.0 }
    }
}

/// "0000:01:00.0" and "00000000:01:00.0" name the same card.
pub fn same_bus(a: &str, b: &str) -> bool {
    let tail = |s: &str| {
        let s = s.to_ascii_lowercase();
        s[s.len().saturating_sub(7)..].to_string()
    };
    !a.is_empty() && tail(a) == tail(b)
}

pub struct HwRig<'a> {
    pub nv: &'a Nvml,
    pub cuda: &'a Cuda,
    pub dev: Device,
    pub gpu: Gpu,
    pub caps: Caps,
    pub shared: &'a Shared,
    session: Option<Session<'a>>,
    applied: Option<Settings>,
    label: String,
    /// Voltage side, when the user switched it on and mVolt+ answered.
    mvolt: Option<Mvolt>,
}

impl<'a> HwRig<'a> {
    pub fn new(nv: &'a Nvml, cuda: &'a Cuda, dev: Device, gpu: Gpu, caps: Caps, shared: &'a Shared) -> Self {
        let label = format!("{} ({})", dev.name, dev.bus_id);
        HwRig { nv, cuda, dev, gpu, caps, shared, session: None, applied: None, label, mvolt: None }
    }

    /// Adds the voltage controls; the optimizer sees them in `caps`.
    pub fn with_mvolt(mut self, mv: Mvolt) -> Self {
        self.caps.volt = Some(mv.caps);
        self.mvolt = Some(mv);
        self
    }
}

/// Applies a full settings set to one card.
pub fn apply_settings(nv: &Nvml, gpu: Gpu, caps: &Caps, s: &Settings) -> Result<(), String> {
    let mut errs: Vec<String> = Vec::new();
    let power = if s.power_w > 0.0 { s.power_w } else { caps.power_default_w };
    if power > 0.0 {
        let power = power.clamp(caps.power_min_w.min(power), caps.power_max_w.max(caps.power_default_w));
        errs.extend(nv.set_power_limit_w(gpu, power).err());
    }
    if caps.core_range.is_some() {
        errs.extend(nv.set_core_offset(gpu, s.core_offset).err());
    } else if s.core_offset != 0 {
        errs.push("core offset not supported".into());
    }
    if caps.mem_range.is_some() {
        errs.extend(nv.set_mem_offset(gpu, s.mem_offset).err());
    } else if s.mem_offset != 0 {
        errs.push("memory offset not supported".into());
    }
    if caps.can_lock_clocks {
        errs.extend(nv.set_clock_cap(gpu, (s.clock_cap_mhz > 0).then_some(s.clock_cap_mhz)).err());
    }
    if errs.is_empty() { Ok(()) } else { Err(errs.join("; ")) }
}

impl Rig for HwRig<'_> {
    fn caps(&self) -> Caps {
        self.caps.clone()
    }

    fn apply(&mut self, s: &Settings) -> Result<(), String> {
        if self.applied == Some(*s) {
            return Ok(());
        }
        // if this trial takes the driver down, the next start knows which one it was
        store::journal_start(&store::data_dir(), &format!("{} {}", self.label, store::describe(s)));
        let mut r = apply_settings(self.nv, self.gpu, &self.caps, s);
        if r.is_ok() {
            if let Some(mv) = &self.mvolt {
                if self.applied.map(|a| a.volt) != Some(s.volt) {
                    r = mv.apply(&s.volt);
                }
            }
        }
        if r.is_ok() {
            self.applied = Some(*s);
        }
        r
    }

    fn measure(&mut self, secs: f64, tensor_share: f64) -> Sample {
        if self.session.is_none() {
            match Session::new(self.cuda, &self.dev) {
                Ok(s) => self.session = Some(s),
                Err(e) => return Sample { problem: format!("CUDA could not start: {e}"), ..Sample::default() },
            }
        }
        let (nv, gpu, shared) = (self.nv, self.gpu, self.shared);
        let mut sampler = || {
            let r = Reading { power_w: nv.power_w(gpu), temp_c: nv.temperature(gpu), clock_mhz: nv.clock_mhz(gpu, 0) as f64 };
            *shared.live.lock().unwrap() =
                format!(
                    "{:.0} MHz core, {:.0} MHz memory, {:.0} W, {:.0} C {}",
                    r.clock_mhz,
                    nv.clock_mhz(gpu, 2),
                    r.power_w,
                    r.temp_c,
                    match crate::nvml::throttle_text(nv.throttle(gpu) & !1) {
                        t if t.is_empty() => String::new(),
                        t => format!("(limited by: {t})"),
                    }
                );
            r
        };
        let r = self.session.as_mut().unwrap().run(secs, tensor_share, &self.shared.stop, &mut sampler);
        let out = match r {
            Ok(s) => s,
            Err(e) => {
                // the CUDA context may be gone (driver reset): start a new one next time
                self.session = None;
                Sample { problem: e, ..Sample::default() }
            }
        };
        store::journal_clear(&store::data_dir());
        out
    }

    fn say(&mut self, msg: &str) {
        self.shared.say(msg);
    }

    fn progress(&mut self, done: f64, total: f64) {
        self.shared.set_progress(done, total);
    }

    fn stopped(&self) -> bool {
        self.shared.stop.load(Ordering::Relaxed)
    }
}
