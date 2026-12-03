//! The voltage side, through mVolt+'s documented command line
//! (`mVolt+.exe --status`, `--nvvdd-offsets`, ...). GpuTune does not talk to
//! the private NVAPI interface itself and does not ship mVolt+: the user
//! installs it and GpuTune only runs it.
//!
//! Safety rules enforced here, whatever the optimizer asks for:
//! * every value is clamped to a range derived from what `--status` reports;
//! * core/fabric voltage can only be *lowered* (offsets <= 0); the only way up
//!   is the voltage-boost option, and only when overvoltage was switched on;
//! * `--xoc` (the extended voltage ceiling) is never passed;
//! * the values read before the first change are the baseline that
//!   `restore` writes back.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::model::{Volt, VoltCaps};

// ---------------------------------------------------------------- minimal JSON

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn parse(text: &str) -> Option<Json> {
        let b = text.as_bytes();
        let mut i = 0;
        let v = value(b, &mut i)?;
        skip(b, &mut i);
        (i == b.len()).then_some(v)
    }
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(o) => o.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn num(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn arr(&self) -> &[Json] {
        match self {
            Json::Arr(a) => a,
            _ => &[],
        }
    }
    /// `get` chained over several keys.
    pub fn path(&self, keys: &[&str]) -> Option<&Json> {
        keys.iter().try_fold(self, |j, k| j.get(k))
    }
}

fn skip(b: &[u8], i: &mut usize) {
    while *i < b.len() && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn value(b: &[u8], i: &mut usize) -> Option<Json> {
    skip(b, i);
    match *b.get(*i)? {
        b'{' => {
            *i += 1;
            let mut o = Vec::new();
            skip(b, i);
            if b.get(*i) == Some(&b'}') {
                *i += 1;
                return Some(Json::Obj(o));
            }
            loop {
                skip(b, i);
                let k = string(b, i)?;
                skip(b, i);
                if b.get(*i) != Some(&b':') {
                    return None;
                }
                *i += 1;
                o.push((k, value(b, i)?));
                skip(b, i);
                match b.get(*i)? {
                    b',' => *i += 1,
                    b'}' => {
                        *i += 1;
                        return Some(Json::Obj(o));
                    }
                    _ => return None,
                }
            }
        }
        b'[' => {
            *i += 1;
            let mut a = Vec::new();
            skip(b, i);
            if b.get(*i) == Some(&b']') {
                *i += 1;
                return Some(Json::Arr(a));
            }
            loop {
                a.push(value(b, i)?);
                skip(b, i);
                match b.get(*i)? {
                    b',' => *i += 1,
                    b']' => {
                        *i += 1;
                        return Some(Json::Arr(a));
                    }
                    _ => return None,
                }
            }
        }
        b'"' => string(b, i).map(Json::Str),
        b't' if b[*i..].starts_with(b"true") => {
            *i += 4;
            Some(Json::Bool(true))
        }
        b'f' if b[*i..].starts_with(b"false") => {
            *i += 5;
            Some(Json::Bool(false))
        }
        b'n' if b[*i..].starts_with(b"null") => {
            *i += 4;
            Some(Json::Null)
        }
        _ => {
            let s = *i;
            while *i < b.len() && matches!(b[*i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                *i += 1;
            }
            std::str::from_utf8(&b[s..*i]).ok()?.parse().ok().map(Json::Num)
        }
    }
}

fn string(b: &[u8], i: &mut usize) -> Option<String> {
    if b.get(*i) != Some(&b'"') {
        return None;
    }
    *i += 1;
    let mut out = Vec::new();
    while *i < b.len() {
        match b[*i] {
            b'"' => {
                *i += 1;
                return String::from_utf8(out).ok();
            }
            b'\\' => {
                *i += 1;
                let c = *b.get(*i)?;
                out.push(match c {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    b'u' => {
                        // keep it simple: skip the 4 hex digits, status text is ASCII
                        *i += 4;
                        b'?'
                    }
                    c => c,
                });
                *i += 1;
            }
            c => {
                out.push(c);
                *i += 1;
            }
        }
    }
    None
}

// ---------------------------------------------------------------- status

/// One rail's offsets, in microvolts (as `--status` reports them).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rail {
    pub vmin_uv: f64,
    pub rel_uv: f64,
    pub alt_uv: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub gpu: String,
    pub nvvdd_min_mv: f64,
    pub nvvdd_max_mv: f64,
    pub msvdd_min_mv: f64,
    pub msvdd_max_mv: f64,
    pub nvvdd: Option<Rail>,
    pub msvdd: Option<Rail>,
    /// (current, min, max) MHz
    pub xbar: Option<(i32, i32, i32)>,
    pub boost_percent: Option<f64>,
    pub core_offset_mhz: Option<f64>,
    pub mem_offset_mhz: Option<f64>,
}

fn rail(j: &Json, key: &str) -> Option<Rail> {
    let o = j.get(key)?;
    Some(Rail {
        vmin_uv: o.get("vmin")?.num()?,
        rel_uv: o.get("rel")?.num()?,
        alt_uv: o.get("alt")?.num()?,
    })
}

pub fn parse_status(text: &str) -> Result<Status, String> {
    let j = Json::parse(text.trim()).ok_or("mVolt+ --status did not return JSON")?;
    let n = |k: &str| j.get(k).and_then(Json::num);
    let xbar = match (n("xbar_offset_mhz"), n("xbar_offset_mhz_limit_min"), n("xbar_offset_mhz_limit_max")) {
        (Some(c), Some(lo), Some(hi)) if hi > lo => Some((c as i32, lo as i32, hi as i32)),
        _ => None,
    };
    Ok(Status {
        gpu: j.get("gpu").and_then(Json::str).unwrap_or("").to_string(),
        nvvdd_min_mv: n("nvvdd_min_mv").unwrap_or(0.0),
        nvvdd_max_mv: n("nvvdd_max_mv").unwrap_or(0.0),
        msvdd_min_mv: n("msvdd_min_mv").unwrap_or(0.0),
        msvdd_max_mv: n("msvdd_max_mv").unwrap_or(0.0),
        nvvdd: rail(&j, "nvvdd_offsets_uv"),
        msvdd: rail(&j, "msvdd_offsets_uv"),
        xbar,
        boost_percent: n("voltage_boost_percent"),
        core_offset_mhz: n("core_offset_mhz"),
        mem_offset_mhz: n("memory_offset_mhz"),
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Adapter {
    pub index: usize,
    pub name: String,
    pub id: String,
}

pub fn parse_gpus(text: &str) -> Result<Vec<Adapter>, String> {
    let j = Json::parse(text.trim()).ok_or("mVolt+ --list-gpus did not return JSON")?;
    Ok(j.get("gpus")
        .map(|g| g.arr())
        .unwrap_or(&[])
        .iter()
        .filter_map(|g| {
            Some(Adapter {
                index: g.get("index")?.num()? as usize,
                name: g.get("name")?.str()?.to_string(),
                id: g.get("adapter_id")?.str()?.to_string(),
            })
        })
        .collect())
}

// ---------------------------------------------------------------- limits and arguments

/// Largest voltage-limit reduction GpuTune will try, mV, and what must stay between the limits.
const CORE_FLOOR_MV: f64 = 150.0;
const KEEP_ABOVE_MIN_MV: f64 = 100.0;
const XBAR_TRY_MAX: i32 = 300;

/// The ranges the optimizer may use on this card, from what `--status` reported.
pub fn caps_from(st: &Status, allow_overvolt: bool) -> Option<VoltCaps> {
    let nv = st.nvvdd.is_some() && st.nvvdd_max_mv > st.nvvdd_min_mv && st.nvvdd_min_mv > 0.0;
    if !nv {
        return None;
    }
    let room = |min: f64, max: f64| ((max - min - KEEP_ABOVE_MIN_MV).min(CORE_FLOOR_MV)).max(0.0) as i32;
    let ms = st.msvdd.is_some() && st.msvdd_max_mv > st.msvdd_min_mv && st.msvdd_min_mv > 0.0;
    Some(VoltCaps {
        core_floor_mv: room(st.nvvdd_min_mv, st.nvvdd_max_mv),
        msvdd_floor_mv: if ms { room(st.msvdd_min_mv, st.msvdd_max_mv) } else { 0 },
        xbar_max_mhz: st.xbar.map(|(_, _, hi)| hi.min(XBAR_TRY_MAX)).unwrap_or(0),
        boost_allowed: allow_overvolt && st.boost_percent.is_some(),
    })
}

fn mv(uv: f64, delta_mv: i32) -> String {
    let v = uv / 1000.0 + delta_mv as f64;
    let s = format!("{v:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The command line that puts `v` (deltas from the baseline) on the card.
/// `v` is clamped to `caps` first, so this never asks for more than allowed.
pub fn build_args(id: &str, base: &Status, caps: &VoltCaps, v: &Volt) -> Vec<String> {
    let v = v.clamped(caps);
    let mut a = vec!["--gpu-id".to_string(), id.to_string()];
    if let Some(r) = base.nvvdd {
        a.push("--nvvdd-offsets".into());
        a.push(format!("{},{},{}", mv(r.vmin_uv, 0), mv(r.rel_uv, v.core_mv), mv(r.alt_uv, v.core_mv)));
    }
    if let (Some(r), true) = (base.msvdd, caps.msvdd_floor_mv > 0) {
        a.push("--msvdd-offsets".into());
        a.push(format!("{},{},{}", mv(r.vmin_uv, 0), mv(r.rel_uv, v.msvdd_mv), mv(r.alt_uv, v.msvdd_mv)));
    }
    if let (Some((cur, _, _)), true) = (base.xbar, caps.xbar_max_mhz > 0) {
        a.push("--xbar-offset".into());
        a.push((cur + v.xbar_mhz).to_string());
    }
    if let (Some(b), true) = (base.boost_percent, caps.boost_allowed) {
        a.push("--boost".into());
        a.push(((b as i32) + v.boost_pct as i32).clamp(0, 100).to_string());
    }
    a
}

/// The same card with every offset at zero: stock.
pub fn stock_of(st: &Status) -> Status {
    Status {
        nvvdd: st.nvvdd.map(|_| Rail::default()),
        msvdd: st.msvdd.map(|_| Rail::default()),
        xbar: st.xbar.map(|(_, lo, hi)| (0, lo, hi)),
        boost_percent: st.boost_percent.map(|_| 0.0),
        ..st.clone()
    }
}

// ---------------------------------------------------------------- running it

pub fn find_exe(preferred: Option<&Path>) -> Option<PathBuf> {
    let mut c: Vec<PathBuf> = Vec::new();
    if let Some(p) = preferred {
        c.push(p.to_path_buf());
    }
    if let Some(p) = std::env::var_os("MVOLT_EXE") {
        c.push(PathBuf::from(p));
    }
    for var in ["USERPROFILE", "PUBLIC"] {
        if let Some(h) = std::env::var_os(var) {
            let h = PathBuf::from(h);
            c.push(h.join("Downloads").join("mVolt+.exe"));
            c.push(h.join("Desktop").join("mVolt+.exe"));
            c.push(h.join("mVolt+").join("mVolt+.exe"));
        }
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(h) = std::env::var_os(var) {
            c.push(PathBuf::from(h).join("mVolt+").join("mVolt+.exe"));
        }
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(d) = me.parent() {
            c.push(d.join("mVolt+.exe"));
        }
    }
    c.into_iter().find(|p| p.is_file())
}

/// Runs mVolt+ with `args`; the whole output on success.
pub fn run(exe: &Path, args: &[String], timeout: Duration) -> Result<String, String> {
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not start mVolt+: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                return Err("mVolt+ did not answer in time".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(e) => return Err(format!("mVolt+: {e}")),
        }
    }
    let out = child.wait_with_output().map_err(|e| format!("mVolt+: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(text)
    } else {
        let msg = if !err.is_empty() { err } else { text.trim().to_string() };
        Err(format!("mVolt+ refused: {}", if msg.is_empty() { "no message (administrator rights needed?)".into() } else { msg }))
    }
}

/// One card, opened through mVolt+.
pub struct Mvolt {
    pub exe: PathBuf,
    pub id: String,
    pub base: Status,
    pub caps: VoltCaps,
}

const TIMEOUT: Duration = Duration::from_secs(30);

impl Mvolt {
    /// Finds the card in mVolt+ by name. Two cards with the same name cannot be told
    /// apart safely, so those are refused.
    pub fn open(exe: &Path, card_name: &str, cards_with_name: usize, allow_overvolt: bool) -> Result<Mvolt, String> {
        let list = parse_gpus(&run(exe, &["--list-gpus".to_string()], TIMEOUT)?)?;
        let same: Vec<&Adapter> = list.iter().filter(|a| a.name == card_name).collect();
        if same.len() != 1 || cards_with_name != 1 {
            return Err(format!("mVolt+ and Windows do not agree on which '{card_name}' is which (voltage tuning needs a unique card name)"));
        }
        let id = same[0].id.clone();
        let st = parse_status(&run(exe, &["--status".into(), "--gpu-id".into(), id.clone()], TIMEOUT)?)?;
        let caps = caps_from(&st, allow_overvolt).ok_or("mVolt+ reports no adjustable core voltage limits on this card")?;
        Ok(Mvolt { exe: exe.to_path_buf(), id, base: st, caps })
    }

    pub fn apply(&self, v: &Volt) -> Result<(), String> {
        run(&self.exe, &build_args(&self.id, &self.base, &self.caps, v), TIMEOUT).map(|_| ())
    }

    /// Back to the values mVolt+ reported when we opened the card.
    pub fn restore(&self) -> Result<(), String> {
        self.apply(&Volt::default())
    }

    /// Every voltage offset to zero (stock), whatever mVolt+ held before.
    pub fn reset_stock(&self) -> Result<(), String> {
        run(&self.exe, &build_args(&self.id, &stock_of(&self.base), &self.caps, &Volt::default()), TIMEOUT).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--status` of the RTX 3080 on mVolt+ v0.50.13 (shortened to the fields used).
    const STATUS_3080: &str = r#"{"gpu":"NVIDIA GeForce RTX 3080","vbios":"94.02.42.40.66","gpu_index":0,"nvvdd_min_mv":737,"nvvdd_max_mv":1081,"msvdd_min_mv":756,"msvdd_max_mv":1081,"nvvdd_offsets_uv":{"vmin":0,"rel":0,"alt":0,"ov":0},"msvdd_offsets_uv":{"vmin":0,"rel":0,"alt":0,"ov":0},"core_offset_mhz":0,"memory_offset_mhz":0,"voltage_boost_percent":0,"xbar_offset_mhz":0,"xbar_offset_mhz_limit_min":-1000,"xbar_offset_mhz_limit_max":1000,"thermal_inputs":[{"channel":1,"available":false,"input_c":null}]}"#;

    #[test]
    fn parses_the_real_status_of_the_3080() {
        let st = parse_status(STATUS_3080).unwrap();
        assert_eq!(st.gpu, "NVIDIA GeForce RTX 3080");
        assert_eq!((st.nvvdd_min_mv, st.nvvdd_max_mv), (737.0, 1081.0));
        assert_eq!(st.nvvdd, Some(Rail::default()));
        assert_eq!(st.xbar, Some((0, -1000, 1000)));
        assert_eq!(st.boost_percent, Some(0.0));
    }

    #[test]
    fn parses_the_gpu_list() {
        let t = r#"{"count":2,"selected":0,"gpus":[{"index":0,"name":"NVIDIA GeForce RTX 3080","adapter_id":"pci-a"},{"index":1,"name":"NVIDIA GeForce RTX 4070 SUPER","adapter_id":"pci-b"}]}"#;
        let l = parse_gpus(t).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[1], Adapter { index: 1, name: "NVIDIA GeForce RTX 4070 SUPER".into(), id: "pci-b".into() });
    }

    #[test]
    fn a_card_without_msvdd_limits_gets_no_msvdd_option() {
        let t = r#"{"gpu":"x","nvvdd_min_mv":870,"nvvdd_max_mv":1100,"msvdd_min_mv":0,"msvdd_max_mv":0,"nvvdd_offsets_uv":{"vmin":0,"rel":0,"alt":0,"ov":0},"msvdd_offsets_uv":null,"voltage_boost_percent":0}"#;
        let st = parse_status(t).unwrap();
        let caps = caps_from(&st, false).unwrap();
        assert_eq!(caps.msvdd_floor_mv, 0);
        let a = build_args("id", &st, &caps, &Volt { core_mv: -50, msvdd_mv: -50, ..Volt::default() });
        assert!(!a.iter().any(|x| x == "--msvdd-offsets"));
        assert!(a.windows(2).any(|w| w[0] == "--nvvdd-offsets" && w[1] == "0,-50,-50"));
    }

    #[test]
    fn limits_come_from_the_reported_range_and_never_exceed_150_mv() {
        let st = parse_status(STATUS_3080).unwrap();
        let caps = caps_from(&st, false).unwrap();
        assert_eq!(caps.core_floor_mv, 150);
        assert_eq!(caps.msvdd_floor_mv, 150);
        assert_eq!(caps.xbar_max_mhz, 300);
        assert!(!caps.boost_allowed);
        // a narrow card: 60 mV between its limits leaves no room
        let narrow = Status { nvvdd_min_mv: 900.0, nvvdd_max_mv: 1000.0, ..st };
        assert_eq!(caps_from(&narrow, false).unwrap().core_floor_mv, 0);
    }

    #[test]
    fn arguments_are_clamped_and_never_raise_voltage_without_overvolt() {
        let st = parse_status(STATUS_3080).unwrap();
        let caps = caps_from(&st, false).unwrap();
        let v = Volt { core_mv: -500, msvdd_mv: 40, xbar_mhz: 9999, boost_pct: 80 };
        let a = build_args("pci-a", &st, &caps, &v);
        assert_eq!(&a[..2], ["--gpu-id", "pci-a"]);
        let get = |k: &str| a.iter().position(|x| x == k).map(|i| a[i + 1].clone());
        assert_eq!(get("--nvvdd-offsets").unwrap(), "0,-150,-150");
        assert_eq!(get("--msvdd-offsets").unwrap(), "0,0,0", "fabric voltage cannot go up");
        assert_eq!(get("--xbar-offset").unwrap(), "300");
        assert_eq!(get("--boost"), None, "boost only with overvolt");
        assert!(!a.iter().any(|x| x == "--xoc"));
    }

    #[test]
    fn reset_writes_zero_offsets_even_over_a_custom_baseline() {
        let mut st = parse_status(STATUS_3080).unwrap();
        st.nvvdd = Some(Rail { vmin_uv: 6250.0, rel_uv: -12500.0, alt_uv: -12500.0 });
        st.xbar = Some((40, -1000, 1000));
        let caps = caps_from(&st, false).unwrap();
        let a = build_args("i", &stock_of(&st), &caps, &Volt::default());
        let get = |k: &str| a.iter().position(|x| x == k).map(|i| a[i + 1].clone());
        assert_eq!(get("--nvvdd-offsets").unwrap(), "0,0,0");
        assert_eq!(get("--xbar-offset").unwrap(), "0");
    }

    #[test]
    fn overvolt_unlocks_only_the_boost_option() {
        let st = parse_status(STATUS_3080).unwrap();
        let caps = caps_from(&st, true).unwrap();
        let a = build_args("i", &st, &caps, &Volt { boost_pct: 250, ..Volt::default() });
        let i = a.iter().position(|x| x == "--boost").unwrap();
        assert_eq!(a[i + 1], "100");
        assert!(!a.iter().any(|x| x == "--xoc"));
    }

    #[test]
    fn baseline_offsets_are_kept_and_decimals_are_trimmed() {
        let mut st = parse_status(STATUS_3080).unwrap();
        st.nvvdd = Some(Rail { vmin_uv: 6250.0, rel_uv: -12500.0, alt_uv: -12500.0 });
        let caps = caps_from(&st, false).unwrap();
        let a = build_args("i", &st, &caps, &Volt { core_mv: -25, ..Volt::default() });
        let i = a.iter().position(|x| x == "--nvvdd-offsets").unwrap();
        assert_eq!(a[i + 1], "6.25,-37.5,-37.5");
        let restore = build_args("i", &st, &caps, &Volt::default());
        let j = restore.iter().position(|x| x == "--nvvdd-offsets").unwrap();
        assert_eq!(restore[j + 1], "6.25,-12.5,-12.5", "restore writes the baseline back");
    }
}
