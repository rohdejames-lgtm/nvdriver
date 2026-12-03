//! NVML (nvml.dll, shipped with the driver), loaded at run time. Every call
//! that may be missing on an older driver is optional; a refusal is reported,
//! never assumed.
//!
//! NVIDIA does not expose a voltage setting on GeForce cards. What it does
//! expose, and what overclocking tools use, is: the power limit, a
//! voltage/frequency-curve offset for the core and for the memory (shifting
//! the curve is how voltage is tuned), and a clock ceiling/floor.

use std::ffi::{c_char, c_void};

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::model::Caps;

type Ptr = *mut c_void;
type Fn1<A> = unsafe extern "C" fn(Ptr, A) -> i32;

fn opt<T: Copy>(lib: *mut c_void, name: &str) -> Option<T> {
    let c = format!("{name}\0");
    let f = unsafe { GetProcAddress(lib, c.as_ptr()) }?;
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of_val(&f));
    // SAFETY: T is the documented C signature of `name`.
    Some(unsafe { std::mem::transmute_copy(&f) })
}

#[repr(C)]
#[derive(Default)]
struct PciInfo {
    legacy: [c_char; 16],
    domain: u32,
    bus: u32,
    device: u32,
    pci_device_id: u32,
    subsystem: u32,
    bus_id: [c_char; 32],
}

#[repr(C)]
#[derive(Default)]
struct MemInfo {
    total: u64,
    free: u64,
    used: u64,
}

fn text(buf: &[c_char]) -> String {
    let b: Vec<u8> = buf.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&b).into_owned()
}

/// nvmlClockOffset_t
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ClockOffset {
    version: u32,
    kind: u32,
    pstate: u32,
    offset: i32,
    min: i32,
    max: i32,
}

const CLOCK_OFFSET_V1: u32 = (std::mem::size_of::<ClockOffset>() as u32) | (1 << 24);

pub struct Nvml {
    get_clk_off: Option<Fn1<*mut ClockOffset>>,
    set_clk_off: Option<Fn1<*mut ClockOffset>>,
    shutdown: unsafe extern "C" fn() -> i32,
    count: unsafe extern "C" fn(*mut u32) -> i32,
    by_index: unsafe extern "C" fn(u32, *mut Ptr) -> i32,
    name: unsafe extern "C" fn(Ptr, *mut c_char, u32) -> i32,
    pci: unsafe extern "C" fn(Ptr, *mut PciInfo) -> i32,
    uuid: Option<unsafe extern "C" fn(Ptr, *mut c_char, u32) -> i32>,
    mem_info: Option<Fn1<*mut MemInfo>>,
    temp: unsafe extern "C" fn(Ptr, u32, *mut u32) -> i32,
    power: unsafe extern "C" fn(Ptr, *mut u32) -> i32,
    clock: unsafe extern "C" fn(Ptr, u32, *mut u32) -> i32,
    max_clock: Option<unsafe extern "C" fn(Ptr, u32, *mut u32) -> i32>,
    constraints: Option<unsafe extern "C" fn(Ptr, *mut u32, *mut u32) -> i32>,
    power_default: Option<Fn1<*mut u32>>,
    power_limit: Option<Fn1<*mut u32>>,
    set_power_limit: Option<Fn1<u32>>,
    get_gpc: Option<Fn1<*mut i32>>,
    set_gpc: Option<Fn1<i32>>,
    gpc_range: Option<unsafe extern "C" fn(Ptr, *mut i32, *mut i32) -> i32>,
    get_mem: Option<Fn1<*mut i32>>,
    set_mem: Option<Fn1<i32>>,
    mem_range: Option<unsafe extern "C" fn(Ptr, *mut i32, *mut i32) -> i32>,
    lock_gpu: Option<unsafe extern "C" fn(Ptr, u32, u32) -> i32>,
    reset_gpu: Option<unsafe extern "C" fn(Ptr) -> i32>,
    cc: Option<unsafe extern "C" fn(Ptr, *mut i32, *mut i32) -> i32>,
    throttle: Option<Fn1<*mut u64>>,
    driver_version: Option<unsafe extern "C" fn(*mut c_char, u32) -> i32>,
    error_string: Option<unsafe extern "C" fn(i32) -> *const c_char>,
}

/// One GPU as NVML sees it.
#[derive(Clone, Copy)]
pub struct Gpu(pub Ptr);
// SAFETY: an NVML device handle is an opaque pointer valid for the process.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

#[derive(Clone, Debug, Default)]
pub struct Info {
    pub index: u32,
    pub name: String,
    pub bus_id: String,
    pub uuid: String,
    pub vram_mb: u64,
    pub cc: (u32, u32),
    pub caps: Caps,
    pub power_w: f64,
    pub core_offset: Option<i32>,
    pub mem_offset: Option<i32>,
    pub power_limit_w: f64,
    pub temp_c: f64,
    pub clock_mhz: u32,
    pub mem_clock_mhz: u32,
}

impl Nvml {
    pub fn load() -> Result<Nvml, String> {
        let candidates = ["nvml.dll", "C:\\Program Files\\NVIDIA Corporation\\NVSMI\\nvml.dll"];
        let lib = candidates
            .iter()
            .find_map(|n| {
                let w: Vec<u16> = n.encode_utf16().chain(Some(0)).collect();
                let h = unsafe { LoadLibraryW(w.as_ptr()) };
                (!h.is_null()).then_some(h)
            })
            .ok_or("nvml.dll not found: is NVIDIA's driver installed?")?;
        macro_rules! need {
            ($n:literal) => {
                opt(lib, $n).ok_or(concat!($n, " is missing from the NVIDIA driver"))?
            };
        }
        let init: unsafe extern "C" fn() -> i32 = opt(lib, "nvmlInit_v2").ok_or("nvmlInit_v2 is missing")?;
        let nv = Nvml {
            shutdown: need!("nvmlShutdown"),
            count: need!("nvmlDeviceGetCount_v2"),
            by_index: need!("nvmlDeviceGetHandleByIndex_v2"),
            name: need!("nvmlDeviceGetName"),
            pci: need!("nvmlDeviceGetPciInfo_v3"),
            uuid: opt(lib, "nvmlDeviceGetUUID"),
            mem_info: opt(lib, "nvmlDeviceGetMemoryInfo"),
            temp: need!("nvmlDeviceGetTemperature"),
            power: need!("nvmlDeviceGetPowerUsage"),
            clock: need!("nvmlDeviceGetClockInfo"),
            max_clock: opt(lib, "nvmlDeviceGetMaxClockInfo"),
            constraints: opt(lib, "nvmlDeviceGetPowerManagementLimitConstraints"),
            power_default: opt(lib, "nvmlDeviceGetPowerManagementDefaultLimit"),
            power_limit: opt(lib, "nvmlDeviceGetPowerManagementLimit"),
            set_power_limit: opt(lib, "nvmlDeviceSetPowerManagementLimit"),
            get_clk_off: opt(lib, "nvmlDeviceGetClockOffsets"),
            set_clk_off: opt(lib, "nvmlDeviceSetClockOffsets"),
            get_gpc: opt(lib, "nvmlDeviceGetGpcClkVfOffset"),
            set_gpc: opt(lib, "nvmlDeviceSetGpcClkVfOffset"),
            gpc_range: opt(lib, "nvmlDeviceGetGpcClkMinMaxVfOffset"),
            get_mem: opt(lib, "nvmlDeviceGetMemClkVfOffset"),
            set_mem: opt(lib, "nvmlDeviceSetMemClkVfOffset"),
            mem_range: opt(lib, "nvmlDeviceGetMemClkMinMaxVfOffset"),
            lock_gpu: opt(lib, "nvmlDeviceSetGpuLockedClocks"),
            reset_gpu: opt(lib, "nvmlDeviceResetGpuLockedClocks"),
            cc: opt(lib, "nvmlDeviceGetCudaComputeCapability"),
            throttle: opt(lib, "nvmlDeviceGetCurrentClocksThrottleReasons"),
            driver_version: opt(lib, "nvmlSystemGetDriverVersion"),
            error_string: opt(lib, "nvmlErrorString"),
        };
        let r = unsafe { init() };
        nv.check(r, "nvmlInit")?;
        Ok(nv)
    }

    pub fn check(&self, code: i32, what: &str) -> Result<(), String> {
        if code == 0 {
            return Ok(());
        }
        let msg = match (code, self.error_string) {
            (_, Some(f)) => {
                let p = unsafe { f(code) };
                if p.is_null() {
                    String::new()
                } else {
                    text(unsafe { std::slice::from_raw_parts(p, 96) })
                }
            }
            _ => String::new(),
        };
        let hint = match code {
            3 => " (not supported on this card or driver)",
            4 => " (needs Administrator)",
            _ => "",
        };
        Err(format!("{what}: NVML error {code} {msg}{hint}"))
    }

    pub fn driver_version(&self) -> String {
        let Some(f) = self.driver_version else { return String::new() };
        let mut b = [0 as c_char; 80];
        if unsafe { f(b.as_mut_ptr(), 80) } == 0 {
            text(&b)
        } else {
            String::new()
        }
    }

    pub fn count(&self) -> u32 {
        let mut n = 0;
        unsafe { (self.count)(&mut n) };
        n
    }

    pub fn gpu(&self, index: u32) -> Result<Gpu, String> {
        let mut h = std::ptr::null_mut();
        self.check(unsafe { (self.by_index)(index, &mut h) }, "nvmlDeviceGetHandleByIndex")?;
        Ok(Gpu(h))
    }

    pub fn temperature(&self, g: Gpu) -> f64 {
        let mut v = 0;
        if unsafe { (self.temp)(g.0, 0, &mut v) } == 0 { v as f64 } else { 0.0 }
    }

    pub fn power_w(&self, g: Gpu) -> f64 {
        let mut v = 0;
        if unsafe { (self.power)(g.0, &mut v) } == 0 { v as f64 / 1000.0 } else { 0.0 }
    }

    /// 0 = graphics, 2 = memory.
    pub fn clock_mhz(&self, g: Gpu, kind: u32) -> u32 {
        let mut v = 0;
        if unsafe { (self.clock)(g.0, kind, &mut v) } == 0 { v } else { 0 }
    }

    pub fn throttle(&self, g: Gpu) -> u64 {
        let (Some(f), mut v) = (self.throttle, 0u64) else { return 0 };
        if unsafe { f(g.0, &mut v) } == 0 { v } else { 0 }
    }

    /// The newer clock-offset API (driver 555+): clock type 0 = graphics, 2 = memory, P0.
    fn new_offset(&self, g: Gpu, kind: u32) -> Option<(i32, (i32, i32))> {
        let f = self.get_clk_off?;
        let mut c = ClockOffset { version: CLOCK_OFFSET_V1, kind, ..ClockOffset::default() };
        (unsafe { f(g.0, &mut c) } == 0).then_some((c.offset, (c.min, c.max)))
    }

    fn set_new_offset(&self, g: Gpu, kind: u32, v: i32) -> Result<(), String> {
        let f = self.set_clk_off.ok_or("offsets are not available on this driver")?;
        let mut c = ClockOffset { version: CLOCK_OFFSET_V1, kind, offset: v, ..ClockOffset::default() };
        self.check(unsafe { f(g.0, &mut c) }, "set clock offset")
    }

    pub fn core_offset(&self, g: Gpu) -> Option<i32> {
        let mut v = 0;
        if let Some(f) = self.get_gpc {
            if unsafe { f(g.0, &mut v) } == 0 {
                return Some(v);
            }
        }
        self.new_offset(g, 0).map(|x| x.0)
    }

    pub fn mem_offset(&self, g: Gpu) -> Option<i32> {
        let mut v = 0;
        if let Some(f) = self.get_mem {
            if unsafe { f(g.0, &mut v) } == 0 {
                return Some(v);
            }
        }
        self.new_offset(g, 2).map(|x| x.0)
    }

    /// Why offsets are or are not available, for `--probe`.
    pub fn offset_diagnostics(&self, g: Gpu) -> Vec<String> {
        let mut out = Vec::new();
        let sym = |present: bool| if present { "present" } else { "missing" };
        for (name, get, set, range, kind) in [
            ("core", self.get_gpc, self.set_gpc, self.gpc_range, 0u32),
            ("memory", self.get_mem, self.set_mem, self.mem_range, 2u32),
        ] {
            out.push(format!("{name}: legacy Get {} / Set {} / MinMax {}", sym(get.is_some()), sym(set.is_some()), sym(range.is_some())));
            if let Some(f) = get {
                let mut v = 0;
                out.push(format!("  legacy Get returns {}", unsafe { f(g.0, &mut v) }));
            }
            if let Some(f) = range {
                let (mut lo, mut hi) = (0, 0);
                let r = unsafe { f(g.0, &mut lo, &mut hi) };
                out.push(format!("  legacy MinMax returns {r}: {lo}..{hi}"));
            }
            out.push(format!("  new API Get {} / Set {}", sym(self.get_clk_off.is_some()), sym(self.set_clk_off.is_some())));
            if let Some(f) = self.get_clk_off {
                let mut c = ClockOffset { version: CLOCK_OFFSET_V1, kind, ..ClockOffset::default() };
                let r = unsafe { f(g.0, &mut c) };
                out.push(format!("  new API Get returns {r}: offset {} range {}..{}", c.offset, c.min, c.max));
            }
        }
        out
    }

    pub fn power_limit_w(&self, g: Gpu) -> f64 {
        let mut v = 0;
        match self.power_limit {
            Some(f) if unsafe { f(g.0, &mut v) } == 0 => v as f64 / 1000.0,
            _ => 0.0,
        }
    }

    pub fn set_power_limit_w(&self, g: Gpu, watts: f64) -> Result<(), String> {
        let f = self.set_power_limit.ok_or("setting the power limit is not available")?;
        self.check(unsafe { f(g.0, (watts * 1000.0).round() as u32) }, "set power limit")
    }

    pub fn set_core_offset(&self, g: Gpu, v: i32) -> Result<(), String> {
        if let Some(f) = self.set_gpc {
            if unsafe { f(g.0, v) } == 0 {
                return Ok(());
            }
        }
        self.set_new_offset(g, 0, v)
    }

    pub fn set_mem_offset(&self, g: Gpu, v: i32) -> Result<(), String> {
        if let Some(f) = self.set_mem {
            if unsafe { f(g.0, v) } == 0 {
                return Ok(());
            }
        }
        self.set_new_offset(g, 2, v)
    }

    /// Caps the graphics clock (min..max MHz); `None` removes the lock.
    pub fn set_clock_cap(&self, g: Gpu, cap: Option<u32>) -> Result<(), String> {
        match cap {
            Some(max) => {
                let f = self.lock_gpu.ok_or("clock locking is not available")?;
                self.check(unsafe { f(g.0, 210, max.max(210)) }, "lock clocks")
            }
            None => {
                let f = self.reset_gpu.ok_or("clock locking is not available")?;
                self.check(unsafe { f(g.0) }, "reset clock lock")
            }
        }
    }

    /// Puts power, offsets and the clock lock back to stock; reports what failed.
    pub fn reset(&self, g: Gpu, caps: &Caps) -> Vec<String> {
        let mut errs = Vec::new();
        if caps.core_range.is_some() {
            errs.extend(self.set_core_offset(g, 0).err());
        }
        if caps.mem_range.is_some() {
            errs.extend(self.set_mem_offset(g, 0).err());
        }
        if caps.can_lock_clocks {
            errs.extend(self.set_clock_cap(g, None).err());
        }
        if caps.power_default_w > 0.0 {
            errs.extend(self.set_power_limit_w(g, caps.power_default_w).err());
        }
        errs
    }

    /// What this card lets us change, found by asking (never by model name).
    pub fn caps(&self, g: Gpu, cc: (u32, u32)) -> Caps {
        let mut c = Caps { has_tensor: cc.0 >= 7, ..Caps::default() };
        if let Some(f) = self.constraints {
            let (mut lo, mut hi) = (0, 0);
            if unsafe { f(g.0, &mut lo, &mut hi) } == 0 {
                c.power_min_w = lo as f64 / 1000.0;
                c.power_max_w = hi as f64 / 1000.0;
            }
        }
        if let Some(f) = self.power_default {
            let mut v = 0;
            if unsafe { f(g.0, &mut v) } == 0 {
                c.power_default_w = v as f64 / 1000.0;
            }
        }
        if self.set_power_limit.is_none() || c.power_max_w <= 0.0 {
            c.power_max_w = c.power_default_w;
        }
        let range = |f: Option<unsafe extern "C" fn(Ptr, *mut i32, *mut i32) -> i32>| {
            let f = f?;
            let (mut lo, mut hi) = (0, 0);
            (unsafe { f(g.0, &mut lo, &mut hi) } == 0 && hi > lo).then_some((lo, hi))
        };
        c.core_range = range(self.gpc_range).or_else(|| self.new_offset(g, 0).map(|x| x.1).filter(|r| r.1 > r.0));
        c.mem_range = range(self.mem_range).or_else(|| self.new_offset(g, 2).map(|x| x.1).filter(|r| r.1 > r.0));
        c.can_lock_clocks = self.lock_gpu.is_some() && self.reset_gpu.is_some();
        if let Some(f) = self.max_clock {
            let mut v = 0;
            if unsafe { f(g.0, 0, &mut v) } == 0 {
                c.max_clock_mhz = v;
            }
        }
        c
    }

    pub fn info(&self, index: u32) -> Result<(Gpu, Info), String> {
        let g = self.gpu(index)?;
        let mut name = [0 as c_char; 96];
        self.check(unsafe { (self.name)(g.0, name.as_mut_ptr(), 96) }, "get name")?;
        let mut pci = PciInfo::default();
        self.check(unsafe { (self.pci)(g.0, &mut pci) }, "get PCI info")?;
        let mut uuid = String::new();
        if let Some(f) = self.uuid {
            let mut b = [0 as c_char; 96];
            if unsafe { f(g.0, b.as_mut_ptr(), 96) } == 0 {
                uuid = text(&b);
            }
        }
        let mut mem = MemInfo::default();
        if let Some(f) = self.mem_info {
            unsafe { f(g.0, &mut mem) };
        }
        let cc = match self.cc {
            Some(f) => {
                let (mut a, mut b) = (0, 0);
                if unsafe { f(g.0, &mut a, &mut b) } == 0 { (a as u32, b as u32) } else { (0, 0) }
            }
            None => (0, 0),
        };
        let info = Info {
            index,
            name: text(&name),
            bus_id: text(&pci.bus_id),
            uuid,
            vram_mb: mem.total / (1 << 20),
            cc,
            caps: self.caps(g, cc),
            power_w: self.power_w(g),
            core_offset: self.core_offset(g),
            mem_offset: self.mem_offset(g),
            power_limit_w: self.power_limit_w(g),
            temp_c: self.temperature(g),
            clock_mhz: self.clock_mhz(g, 0),
            mem_clock_mhz: self.clock_mhz(g, 2),
        };
        Ok((g, info))
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        unsafe { (self.shutdown)() };
    }
}

pub fn throttle_text(bits: u64) -> String {
    let names = [
        (0x1u64, "idle"),
        (0x4, "software power cap"),
        (0x8, "hardware slowdown"),
        (0x20, "software thermal"),
        (0x40, "hardware thermal"),
        (0x80, "hardware power brake"),
    ];
    let v: Vec<&str> = names.iter().filter(|(b, _)| bits & b != 0).map(|(_, n)| *n).collect();
    v.join(", ")
}
