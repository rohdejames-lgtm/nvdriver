#![cfg_attr(not(test), allow(dead_code))]
//! GpuTune: scan the PC for NVIDIA cards, baseline them, then tune power
//! limit, memory and core offset and (for efficiency) a clock ceiling for AI
//! work. Run with no arguments for the window.

mod model;
mod mvolt;
mod store;
mod tune;

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod bench;
#[cfg(windows)]
mod gui;
#[cfg(windows)]
mod nvml;
#[cfg(windows)]
mod rig;

#[cfg(windows)]
fn main() {
    cli::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("GpuTune runs on Windows only.");
}

#[cfg(windows)]
mod cli {
    use std::sync::atomic::Ordering;

    use crate::app::{self, Machine};
    use crate::model::{Goal, Workload};
    use crate::rig::Shared;
    use crate::store;
    use crate::tune::Config;

    const HELP: &str = "GpuTune: tune NVIDIA GPUs for AI work.

  GpuTune                      open the window
  GpuTune --probe              list the cards and what each lets us change (read-only)
  GpuTune --history            list the saved runs
  GpuTune --apply-last [--wait]  apply the newest saved run to every card (--wait: retry for a minute at startup)
  GpuTune --reset [--voltage]  put every card back to stock power, offsets and clocks (--voltage: also mVolt+ voltage offsets)
  GpuTune --tune <index|bus id|all> [--goal max|efficiency] [--workload llm|balanced|training] [--depth 1-10]
                               [--voltage] [--mvolt <path to mVolt+.exe>] [--overvolt]
                               tune from the console (the window does the same with buttons).
                               --voltage also tunes voltage through mVolt+ (depth 4 and up, needs administrator);
                               voltage can only go down unless --overvolt is given
";

    fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let has = |f: &str| args.iter().any(|a| a == f);
        if args.is_empty() {
            gui_main();
            return;
        }
        if has("--help") || has("-h") || has("/?") {
            print!("{HELP}");
            return;
        }
        if has("--history") {
            let runs = store::list_runs(&store::data_dir());
            if runs.is_empty() {
                println!("No saved runs in {}", store::data_dir().display());
            }
            for (_, r) in runs {
                println!("{}", r.title());
            }
            return;
        }
        let machine = if has("--wait") {
            // at startup the driver may not be ready yet
            let mut m = Machine::scan();
            for _ in 0..12 {
                if m.as_ref().is_ok_and(|m| !m.cards.is_empty()) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(5));
                m = Machine::scan();
            }
            m
        } else {
            Machine::scan()
        };
        let m = match machine {
            Ok(m) => m,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };
        if has("--probe") {
            println!("NVIDIA driver {}", m.driver);
            match &m.cuda {
                Ok(_) => println!("CUDA: available"),
                Err(e) => println!("CUDA: {e}"),
            }
            for c in &m.cards {
                let i = &c.info;
                println!("\nGPU {}: {}", i.index, i.name);
                println!("  PCI {}  uuid {}  {} MB  compute capability {}.{}", i.bus_id, i.uuid, i.vram_mb, i.cc.0, i.cc.1);
                println!("  now: {} MHz core, {} MHz memory, {:.0} W of {:.0} W limit, {:.0} C", i.clock_mhz, i.mem_clock_mhz, i.power_w, i.power_limit_w, i.temp_c);
                println!("  offsets now: core {:?}, memory {:?}; max clock {} MHz", i.core_offset, i.mem_offset, i.caps.max_clock_mhz);
                println!("  can change: {}", app::capability_text(c));
                for l in m.nv.offset_diagnostics(c.gpu) {
                    println!("    {l}");
                }
                println!("  tunable: {}", m.blocker(c).map(|b| format!("no ({b})")).unwrap_or_else(|| "yes".into()));
            }
            return;
        }
        if has("--apply-last") {
            for l in app::apply_last(&m) {
                println!("{l}");
            }
            return;
        }
        if has("--reset") {
            for c in &m.cards {
                let errs = m.nv.reset(c.gpu, &c.info.caps);
                println!("{}: {}", c.info.name, if errs.is_empty() { "stock".to_string() } else { errs.join("; ") });
            }
            let prefs = store::Prefs::load(&store::data_dir());
            if prefs.use_volt || has("--voltage") {
                let path = (!prefs.mvolt_path.is_empty()).then(|| std::path::PathBuf::from(&prefs.mvolt_path));
                for c in &m.cards {
                    match app::reset_volt(&m, c, path.as_deref()) {
                        Ok(()) => println!("{}: voltage offsets back to stock", c.info.name),
                        Err(e) => println!("{}: voltage not reset: {e}", c.info.name),
                    }
                }
            }
            return;
        }
        if let Some(which) = arg(&args, "--tune") {
            let cfg = Config {
                goal: arg(&args, "--goal").and_then(Goal::parse).unwrap_or(Goal::MaxSpeed),
                workload: arg(&args, "--workload").and_then(Workload::parse).unwrap_or(Workload::Llm),
                depth: arg(&args, "--depth").and_then(|v| v.parse().ok()).unwrap_or(3u32).clamp(1, 10),
                max_temp_c: 85.0,
                allow_overvolt: has("--overvolt"),
            };
            let prefs = store::Prefs::load(&store::data_dir());
            let volt = app::VoltOpts {
                use_volt: has("--voltage") || prefs.use_volt,
                allow_overvolt: has("--overvolt"),
                path: arg(&args, "--mvolt").map(std::path::PathBuf::from).or_else(|| (!prefs.mvolt_path.is_empty()).then(|| prefs.mvolt_path.clone().into())),
            };
            let sel: Vec<usize> = if which == "all" {
                (0..m.cards.len()).filter(|&i| m.blocker(&m.cards[i]).is_none()).collect()
            } else {
                match m.find(which).and_then(|c| m.cards.iter().position(|x| x.info.index == c.info.index)) {
                    Some(i) => vec![i],
                    None => {
                        eprintln!("No card matches '{which}'. Try --probe.");
                        std::process::exit(2);
                    }
                }
            };
            for &i in &sel {
                if let Some(b) = m.blocker(&m.cards[i]) {
                    eprintln!("{}: {b}", m.cards[i].info.name);
                    std::process::exit(2);
                }
            }
            let shared = Shared { echo: true, ..Shared::default() };
            shared.stop.store(false, Ordering::Relaxed);
            app::tune_cards(&m, &sel, &cfg, &volt, &shared);
            return;
        }
        print!("{HELP}");
    }

    fn gui_main() {
        use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
        // double-clicked: the console window is ours alone, so drop it
        let mut pids = [0u32; 4];
        if unsafe { GetConsoleProcessList(pids.as_mut_ptr(), 4) } <= 1 {
            unsafe { FreeConsole() };
        }
        match Machine::scan() {
            Ok(m) => crate::gui::run(m),
            Err(e) => {
                use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
                let t: Vec<u16> = format!("{e}\n\nGpuTune needs NVIDIA's driver (nvml.dll).").encode_utf16().chain(Some(0)).collect();
                let c: Vec<u16> = "GpuTune".encode_utf16().chain(Some(0)).collect();
                unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONERROR) };
            }
        }
    }
}
