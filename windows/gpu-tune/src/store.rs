//! Everything GpuTune keeps on disk, as plain text under
//! `%ProgramData%\GpuTune`: one file per finished run (so a run can be
//! applied again after a reboot without tuning again), the last-used choices,
//! and a journal that marks a trial that crashed the driver.

use std::fs;
use std::path::{Path, PathBuf};

use crate::model::{Goal, Settings, Volt, Workload};

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("GpuTune")
}

/// One finished (or stopped) tuning run of one card.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// Unix seconds when it finished.
    pub when: u64,
    pub gpu: String,
    pub bus_id: String,
    pub uuid: String,
    pub goal: Goal,
    pub workload: Workload,
    pub depth: u32,
    pub settings: Settings,
    pub speed_gain: f64,
    pub efficiency_gain: f64,
    pub base_bandwidth: f64,
    pub base_tensor: f64,
    pub base_power: f64,
    pub final_bandwidth: f64,
    pub final_tensor: f64,
    pub final_power: f64,
    pub finished: bool,
    pub notes: String,
}

fn num(v: f64) -> String {
    format!("{v:.4}")
}

impl Run {
    pub fn to_text(&self) -> String {
        let s = &self.settings;
        format!(
            "when={}\ngpu={}\nbus_id={}\nuuid={}\ngoal={}\nworkload={}\ndepth={}\npower_w={}\ncore_offset={}\nmem_offset={}\nclock_cap_mhz={}\nvolt_core_mv={}\nvolt_msvdd_mv={}\nvolt_xbar_mhz={}\nvolt_boost_pct={}\n\
             speed_gain={}\nefficiency_gain={}\nbase_bandwidth={}\nbase_tensor={}\nbase_power={}\nfinal_bandwidth={}\nfinal_tensor={}\nfinal_power={}\nfinished={}\nnotes={}\n",
            self.when, one_line(&self.gpu), self.bus_id, self.uuid, self.goal.name(), self.workload.name(), self.depth,
            num(s.power_w), s.core_offset, s.mem_offset, s.clock_cap_mhz, s.volt.core_mv, s.volt.msvdd_mv, s.volt.xbar_mhz, s.volt.boost_pct,
            num(self.speed_gain), num(self.efficiency_gain), num(self.base_bandwidth), num(self.base_tensor), num(self.base_power),
            num(self.final_bandwidth), num(self.final_tensor), num(self.final_power), self.finished, one_line(&self.notes)
        )
    }

    pub fn parse(text: &str) -> Option<Run> {
        let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).map(str::trim);
        let f = |k: &str| get(k).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        Some(Run {
            when: get("when")?.parse().ok()?,
            gpu: get("gpu")?.to_string(),
            bus_id: get("bus_id").unwrap_or("").to_string(),
            uuid: get("uuid").unwrap_or("").to_string(),
            goal: Goal::parse(get("goal")?)?,
            workload: Workload::parse(get("workload")?)?,
            depth: get("depth")?.parse().ok()?,
            settings: Settings {
                power_w: f("power_w"),
                core_offset: get("core_offset")?.parse().ok()?,
                mem_offset: get("mem_offset")?.parse().ok()?,
                clock_cap_mhz: get("clock_cap_mhz").and_then(|v| v.parse().ok()).unwrap_or(0),
                volt: Volt {
                    core_mv: get("volt_core_mv").and_then(|v| v.parse().ok()).unwrap_or(0),
                    msvdd_mv: get("volt_msvdd_mv").and_then(|v| v.parse().ok()).unwrap_or(0),
                    xbar_mhz: get("volt_xbar_mhz").and_then(|v| v.parse().ok()).unwrap_or(0),
                    boost_pct: get("volt_boost_pct").and_then(|v| v.parse().ok()).unwrap_or(0),
                },
            },
            speed_gain: f("speed_gain"),
            efficiency_gain: f("efficiency_gain"),
            base_bandwidth: f("base_bandwidth"),
            base_tensor: f("base_tensor"),
            base_power: f("base_power"),
            final_bandwidth: f("final_bandwidth"),
            final_tensor: f("final_tensor"),
            final_power: f("final_power"),
            finished: get("finished") == Some("true"),
            notes: get("notes").unwrap_or("").to_string(),
        })
    }

    /// One line for the history list.
    pub fn title(&self) -> String {
        let s = &self.settings;
        format!(
            "{}  |  {}  |  {} depth {}  |  speed x{:.2}, per watt x{:.2}  |  {}",
            format_time(self.when),
            self.gpu,
            self.goal.label(),
            self.depth,
            self.speed_gain,
            self.efficiency_gain,
            describe(s)
        )
    }
}

pub fn describe(s: &Settings) -> String {
    let mut parts = Vec::new();
    parts.push(if s.power_w > 0.0 { format!("power {:.0} W", s.power_w) } else { "stock power".to_string() });
    parts.push(format!("core {:+}", s.core_offset));
    parts.push(format!("memory {:+}", s.mem_offset));
    if s.clock_cap_mhz > 0 {
        parts.push(format!("cap {} MHz", s.clock_cap_mhz));
    }
    let v = &s.volt;
    if v.core_mv != 0 {
        parts.push(format!("core voltage {:+} mV", v.core_mv));
    }
    if v.msvdd_mv != 0 {
        parts.push(format!("fabric voltage {:+} mV", v.msvdd_mv));
    }
    if v.xbar_mhz != 0 {
        parts.push(format!("XBAR {:+} MHz", v.xbar_mhz));
    }
    if v.boost_pct != 0 {
        parts.push(format!("voltage boost {}%", v.boost_pct));
    }
    parts.join(", ")
}

fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

/// "2026-12-03 14:05 UTC" from Unix seconds.
pub fn format_time(t: u64) -> String {
    let days = (t / 86400) as i64;
    let secs = t % 86400;
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", secs / 3600, secs % 3600 / 60)
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn runs_dir(dir: &Path) -> PathBuf {
    dir.join("runs")
}

pub fn save_run(dir: &Path, run: &Run) -> std::io::Result<PathBuf> {
    fs::create_dir_all(runs_dir(dir))?;
    let tag: String = run.bus_id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let mut path = runs_dir(dir).join(format!("{}_{}.txt", run.when, tag));
    let mut n = 1;
    while path.exists() {
        path = runs_dir(dir).join(format!("{}_{}_{n}.txt", run.when, tag));
        n += 1;
    }
    fs::write(&path, run.to_text())?;
    Ok(path)
}

/// Newest first, each with its file.
pub fn list_runs(dir: &Path) -> Vec<(PathBuf, Run)> {
    let mut v: Vec<(PathBuf, Run)> = fs::read_dir(runs_dir(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let r = Run::parse(&fs::read_to_string(&p).ok()?)?;
            Some((p, r))
        })
        .collect();
    v.sort_by(|a, b| b.1.when.cmp(&a.1.when));
    v
}

/// The newest run for a card: matched on UUID, else on the PCI address.
pub fn latest_for(runs: &[(PathBuf, Run)], uuid: &str, bus_id: &str) -> Option<Run> {
    runs.iter().map(|(_, r)| r).find(|r| (!uuid.is_empty() && r.uuid == uuid) || (!bus_id.is_empty() && r.bus_id == bus_id)).cloned()
}

/// Choices that survive between sessions.
#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub goal: Goal,
    pub workload: Workload,
    pub depth: u32,
    pub selected: Vec<String>,
    pub reset_on_exit: bool,
    /// Also tune voltage through mVolt+ (off until the user switches it on).
    pub use_volt: bool,
    /// Allow raising voltage (voltage boost). Off by default.
    pub allow_overvolt: bool,
    /// Where mVolt+.exe is (empty = look in the usual places).
    pub mvolt_path: String,
}

impl Default for Prefs {
    fn default() -> Prefs {
        Prefs {
            goal: Goal::MaxSpeed,
            workload: Workload::Llm,
            depth: 5,
            selected: Vec::new(),
            reset_on_exit: false,
            use_volt: false,
            allow_overvolt: false,
            mvolt_path: String::new(),
        }
    }
}

impl Prefs {
    pub fn load(dir: &Path) -> Prefs {
        let text = fs::read_to_string(dir.join("settings.txt")).unwrap_or_default();
        let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).map(str::trim);
        let d = Prefs::default();
        Prefs {
            goal: get("goal").and_then(Goal::parse).unwrap_or(d.goal),
            workload: get("workload").and_then(Workload::parse).unwrap_or(d.workload),
            depth: get("depth").and_then(|v| v.parse().ok()).map(|v: u32| v.clamp(1, 10)).unwrap_or(d.depth),
            selected: get("selected").map(|v| v.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect()).unwrap_or_default(),
            reset_on_exit: get("reset_on_exit") == Some("true"),
            use_volt: get("use_volt") == Some("true"),
            allow_overvolt: get("allow_overvolt") == Some("true"),
            mvolt_path: get("mvolt_path").unwrap_or("").to_string(),
        }
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(
            dir.join("settings.txt"),
            format!(
                "goal={}\nworkload={}\ndepth={}\nselected={}\nreset_on_exit={}\nuse_volt={}\nallow_overvolt={}\nmvolt_path={}\n",
                self.goal.name(),
                self.workload.name(),
                self.depth,
                self.selected.join(","),
                self.reset_on_exit,
                self.use_volt,
                self.allow_overvolt,
                self.mvolt_path.replace(['\r', '\n'], "")
            ),
        )
    }
}

/// Written before each trial and removed after it: if it is still there at
/// the next start, that trial took the driver down.
pub fn journal_start(dir: &Path, text: &str) {
    let _ = fs::create_dir_all(dir);
    let _ = fs::write(dir.join("journal.txt"), text);
}

pub fn journal_clear(dir: &Path) {
    let _ = fs::remove_file(dir.join("journal.txt"));
}

pub fn journal_pending(dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join("journal.txt")).ok().filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> Run {
        Run {
            when: 1_796_000_000,
            gpu: "NVIDIA GeForce RTX 3080".into(),
            bus_id: "00000000:01:00.0".into(),
            uuid: "GPU-abc".into(),
            goal: Goal::Efficiency,
            workload: Workload::Balanced,
            depth: 7,
            settings: Settings { power_w: 350.0, core_offset: 105, mem_offset: -20, clock_cap_mhz: 1800, ..Settings::default() },
            speed_gain: 1.0712,
            efficiency_gain: 1.31,
            base_bandwidth: 760.1,
            base_tensor: 55.5,
            base_power: 330.0,
            final_bandwidth: 800.0,
            final_tensor: 58.0,
            final_power: 250.0,
            finished: true,
            notes: "ok".into(),
        }
    }

    #[test]
    fn run_round_trips() {
        let r = run();
        let back = Run::parse(&r.to_text()).unwrap();
        assert_eq!(back.settings, r.settings);
        assert_eq!(back.goal, r.goal);
        assert_eq!(back.uuid, r.uuid);
        assert!(back.finished);
        assert!((back.speed_gain - r.speed_gain).abs() < 1e-3);
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(Run::parse("hello").is_none());
        assert!(Run::parse("when=1\ngpu=x\ngoal=bogus\n").is_none());
    }

    #[test]
    fn time_format() {
        assert_eq!(format_time(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_time(1_796_000_000), "2026-11-30 00:53 UTC");
    }

    #[test]
    fn files_list_newest_first_and_prefs_persist() {
        let dir = std::env::temp_dir().join(format!("gputune-test-{}", now()));
        let mut a = run();
        a.when = 100;
        let mut b = run();
        b.when = 200;
        save_run(&dir, &a).unwrap();
        save_run(&dir, &b).unwrap();
        let runs = list_runs(&dir);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].1.when, 200);
        assert!(latest_for(&runs, "GPU-abc", "").is_some());
        assert!(latest_for(&runs, "other", "").is_none());
        let p = Prefs { goal: Goal::Efficiency, workload: Workload::Training, depth: 9, selected: vec!["GPU-abc".into()], reset_on_exit: true, use_volt: true, allow_overvolt: false, mvolt_path: "C:\\x\\mVolt+.exe".into() };
        p.save(&dir).unwrap();
        assert_eq!(Prefs::load(&dir), p);
        journal_start(&dir, "x");
        assert!(journal_pending(&dir).is_some());
        journal_clear(&dir);
        assert!(journal_pending(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
