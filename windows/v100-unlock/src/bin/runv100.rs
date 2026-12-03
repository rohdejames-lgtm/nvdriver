//! `RunV100.exe`: one double-click after each reboot.
//!
//! A window shows each step as it happens. First it looks for other GPU
//! tuning or stress programs (MSI Afterburner, Precision X1, GPU Tweak,
//! FurMark, ...) and asks to close them: they can fight its settings.
//!   1. Administrator rights (the manifest asks Windows for them)
//!   2. Windows test signing (offers to turn it on; a reboot is then needed)
//!   3. Installs and starts the embedded `v100bar0.sys` helper
//!   4. Finds the V100s and reads their ECC counters through `nvidia-smi`;
//!      refuses if this boot already has uncorrected errors or a pending
//!      page retirement
//!   5. Optional NVIDIA application clocks, then raises the HBM2 clock
//!   6. Starts a hidden copy of itself as the ECC watchdog
//!   7. Final check: re-reads the clock from the card and the DRAM counters,
//!      the ECC counters and the watchdog, then shows PASS or FAIL
//!
//! On FAIL the stock clock is put back and a debug log is saved and can be
//! copied with one button. Running it again while the watchdog is active
//! shows the verified status with Restore and Uninstall buttons.
//!
//! The performance lab on the right (both off by default, chosen at start):
//!   * Benchmark before and after: memory bandwidth, FP16 tensor and FP32
//!     throughput at stock, then again at the new clocks.
//!   * Optimize for AI: starts at stock and steps memory clock, core clock and
//!     power one notch at a time under a temperature limit (83 °C default),
//!     checking every result, then soaks the winner and saves it.
//!
//! Hidden modes: `--watchdog`, `--cli <v100-unlock args>` (used internally so
//! the tool's output can be streamed into the window), `--bench <file>`
//! (stock benchmark to a file, changes nothing) and
//! `--preview <file.bmp> <busy|pass|fail|active|lab|bench|optimize|result>`
//! (renders the window to a bitmap for checking the layout).

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("RunV100 is for Windows. On Linux use v100-unlock directly.");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    std::process::exit(win::main());
}

#[cfg(windows)]
#[path = "runv100_parts/gpu.rs"]
mod gpu;

#[cfg(windows)]
mod win {
    use std::ffi::{c_void, OsStr};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{channel, Sender};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT,
        RECT, SYSTEMTIME, WAIT_OBJECT_0, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, OpenMutexW, SetEvent, WaitForSingleObject,
    };
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    use windows_sys::Win32::UI::Controls::{
        SetWindowTheme, TaskDialogIndirect, DRAWITEMSTRUCT, TASKDIALOGCONFIG, TASKDIALOG_BUTTON,
        TDCBF_CANCEL_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_POSITION_RELATIVE_TO_WINDOW,
        TDF_USE_COMMAND_LINKS, TD_WARNING_ICON,
    };
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    use v100_unlock::tune;

    include!("runv100_parts/lab.rs");

    const DRIVER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/v100bar0.sys"));
    const HEADER_1X: &[u8] = include_bytes!("../../assets/header@1x.bgra");
    const HEADER_2X: &[u8] = include_bytes!("../../assets/header@2x.bgra");
    const MUTEX: &str = "Global\\V100HbmWatchdog";
    const STOP_EVENT: &str = "Global\\V100HbmStop";
    const REG_KEY: &str = "HKLM\\SOFTWARE\\V100Unlock";
    const DEFAULT_NDIV: u32 = 78;
    const WATCH_MS: u32 = 30_000;
    const SMI_TIMEOUT: Duration = Duration::from_secs(20);
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const EVENT_MODIFY_STATE: u32 = 0x0002;

    pub fn main() -> i32 {
        // A crash anywhere is written to %ProgramData%\V100Unlock\crash-*.txt
        // together with the debug log so far.
        std::panic::set_hook(Box::new(|info| {
            let debug = UI.try_lock().map(|u| u.debug.clone()).unwrap_or_default();
            let text = format!("RunV100 {} crashed: {info}\r\n\r\n{debug}", env!("CARGO_PKG_VERSION"));
            let _ = std::fs::write(data_dir().join(format!("crash-{}.txt", file_stamp())), text);
        }));
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.first().map(String::as_str) {
            Some("--watchdog") => return watchdog(&args[1..]),
            Some("--cli") => return v100_unlock::app::main(&args[1..]),
            Some("--preview") => return preview(&args[1..]),
            Some("--bench") => return bench_cli(&args[1..]),
            Some("--load") => return load_cli(&args[1..]),
            Some("--efficiency") => return efficiency_cli(&args[1..]),
            Some("--apply-saved") => return apply_saved_cli(),
            Some("--set") => return set_cli(&args[1..]),
            Some("--autostart") => return autostart_cli(&args[1..]),
            Some("--conflicts") => {
                let found = conflicting_programs();
                let text = if found.is_empty() { "none\r\n".to_string() } else { format!("{}\r\n", found.join("\r\n")) };
                let path = args.get(1).cloned().unwrap_or_else(|| "conflicts.txt".into());
                let _ = std::fs::write(path, text);
                return found.len() as i32;
            }
            _ => {}
        }
        if unsafe { IsUserAnAdmin() } == 0 {
            return relaunch_elevated(&args);
        }
        gui(None)
    }

    // ======================================================================
    // Shared window state. The worker thread changes it and posts WM_APP;
    // the window thread draws it.
    // ======================================================================

    #[derive(Clone, Copy, PartialEq)]
    enum St {
        Wait,
        Busy,
        Ok,
        Fail,
        Skip,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum BannerKind {
        None,
        Pass,
        Fail,
        Info,
    }

    #[derive(Clone, Copy)]
    enum Choice {
        Restore,
        Uninstall,
    }

    struct Ui {
        subtitle: String,
        steps: Vec<(String, St, String)>,
        banner: BannerKind,
        banner_title: String,
        banner_text: String,
        new_log: String,
        debug: String,
        debug_file: String,
        progress: u32,
        busy: bool,
        menu: bool,
        lab: Lab,
        /// The detected cards, for the header.
        cards: String,
    }

    static UI: Mutex<Ui> = Mutex::new(Ui {
        subtitle: String::new(),
        steps: Vec::new(),
        banner: BannerKind::None,
        banner_title: String::new(),
        banner_text: String::new(),
        new_log: String::new(),
        debug: String::new(),
        debug_file: String::new(),
        progress: 0,
        busy: true,
        menu: false,
        lab: new_lab(),
        cards: String::new(),
    });
    static MAIN_HWND: AtomicUsize = AtomicUsize::new(0);
    static CHOICE: Mutex<Option<Sender<Choice>>> = Mutex::new(None);
    /// Test signing is off, so the helper driver cannot load: this run
    /// leaves the memory clock at stock and tunes only what NVML can set
    /// (core application clock and power limit).
    static NO_HELPER: AtomicBool = AtomicBool::new(false);
    /// The user chose "Performance Lab only" at the start: no test signing
    /// check, no helper driver, memory at stock (NO_HELPER is set as well).
    static LAB_ONLY: AtomicBool = AtomicBool::new(false);
    /// A yes/no question is open: the lab's start countdown pauses.
    static ASKING: AtomicBool = AtomicBool::new(false);
    /// Why the memory overclock was left off this run, for the last banner.
    static REBOOT_NOTE: Mutex<Option<String>> = Mutex::new(None);

    /// Unattended test of the lab-only path (no clicks): RUNV100_TEST_AUTO set to
    /// e.g. "depth=1,keep=yes,startup=no" picks "Performance Lab only", presses
    /// Start at that depth and answers the keep / every-startup questions.
    /// Every other question is answered No. Not for normal use.
    fn test_auto(key: &str) -> Option<String> {
        let v = std::env::var("RUNV100_TEST_AUTO").ok()?;
        v.split(',').find_map(|kv| kv.split_once('=').filter(|(k, _)| k.trim() == key).map(|(_, v)| v.trim().to_string()))
    }

    fn test_auto_on() -> bool {
        std::env::var_os("RUNV100_TEST_AUTO").is_some()
    }

    fn no_helper() -> bool {
        NO_HELPER.load(Ordering::Relaxed)
    }

    const WM_APP_UPDATE: u32 = WM_APP + 1;
    const STEP_COUNT: usize = 10;
    const S_ADMIN: usize = 0;
    const S_SIGN: usize = 1;
    const S_DRIVER: usize = 2;
    const S_ECC: usize = 3;
    const S_BENCH1: usize = 4;
    const S_OPT: usize = 5;
    const S_CLOCK: usize = 6;
    const S_WATCH: usize = 7;
    const S_BENCH2: usize = 8;
    const S_CHECK: usize = 9;

    fn ui() -> std::sync::MutexGuard<'static, Ui> {
        UI.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn hwnd() -> HWND {
        MAIN_HWND.load(Ordering::Acquire) as HWND
    }

    fn refresh() {
        let h = hwnd();
        if !h.is_null() {
            unsafe { PostMessageW(h, WM_APP_UPDATE, 0, 0) };
        }
    }

    fn update(f: impl FnOnce(&mut Ui)) {
        f(&mut ui());
        refresh();
    }

    /// A line for the window's log (and the debug log).
    fn say(text: &str) {
        update(|u| {
            for line in text.lines() {
                u.new_log.push_str(line);
                u.new_log.push_str("\r\n");
                u.debug.push_str(&format!("{}  {line}\r\n", timestamp()));
            }
        });
    }

    /// A line for the debug log only.
    fn dbg(text: &str) {
        let mut u = ui();
        for line in text.lines() {
            u.debug.push_str(&format!("{}  | {line}\r\n", timestamp()));
        }
    }

    fn step(i: usize, st: St, detail: &str) {
        if i >= ui().steps.len() {
            return; // command-line modes (--efficiency) have no step list
        }
        update(|u| {
            u.steps[i].1 = st;
            u.steps[i].2 = detail.to_string();
            let done = u.steps.iter().filter(|s| matches!(s.1, St::Ok | St::Skip)).count();
            u.progress = (done * 100 / STEP_COUNT) as u32;
        });
        if st == St::Busy {
            dbg(&format!("== step: {}", ui().steps[i].0));
        }
    }

    fn banner(kind: BannerKind, title: &str, text: &str) {
        update(|u| {
            u.banner = kind;
            u.banner_title = title.to_string();
            u.banner_text = text.to_string();
            if kind == BannerKind::Pass {
                u.progress = 100;
            }
        });
        dbg(&format!("== {title}: {text}"));
    }

    fn init_steps(ndiv: u32) {
        let mut u = ui();
        u.steps = vec![
            ("Administrator rights".into(), St::Wait, String::new()),
            ("Windows test signing".into(), St::Wait, String::new()),
            ("Helper driver (v100bar0.sys)".into(), St::Wait, String::new()),
            ("Find Tesla V100 and check ECC".into(), St::Wait, String::new()),
            ("Benchmark before (stock)".into(), St::Wait, String::new()),
            ("Optimize for AI".into(), St::Wait, String::new()),
            (clock_label(ndiv), St::Wait, String::new()),
            ("Start ECC watchdog".into(), St::Wait, String::new()),
            ("Benchmark after".into(), St::Wait, String::new()),
            ("Final check".into(), St::Wait, String::new()),
        ];
    }

    fn clock_label(ndiv: u32) -> String {
        let stock = stock_ndiv() as u32;
        if ndiv <= stock {
            format!("HBM2 clock: stock {} MHz", mhz(stock))
        } else {
            format!("Raise HBM2 clock to {} MHz", mhz(ndiv))
        }
    }

    fn ask(question: &str) -> bool {
        dbg(&format!("ask: {question}"));
        if test_auto_on() {
            let key = if question.contains("Keep the new settings?") {
                "keep"
            } else if question.starts_with("Apply these settings automatically at every startup?") {
                "startup"
            } else {
                ""
            };
            let yes = !key.is_empty() && test_auto(key).as_deref() == Some("yes");
            dbg(&format!("answer (test auto): {}", if yes { "yes" } else { "no" }));
            return yes;
        }
        let (text, title) = (wide(question), wide("RunV100"));
        ASKING.store(true, Ordering::Relaxed); // the lab countdown waits for the answer
        let answer = unsafe { MessageBoxW(hwnd(), text.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONQUESTION) };
        ASKING.store(false, Ordering::Relaxed);
        dbg(&format!("answer: {}", if answer == IDYES { "yes" } else { "no" }));
        answer == IDYES
    }

    // ======================================================================
    // The steps (worker thread)
    // ======================================================================

    fn worker() {
        dbg(&format!("RunV100 {} ({})", env!("CARGO_PKG_VERSION"), exe_path().display()));
        dbg(&format!("embedded helper: {} bytes, fnv64 {:016x}", DRIVER.len(), fnv64(DRIVER)));
        if let Some((_, out)) = run_timed("cmd.exe", &["/c", "ver"], Duration::from_secs(10)) {
            dbg(out.trim());
        }
        let cfg = match Config::load() {
            Ok(cfg) => cfg,
            Err(e) => {
                init_steps(DEFAULT_NDIV);
                lab_off("Fix RunV100.cfg first.");
                fail(S_ADMIN, &e, false);
                return;
            }
        };
        start_sensor_watch();
        let cards = detect_models();
        update(|u| u.cards = cards);
        init_steps(cfg.ndiv);
        lab(|l| {
            l.max_temp = cfg.max_temp;
            l.max_mem_temp = cfg.max_mem_temp;
            l.profile = cfg.profile;
            l.depth = cfg.depth;
            l.sync_temp = true;
            l.sync_mem = true;
        });
        update(|u| {
            u.subtitle = format!(
                "Target {} MHz memory (NDIV {}){}",
                mhz(cfg.ndiv),
                cfg.ndiv,
                if cfg.core_mhz > 0 { format!(", core {} MHz", cfg.core_mhz) } else { String::new() }
            )
        });
        step(S_ADMIN, St::Ok, "elevated");

        if watchdog_running() {
            lab_off("The overclock is already running. To benchmark or optimize, use Restore stock, then run RunV100 again.");
            active_menu(&cfg);
            return;
        }
        match setup(&cfg) {
            Ok(text) => {
                banner(BannerKind::Pass, "PASS", &text);
                save_debug("last-run.txt");
            }
            Err((at, why, applied)) => fail(at, &why, applied),
        }
        update(|u| u.busy = false);
    }

    type Failure = (usize, String, bool);

    /// Programs that set GPU clocks, fan curves or power limits themselves,
    /// and stress tests that would skew the benchmark: (exe name, shown name).
    const CONFLICTS: &[(&str, &str)] = &[
        ("msiafterburner.exe", "MSI Afterburner"),
        ("rtss.exe", "RivaTuner Statistics Server (comes with Afterburner)"),
        ("precisionx1.exe", "EVGA Precision X1"),
        ("precisionx_x64.exe", "EVGA PrecisionX"),
        ("evgaprecisionx.exe", "EVGA PrecisionX"),
        ("gputweakiii.exe", "ASUS GPU Tweak III"),
        ("gputweakii.exe", "ASUS GPU Tweak II"),
        ("aorusengine.exe", "Gigabyte AORUS Engine"),
        ("gigabyteengine.exe", "Gigabyte Control Center"),
        ("gcc.exe", "Gigabyte Control Center"),
        ("thundermaster.exe", "Thunder Master"),
        ("firestorm.exe", "ZOTAC FireStorm"),
        ("trixx.exe", "Sapphire TriXX"),
        ("nvidiainspector.exe", "NVIDIA Inspector"),
        ("nvidiaprofileinspector.exe", "NVIDIA Profile Inspector"),
        ("lact.exe", "LACT"),
        ("furmark.exe", "FurMark"),
        ("furmark_gui.exe", "FurMark"),
        ("occt.exe", "OCCT"),
        ("kombustor.exe", "MSI Kombustor"),
        ("msi-kombustor-x64.exe", "MSI Kombustor"),
        ("3dmark.exe", "3DMark"),
    ];

    /// Running programs from [`CONFLICTS`], each named once.
    fn conflicting_programs() -> Vec<&'static str> {
        let Some((0, out)) = run_timed("tasklist.exe", &["/fo", "csv", "/nh"], Duration::from_secs(20)) else {
            return Vec::new();
        };
        let running: Vec<String> = out
            .lines()
            .filter_map(|l| l.split(',').next())
            .map(|n| n.trim().trim_matches('"').to_ascii_lowercase())
            .collect();
        let mut found = Vec::new();
        for (exe, name) in CONFLICTS {
            if running.iter().any(|r| r == exe) && !found.contains(name) {
                found.push(*name);
            }
        }
        found
    }

    /// What to do about other GPU tools that are running.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Conflicts {
        /// Full run, no other GPU tools running.
        Clear,
        /// Full run with other GPU tools running.
        Anyway,
        /// Run only the Performance Lab: no helper driver, memory at stock.
        LabOnly,
        Cancel,
    }

    const BTN_LAB: i32 = 1001;
    const BTN_RETRY: i32 = 1002;
    const BTN_FULL: i32 = 1003;

    /// The start question, every run: the Performance Lab only (the default)
    /// or the full run, with any other GPU tools that are running listed.
    fn check_conflicts() -> Conflicts {
        if test_auto_on() {
            if test_auto("path").as_deref() == Some("normal") {
                say("Test auto: full run");
                return Conflicts::Clear;
            }
            say(&format!("Test auto: Performance Lab only (other GPU tools running: {})", conflicting_programs().join(", ")));
            return Conflicts::LabOnly;
        }
        loop {
            let found = conflicting_programs();
            if !found.is_empty() {
                say(&format!("Other GPU tuning or stress programs are running: {}", found.join(", ")));
            }
            ASKING.store(true, Ordering::Relaxed); // the lab countdown waits for the answer
            let answer = start_dialog(&found);
            ASKING.store(false, Ordering::Relaxed);
            match answer {
                BTN_LAB => {
                    say("Performance Lab only, as chosen: the helper driver is not installed and the memory clock stays at stock.");
                    return Conflicts::LabOnly;
                }
                BTN_RETRY => dbg("start: try again"),
                BTN_FULL if found.is_empty() => return Conflicts::Clear,
                BTN_FULL => {
                    say("Full run with them running, as chosen.");
                    return Conflicts::Anyway;
                }
                _ => {
                    dbg("start: cancel");
                    return Conflicts::Cancel;
                }
            }
        }
    }

    /// What to run: buttons for the lab only, the full run and (while other
    /// GPU tools run) try again. A plain message box if the task dialog is
    /// unavailable.
    fn start_dialog(found: &[&str]) -> i32 {
        let title = wide("RunV100");
        let main = wide("What do you want to run?");
        let content = if found.is_empty() {
            String::from("The Performance Lab needs only NVIDIA's driver. The memory overclock also needs Windows test signing and RunV100's helper driver.")
        } else {
            format!(
                "These GPU programs are running:\n  - {}\nThey can change clocks or power limits on their own and skew the results. \
                 Closing them first (also from the system tray) gives the cleanest results.",
                found.join("\n  - ")
            )
        };
        let body = wide(&content);
        let mut labels = vec![
            (BTN_LAB, wide("Run the Performance Lab only\nBenchmark, then find the best settings (Efficiency: the most tokens per watt). \
                             Core clock and power limit only; the memory stays at stock, no helper driver.")),
            (BTN_FULL, wide(if found.is_empty() {
                "Full run\nMemory overclock and the lab (needs test signing and the helper driver)."
            } else {
                "Full run anyway\nMemory overclock and the lab, with those programs running (not recommended)."
            })),
        ];
        if !found.is_empty() {
            labels.insert(1, (BTN_RETRY, wide("Try again\nAfter closing them.")));
        }
        let buttons: Vec<TASKDIALOG_BUTTON> =
            labels.iter().map(|(id, text)| TASKDIALOG_BUTTON { nButtonID: *id, pszButtonText: text.as_ptr() }).collect();
        let mut cfg: TASKDIALOGCONFIG = unsafe { std::mem::zeroed() };
        cfg.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
        cfg.hwndParent = hwnd();
        cfg.dwFlags = TDF_USE_COMMAND_LINKS | TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW;
        cfg.dwCommonButtons = TDCBF_CANCEL_BUTTON;
        cfg.pszWindowTitle = title.as_ptr();
        if !found.is_empty() {
            cfg.Anonymous1.pszMainIcon = TD_WARNING_ICON;
        }
        cfg.pszMainInstruction = main.as_ptr();
        cfg.pszContent = body.as_ptr();
        cfg.cButtons = buttons.len() as u32;
        cfg.pButtons = buttons.as_ptr();
        cfg.nDefaultButton = BTN_LAB;
        let mut pressed = 0i32;
        let hr = unsafe { TaskDialogIndirect(&cfg, &mut pressed, std::ptr::null_mut(), std::ptr::null_mut()) };
        if hr >= 0 {
            return pressed;
        }
        dbg(&format!("TaskDialogIndirect failed: {hr:#x}; using a message box"));
        let msg = format!(
            "{content}\n\nYes: run the Performance Lab only (memory at stock)\nNo: full run{}\nCancel: stop, nothing is changed",
            if found.is_empty() { "" } else { " anyway" }
        );
        let (text, title) = (wide(&msg), wide("RunV100: what do you want to run?"));
        match unsafe { MessageBoxW(hwnd(), text.as_ptr(), title.as_ptr(), MB_YESNOCANCEL | MB_ICONQUESTION) } {
            IDYES => BTN_LAB,
            IDNO => BTN_FULL,
            _ => 0,
        }
    }

    fn setup(cfg: &Config) -> Result<String, Failure> {
        // -- other GPU tools
        let conflicts = check_conflicts();
        if conflicts == Conflicts::Cancel {
            for i in S_SIGN..STEP_COUNT {
                step(i, St::Skip, "");
            }
            lab_off("Nothing was run.");
            banner(BannerKind::Info, "Stopped", "Close the other GPU tools, then run RunV100 again. Nothing was changed.");
            return Err((usize::MAX, String::new(), false));
        }

        // -- Performance Lab only: no test signing, no helper, memory at stock
        if conflicts == Conflicts::LabOnly {
            LAB_ONLY.store(true, Ordering::Relaxed);
            NO_HELPER.store(true, Ordering::Relaxed);
            step(S_SIGN, St::Skip, "lab only");
            lab(|l| {
                if !l.started {
                    l.profile = tune::Profile::Efficient;
                    l.countdown = -1;
                    l.note = "Performance Lab only: the memory clock stays at stock. Efficiency (the most tokens per watt) is preselected. The benchmark and the optimizer \
                              tune the core clock and power limit. Choose at right, then Start."
                        .into();
                }
            });
            if let Some(depth) = test_auto("depth").and_then(|d| d.parse::<u8>().ok()) {
                lab(|l| {
                    l.depth = depth.clamp(1, 10);
                    l.bench = true;
                    l.optimize = true;
                    l.started = true;
                });
            }
            update(|u| {
                u.subtitle = "Performance Lab only: memory at stock".into();
                u.steps[S_CLOCK].0 = "Core clock and power (memory at stock)".into();
            });
        }

        // -- test signing
        if !LAB_ONLY.load(Ordering::Relaxed) {
            step(S_SIGN, St::Busy, "");
            let options = reg(&["query", "HKLM\\SYSTEM\\CurrentControlSet\\Control", "/v", "SystemStartOptions"]);
            dbg(&format!("SystemStartOptions: {:?}", options));
            let on = matches!(&options, Some((0, out)) if out.to_ascii_uppercase().contains("TESTSIGNING"));
            if !on {
                step(S_SIGN, St::Skip, "off: memory stays at stock");
                say("Windows test signing is off. The helper driver is signed with a local test");
                say("certificate, so Windows loads it only with test signing on (Secure Boot off).");
                let msg = if ask("Windows test signing is off.\n\nTurn it on now? You then need to reboot and run RunV100 again.\n\nA \"Test Mode\" watermark appears on the desktop.") {
                    match run_timed("bcdedit", &["/set", "testsigning", "on"], Duration::from_secs(30)) {
                        Some((0, out)) => {
                            dbg(&out);
                            step(S_SIGN, St::Ok, "on after reboot");
                            "Test signing is turned on. Reboot your PC, then run RunV100 again."
                        }
                        Some((code, out)) => {
                            return Err((S_SIGN, format!("bcdedit failed ({code}): {}", out.trim()), false));
                        }
                        None => return Err((S_SIGN, "bcdedit did not finish".into(), false)),
                    }
                } else {
                    "The memory overclock needs test signing; it was left off."
                };
                // The benchmark and the core/power optimizer need only NVIDIA's
                // own driver: offer them with the memory at stock.
                NO_HELPER.store(true, Ordering::Relaxed);
                say(&format!("{msg} Until then the memory clock stays at stock; the benchmark and the"));
                say("optimizer still run and tune the core clock and power limit (Efficiency suits this best).");
                REBOOT_NOTE.lock().unwrap_or_else(|e| e.into_inner()).replace(msg.to_string());
                lab(|l| {
                    if !l.started {
                        // still choosing: suggest the profile that suits this run,
                        // and wait for Start instead of starting with everything off
                        l.profile = tune::Profile::Efficient;
                        l.countdown = -1;
                        l.note = "Test signing is off, so the memory clock stays at stock. The benchmark and the \
                                  optimizer can still run: they tune the core clock and power limit. Efficiency is preselected."
                            .into();
                    }
                });
                update(|u| {
                    u.subtitle = "Memory stays at stock: test signing is off".into();
                    u.steps[S_CLOCK].0 = "Core clock and power (memory at stock)".into();
                });
            } else {
                step(S_SIGN, St::Ok, "on");
            }
        }

        // -- trip flag from an earlier watchdog run
        if let Some(why) = tripped().filter(|_| !no_helper()) {
            say(&format!("The ECC watchdog stopped the overclock earlier:\n  {why}"));
            if !ask(&format!(
                "The ECC watchdog stopped the overclock earlier:\n\n{why}\n\nConsider a lower ndiv in RunV100.cfg first.\n\nClear this and continue?"
            )) {
                for i in S_DRIVER..STEP_COUNT {
                    step(i, St::Skip, "");
                }
                lab_off("Nothing was run.");
                banner(BannerKind::Info, "Stopped", "The trip flag was kept. The card stays at stock clocks.");
                return Err((usize::MAX, String::new(), false));
            }
            reg(&["delete", REG_KEY, "/v", "Tripped", "/f"]);
        }

        // -- helper driver
        if no_helper() {
            step(S_DRIVER, St::Skip, if LAB_ONLY.load(Ordering::Relaxed) { "lab only" } else { "needs test signing" });
        } else {
            step(S_DRIVER, St::Busy, "installing");
            install_driver().map_err(|e| {
                lab_off("Nothing was run.");
                (S_DRIVER, e, false)
            })?;
            step(S_DRIVER, St::Ok, "running");
        }

        // -- V100s and ECC
        step(S_ECC, St::Busy, "");
        if let Some((_, out)) = run_timed(
            "nvidia-smi",
            &["--query-gpu=index,name,pci.bus_id,driver_version,clocks.mem,ecc.mode.current", "--format=csv"],
            SMI_TIMEOUT,
        ) {
            dbg(&out);
        }
        let gpus = find_v100s();
        if gpus.is_empty() {
            lab_off("No Tesla V100 found.");
            return Err((S_ECC, "nvidia-smi lists no Tesla V100 (or nvidia-smi did not answer)".into(), false));
        }
        let mut baseline = Vec::new();
        for id in &gpus {
            match read_ecc(id) {
                Some(e) if e.uncorrected > 0 || (e.pending && !no_helper()) => {
                    lab_off("Nothing was run.");
                    return Err((S_ECC, format!(
                        "{id}: uncorrected ECC errors or a pending page retirement already this boot. Reboot, then try a lower ndiv."
                    ), false));
                }
                Some(e) => {
                    say(&format!("{id}: ECC this boot: {} corrected, 0 uncorrected", e.corrected));
                    if e.pending {
                        say(&format!("{id}: a page retirement from corrected errors is pending (it completes at the next reboot). \
                                      The memory stays at stock this run, so the lab continues; only new errors count."));
                    }
                    baseline.push((id.clone(), e));
                }
                None => {
                    lab_off("Nothing was run.");
                    return Err((S_ECC, format!("{id}: cannot read the ECC counters"), false));
                }
            }
        }
        step(S_ECC, St::Ok, &format!("{} card{}, ECC clean", gpus.len(), if gpus.len() == 1 { "" } else { "s" }));
        if !no_helper() {
            read_banks();
        }

        // -- start options (the countdown has usually run out by now)
        if !ui().lab.started {
            step(S_BENCH1, St::Busy, "choose at right, then Start");
        }
        if let Some(depth) = test_auto("depth").and_then(|d| d.parse::<u8>().ok()) {
            lab(|l| {
                if !l.started {
                    l.depth = depth.clamp(1, 10);
                    l.bench = true;
                    l.optimize = true;
                    l.started = true;
                }
            });
        }
        let opts = wait_for_start();
        let mut cfg = cfg.clone();
        if no_helper() {
            cfg.ndiv = stock_ndiv() as u32; // no memory change without the helper
        }
        let lab_gpus = if opts.bench || opts.optimize {
            match open_gpus() {
                Ok(g) => Some(g),
                Err(e) => {
                    say(&format!("Benchmark and optimizer unavailable: {e}"));
                    lab_off(&format!("Unavailable: {e}"));
                    None
                }
            }
        } else {
            None
        };

        // -- benchmark before
        let mut before = None;
        match &lab_gpus {
            Some(g) if opts.bench => {
                step(S_BENCH1, St::Busy, "running at stock");
                match run_bench(g, "before (stock)", opts.temps()) {
                    Ok(b) => {
                        step(S_BENCH1, St::Ok, &format!("{:.0} GB/s · {:.1} TFLOPS", b.bandwidth_gbs, b.tensor_tflops));
                        lab(|l| l.before = bench_values(&b).map(Some));
                        before = Some(b);
                    }
                    Err(e) => {
                        say(&format!("Benchmark before: {e}"));
                        step(S_BENCH1, St::Skip, if stop_requested() { "stopped" } else { "did not run" });
                    }
                }
            }
            _ => step(S_BENCH1, St::Skip, if opts.bench { "unavailable" } else { "off" }),
        }

        // -- optimizer
        match &lab_gpus {
            Some(g) if opts.optimize && !stop_requested() => {
                step(S_OPT, St::Busy, &format!("max {} / {} °C", opts.max_temp, opts.max_mem_temp));
                match run_optimizer(g, &opts, !no_helper()) {
                    Ok(Some((best, stock, score, base))) => {
                        let s = best.setting;
                        let changes = result_text(&best, &base, stock, opts.profile);
                        say("Result:");
                        say(&changes);
                        let keep = if s == stock {
                            say("Nothing beat stock, so the card stays at stock.");
                            false
                        } else {
                            lab(|l| l.title = "Done: keep the new settings or go back to stock?".into());
                            ask(&format!(
                                "{changes}\nKeep the new settings?\n\nYes: keep them{}.\nNo: go back to stock.",
                                if no_helper() && !LAB_ONLY.load(Ordering::Relaxed) { " until the next reboot" } else { " (saved to RunV100.cfg)" }
                            ))
                        };
                        if !keep {
                            // back to what RunV100.cfg says (the saved power
                            // limit and core clock, which the startup task
                            // also applies), with the memory at stock
                            let (power_w, core_mhz) = saved_knobs();
                            if s != stock {
                                say(&format!("Going back to the saved settings ({}), as chosen. RunV100.cfg is unchanged.", knobs_text(power_w, core_mhz)));
                            }
                            cfg.ndiv = stock_ndiv() as u32;
                            cfg.core_mhz = core_mhz;
                            cfg.power_w = power_w;
                            step(S_OPT, St::Ok, if s == stock { "stock is best" } else { "kept the saved settings (your choice)" });
                            update(|u| {
                                u.steps[S_CLOCK].0 = clock_label(cfg.ndiv);
                                u.subtitle = "Stock settings".into();
                            });
                        } else {
                            cfg.ndiv = s.ndiv as u32;
                            cfg.core_mhz = if s.core_mhz == stock.core_mhz { 0 } else { s.core_mhz };
                            cfg.power_w = if s.power_w == stock.power_w { 0 } else { s.power_w };
                            cfg.max_temp = opts.max_temp;
                            cfg.max_mem_temp = opts.max_mem_temp;
                            cfg.profile = opts.profile;
                            cfg.depth = opts.depth;
                            // the startup task sets only the power limit and core clock
                            let at_startup = cfg.power_w > 0 || cfg.core_mhz > 0;
                            let every_start = at_startup
                                && ask(&format!(
                                    "Apply these settings automatically at every startup?\n\n\
                                     No test is run then: the saved power limit ({}) and core clock ({}) are set a minute or two after Windows starts.{}\n\
                                     The startup task is set up only if this run's final checks pass.\n\n\
                                     Yes: at every startup.\nNo: {}.",
                                    if cfg.power_w > 0 { format!("{} W", cfg.power_w) } else { "stock".into() },
                                    if cfg.core_mhz > 0 { format!("{} MHz", cfg.core_mhz) } else { "stock".into() },
                                    if s.ndiv != stock.ndiv { " The memory clock is applied by RunV100 itself, not at startup." } else { "" },
                                    if no_helper() && !LAB_ONLY.load(Ordering::Relaxed) { "only until the next reboot" } else { "saved to RunV100.cfg, applied now and when you run RunV100" }
                                ));
                            if no_helper() && !LAB_ONLY.load(Ordering::Relaxed) && !every_start {
                                // found with the memory at stock: a later full run (with
                                // test signing) searches again with the memory included
                                say("Applied for this session only (until reboot); RunV100.cfg is unchanged.");
                            } else {
                                let mut file = cfg.clone();
                                if no_helper() {
                                    // the memory was not tuned: keep the saved memory target
                                    if let Ok(old) = Config::load() {
                                        file.ndiv = old.ndiv;
                                    }
                                }
                                match file.save() {
                                    Ok(path) => say(&format!("Saved to {path} (the old file is RunV100.cfg.bak)")),
                                    Err(e) => say(&format!("Could not save RunV100.cfg ({e}); using the result for this run only")),
                                }
                            }
                            *PENDING_AUTOSTART.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(if every_start { Some(cfg.text(" (applied at every startup by RunV100 --apply-saved)")) } else { None });
                            step(S_OPT, St::Ok, &if opts.profile.per_watt() { format!("work per watt {score:.0}%") } else { format!("AI score {score:.0}") });
                            update(|u| {
                                u.steps[S_CLOCK].0 = clock_label(cfg.ndiv);
                                u.subtitle = format!("Optimized: {}", setting_text(&s));
                            });
                        }
                    }
                    Ok(None) => step(S_OPT, St::Skip, "stopped"),
                    Err(e) if e.starts_with(TOO_HOT_AT_STOCK) => {
                        // not a fault, but no overclock either: this run stays at stock
                        say(&format!("Optimizer: {e}."));
                        let (power_w, core_mhz) = saved_knobs();
                        say(&format!("For this run the memory stays at stock and the core and power go back to the saved settings ({}); RunV100.cfg is unchanged.", knobs_text(power_w, core_mhz)));
                        cfg.ndiv = stock_ndiv() as u32;
                        cfg.core_mhz = core_mhz;
                        cfg.power_w = power_w;
                        step(S_OPT, St::Skip, "too hot even at stock");
                        update(|u| {
                            u.steps[S_CLOCK].0 = clock_label(cfg.ndiv);
                            u.subtitle = "Kept at stock: the card runs too hot under sustained load".into();
                        });
                    }
                    Err(e) => return Err((S_OPT, format!("optimizer: {e}"), true)),
                }
            }
            _ => step(S_OPT, St::Skip, if opts.optimize { "unavailable" } else { "off" }),
        }
        // the optimizer measures its own way (read bandwidth over most of
        // the memory); the after-benchmark compares with the before-benchmark
        if let Some(b) = &before {
            lab(|l| l.before = bench_values(b).map(Some));
        }

        // -- clocks
        step(S_CLOCK, St::Busy, "");
        if cfg.power_w > 0 {
            apply_power(cfg.power_w, &gpus);
        }
        if cfg.core_mhz > 0 {
            for id in &gpus {
                let arg = format!("877,{}", cfg.core_mhz);
                match run_timed("nvidia-smi", &[&format!("--id={id}"), "-ac", &arg], SMI_TIMEOUT) {
                    Some((0, _)) => say(&format!("{id}: core application clock {} MHz", cfg.core_mhz)),
                    Some((_, out)) => say(&format!("{id}: nvidia-smi -ac failed (continuing): {}", out.trim())),
                    None => say(&format!("{id}: nvidia-smi -ac timed out (continuing)")),
                }
            }
        }
        let stock = stock_ndiv() as u32;
        // the clock the cards run at from here: a target at or under the
        // card's own stock leaves the memory alone
        let ndiv = cfg.ndiv.max(stock);
        let code = if cfg.ndiv <= stock {
            say(&format!("Memory clock stays at stock ({} MHz).", mhz(stock)));
            0
        } else {
            run_cli(&apply_args(cfg.ndiv), true).0
        };
        match code {
            0 => {}
            2 | 3 => {
                return Err((S_CLOCK, format!(
                    "the tool did not change the clock (exit {code}); the card is at its previous clock"
                ), false));
            }
            _ => {
                set_tripped(&format!("apply ended in an unknown state (exit {code})"));
                return Err((S_CLOCK, format!("the clock change ended in an unknown state (exit {code})"), true));
            }
        }
        let knobs = [
            (cfg.core_mhz > 0).then(|| format!("core {} MHz", cfg.core_mhz)),
            (cfg.power_w > 0).then(|| format!("{} W", cfg.power_w)),
        ];
        let knobs: Vec<String> = knobs.into_iter().flatten().collect();
        step(S_CLOCK, St::Ok, &if knobs.is_empty() {
            format!("{} MHz", mhz(ndiv))
        } else {
            format!("{} MHz · {}", mhz(ndiv), knobs.join(" · "))
        });

        // -- watchdog (it guards the memory overclock, which needs the helper)
        if no_helper() {
            step(S_WATCH, St::Skip, "memory at stock");
        } else {
            read_banks();
            step(S_WATCH, St::Busy, "");
            start_watchdog(ndiv, &baseline).map_err(|e| (S_WATCH, format!("the watchdog did not start: {e}"), true))?;
            step(S_WATCH, St::Ok, "every 30 s");
        }

        // -- benchmark after
        let mut bench_line = String::new();
        match (&lab_gpus, &before) {
            (Some(g), Some(b)) if !stop_requested() => {
                step(S_BENCH2, St::Busy, "running at the new clocks");
                match run_bench(g, "after", opts.temps()) {
                    Ok(a) => {
                        let (lines, summary) = compare(b, &a);
                        for line in &lines {
                            say(line);
                        }
                        let score = ai_score(a.bandwidth_gbs, a.tensor_tflops, b.bandwidth_gbs, b.tensor_tflops);
                        step(S_BENCH2, St::Ok, &format!("{:.0} GB/s ({})", a.bandwidth_gbs, pct(a.bandwidth_gbs, b.bandwidth_gbs)));
                        lab(|l| {
                            l.score = Some(score);
                            l.score_label = "after vs before".into();
                            l.history.clear();
                        });
                        bench_line = summary;
                    }
                    Err(e) if e.contains("wrong") => {
                        return Err((S_BENCH2, format!("benchmark at the new clocks: {e}"), true));
                    }
                    Err(e) => {
                        say(&format!("Benchmark after: {e}"));
                        step(S_BENCH2, St::Skip, if stop_requested() { "stopped" } else { "did not run" });
                    }
                }
            }
            _ => step(S_BENCH2, St::Skip, if opts.bench { "skipped" } else { "off" }),
        }
        lab(|l| {
            if l.mode != LabMode::Off || l.score.is_some() {
                l.mode = LabMode::Done;
                l.phase = None;
                l.clock = None;
                l.title = match l.score {
                    Some(v) if l.score_label.starts_with("best work per watt") => format!("Done: work per watt {v:.0}% of stock"),
                    Some(v) => format!("Done: AI score {v:.0}"),
                    None => "Done".into(),
                };
                l.lines.clear();
                l.note = if bench_line.is_empty() { "Details are in the log on the left.".into() } else { bench_line.clone() };
            }
        });

        // -- final check
        step(S_CHECK, St::Busy, "");
        if no_helper() {
            for (id, before) in &baseline {
                match read_ecc(id) {
                    Some(now) if now.corrected > before.corrected || now.uncorrected > before.uncorrected || (now.pending && !before.pending) => {
                        return Err((S_CHECK, format!("new ECC errors on {id}"), true));
                    }
                    Some(_) => {}
                    None => return Err((S_CHECK, format!("cannot read the ECC counters of {id}"), true)),
                }
            }
            step(S_CHECK, St::Ok, "ECC clean");
            let note = REBOOT_NOTE.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
            let bench_line = if bench_line.is_empty() { String::new() } else { format!("\n{bench_line}") };
            let startup = finish_autostart();
            let lasts = if startup.contains("every startup (no test)") { "" } else { "\nCore clock and power last until reboot." };
            return Ok(format!(
                "Memory at stock ({}). ECC clean.{bench_line}\n{note}{startup}{lasts} Safe to close this window.",
                if LAB_ONLY.load(Ordering::Relaxed) { "Performance Lab only" } else { "test signing is off" }
            ));
        }
        let summary = final_check(Some(ndiv), &baseline).map_err(|e| (S_CHECK, e, true))?;
        step(S_CHECK, St::Ok, "passed");
        let bench_line = if bench_line.is_empty() { String::new() } else { format!("\n{bench_line}") };
        let startup = finish_autostart();
        Ok(format!("{summary}{bench_line}{startup}\nECC clean, watchdog running. Safe to close this window."))
    }

    /// Reads the clock back from every card and checks ECC and the watchdog.
    fn final_check(ndiv: Option<u32>, baseline: &[(String, Ecc)]) -> Result<String, String> {
        let (code, out) = run_cli(&["status".into()], true);
        let rows: Vec<&str> = out.lines().filter(|l| l.contains("(NDIV ")).collect();
        if code != 0 || rows.is_empty() {
            return Err(format!("the clock read back from the card is not on target (status exit {code})"));
        }
        let mut measured = Vec::new();
        for row in &rows {
            if let Some(n) = ndiv {
                if !row.contains(&format!("(NDIV {n})")) {
                    return Err(format!("a card is not at NDIV {n}: {row}"));
                }
            }
            let metered = row.rsplit("metered ").next().and_then(|t| t.split(|c: char| c != '.' && !c.is_ascii_digit()).next());
            measured.push(metered.unwrap_or("?").to_string());
        }
        for (id, before) in baseline {
            match read_ecc(id) {
                Some(now) if now.corrected > before.corrected || now.uncorrected > before.uncorrected || (now.pending && !before.pending) => {
                    return Err(format!("new ECC errors on {id} right after the change"));
                }
                Some(_) => {}
                None => return Err(format!("cannot read the ECC counters of {id}")),
            }
        }
        if !watchdog_running() {
            return Err("the ECC watchdog is not running".into());
        }
        Ok(format!(
            "HBM2 measured at {} MHz on {} Tesla V100{}.",
            measured.join(" / "),
            rows.len(),
            if rows.len() == 1 { "" } else { "s" }
        ))
    }

    fn fail(at: usize, why: &str, applied: bool) {
        lab(|l| {
            if l.mode != LabMode::Off {
                l.mode = LabMode::Off;
                l.note = "Stopped: see the log on the left.".into();
                l.phase = None;
                l.clock = None;
            }
            l.started = true;
        });
        if at == usize::MAX {
            update(|u| u.busy = false);
            save_debug("last-run.txt");
            return;
        }
        if at < STEP_COUNT {
            step(at, St::Fail, "failed");
            for i in at + 1..STEP_COUNT {
                if ui().steps[i].1 == St::Wait {
                    step(i, St::Skip, "");
                }
            }
        }
        say(&format!("FAILED: {why}"));
        let mut text = why.to_string();
        if applied {
            // settings that failed are not applied again at the next startup
            cancel_autostart();
        } else {
            PENDING_AUTOSTART.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        if applied && no_helper() {
            say("Putting the core clock and power limit back to default...");
            reset_board_knobs();
            text.push_str("\nThe core clock and power limit were put back to default.");
        } else if applied {
            say("Putting stock clocks back...");
            stop_watchdog();
            let code = restore_with_retries(&mut |line| say(line));
            reset_board_knobs();
            text.push_str(if code == 0 {
                "\nStock clocks were put back."
            } else {
                "\nRESTORE FAILED: reboot to return stock clocks."
            });
        }
        let path = save_debug(&format!("debug-{}.txt", file_stamp()));
        update(|u| u.debug_file = path.clone());
        say(&format!("Debug log saved to {path}"));
        text.push_str("\nPress \"Copy debug log\" and paste it to get help.");
        banner(BannerKind::Fail, "FAIL", &text);
        update(|u| u.busy = false);
    }

    /// The overclock is already running: verify it, then offer restore and uninstall.
    fn active_menu(cfg: &Config) {
        update(|u| u.subtitle = "Overclock active".into());
        for i in S_SIGN..S_CHECK {
            step(i, St::Ok, "active");
        }
        step(S_CHECK, St::Busy, "");
        match final_check(None, &[]) {
            Ok(summary) => {
                step(S_CHECK, St::Ok, "passed");
                banner(BannerKind::Pass, "PASS", &format!("{summary}\nWatchdog running. Safe to close this window."));
            }
            Err(e) => {
                step(S_CHECK, St::Fail, "failed");
                let path = save_debug(&format!("debug-{}.txt", file_stamp()));
                update(|u| u.debug_file = path.clone());
                say(&format!("Debug log saved to {path}"));
                banner(BannerKind::Fail, "FAIL", &format!("{e}\nUse Restore stock, then Copy debug log."));
            }
        }
        let (tx, rx) = channel();
        *CHOICE.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        update(|u| {
            u.busy = false;
            u.menu = true;
        });
        let Ok(choice) = rx.recv() else { return };
        update(|u| {
            u.busy = true;
            u.menu = false;
            u.banner = BannerKind::None;
        });
        let _ = cfg;
        stop_watchdog();
        let code = match choice {
            Choice::Restore => {
                say("Restoring stock clocks...");
                restore_with_retries(&mut |line| say(line))
            }
            Choice::Uninstall => uninstall(),
        };
        reset_board_knobs();
        cancel_autostart(); // stock from here, also after the next startup
        if code == 0 {
            let what = match choice {
                Choice::Restore => "Stock clocks restored (877.5 MHz); the startup task, if any, was removed.",
                Choice::Uninstall => "Restored and removed. Test signing is still on: run 'bcdedit /set testsigning off' as Administrator and reboot if you no longer need it.",
            };
            banner(BannerKind::Pass, "DONE", &format!("{what}\nSafe to close this window."));
        } else {
            let path = save_debug(&format!("debug-{}.txt", file_stamp()));
            update(|u| u.debug_file = path.clone());
            say(&format!("Debug log saved to {path}"));
            banner(BannerKind::Fail, "FAIL", "Restore did not succeed. Reboot to return stock clocks.\nPress \"Copy debug log\" and paste it to get help.");
        }
        update(|u| u.busy = false);
    }

    /// The power limit and core clock saved in RunV100.cfg (0 = stock).
    fn saved_knobs() -> (u32, u32) {
        Config::load().map_or((0, 0), |c| (c.power_w, c.core_mhz))
    }

    fn knobs_text(power_w: u32, core_mhz: u32) -> String {
        match (power_w, core_mhz) {
            (0, 0) => "stock".into(),
            (p, 0) => format!("{p} W, stock core clock"),
            (0, c) => format!("stock power limit, core {c} MHz"),
            (p, c) => format!("{p} W, core {c} MHz"),
        }
    }

    fn uninstall() -> i32 {
        let mut code = 0;
        if service_exists() {
            sc(&["start", "v100bar0"]);
            say("Restoring stock clocks...");
            code = restore_with_retries(&mut |line| say(line));
        }
        sc(&["stop", "v100bar0"]);
        sc(&["delete", "v100bar0"]);
        let _ = std::fs::remove_file(driver_path());
        reg(&["delete", REG_KEY, "/f"]);
        say("Helper driver removed.");
        code
    }

    // ======================================================================
    // Config
    // ======================================================================

    #[derive(Clone)]
    struct Config {
        ndiv: u32,
        core_mhz: u32,
        /// Board power limit, W; 0 = leave NVIDIA's setting alone.
        power_w: u32,
        /// The optimizer's temperature limit, °C.
        max_temp: u32,
        /// The optimizer's HBM2 temperature limit, °C.
        max_mem_temp: u32,
        /// What the optimizer tunes for.
        profile: tune::Profile,
        /// The optimizer's search depth, 1..10.
        depth: u8,
    }

    const CONFIG_HELP: &str = "# ndiv: HBM2 clock = 13.5 MHz x ndiv. 65 = stock 877.5 MHz, 72 = 972,\r\n\
        # 75 = 1012, 78 = 1053 (+20%), 80 = 1080, 82 = 1107. Allowed 60..82.\r\n\
        # A value at or under the card's own stock (60 FHHL, 82 V100S) leaves the memory alone.\r\n";

    impl Config {
        fn path() -> PathBuf {
            exe_path().with_file_name("RunV100.cfg")
        }

        fn load() -> Result<Config, String> {
            let path = Self::path();
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(_) => {
                    let default = Config { ndiv: DEFAULT_NDIV, core_mhz: 0, power_w: 0, max_temp: DEFAULT_MAX_TEMP, max_mem_temp: DEFAULT_MAX_MEM_TEMP, profile: tune::Profile::Balanced, depth: tune::Depth::DEFAULT }.text("");
                    let _ = std::fs::write(&path, &default);
                    default
                }
            };
            let mut cfg = Config { ndiv: DEFAULT_NDIV, core_mhz: 0, power_w: 0, max_temp: DEFAULT_MAX_TEMP, max_mem_temp: DEFAULT_MAX_MEM_TEMP, profile: tune::Profile::Balanced, depth: tune::Depth::DEFAULT };
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let Some((key, value)) = line.split_once('=') else {
                    return Err(format!("{}: cannot read line '{line}'", path.display()));
                };
                if key.trim() == "profile" {
                    let word = value.split('#').next().unwrap_or("");
                    cfg.profile = tune::Profile::from_key(word)
                        .ok_or_else(|| format!("{}: profile must be llm, balanced, training or efficient", path.display()))?;
                    continue;
                }
                let value: u32 = value
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .map_err(|_| format!("{}: '{line}' is not a number", path.display()))?;
                match key.trim() {
                    "ndiv" if (60..=82).contains(&value) => cfg.ndiv = value,
                    "core_mhz" if value == 0 || (CORE_MIN_MHZ..=CORE_MAX_MHZ).contains(&value) => cfg.core_mhz = value,
                    "power_w" if value == 0 || (100..=400).contains(&value) => cfg.power_w = value,
                    "max_temp" if (MIN_TEMP..=MAX_TEMP).contains(&value) => cfg.max_temp = value,
                    "max_mem_temp" if (MIN_TEMP..=MAX_MEM_TEMP).contains(&value) => cfg.max_mem_temp = value,
                    "depth" if (1..=10).contains(&value) => cfg.depth = value as u8,
                    "depth" => return Err(format!("{}: depth must be 1..10", path.display())),
                    "ndiv" => return Err(format!("{}: ndiv must be 60..82", path.display())),
                    "core_mhz" => return Err(format!("{}: core_mhz must be 0 or {CORE_MIN_MHZ}..{CORE_MAX_MHZ}", path.display())),
                    "power_w" => return Err(format!("{}: power_w must be 0 or 100..400", path.display())),
                    "max_temp" => return Err(format!("{}: max_temp must be {MIN_TEMP}..{MAX_TEMP}", path.display())),
                    "max_mem_temp" => {
                        return Err(format!("{}: max_mem_temp must be {MIN_TEMP}..{MAX_MEM_TEMP}", path.display()))
                    }
                    other => return Err(format!("{}: unknown setting '{other}'", path.display())),
                }
            }
            dbg(&format!(
                "config {}: ndiv={} core_mhz={} power_w={} max_temp={} max_mem_temp={} profile={} depth={}",
                path.display(), cfg.ndiv, cfg.core_mhz, cfg.power_w, cfg.max_temp, cfg.max_mem_temp, cfg.profile.key(), cfg.depth
            ));
            Ok(cfg)
        }

        fn text(&self, note: &str) -> String {
            format!(
                "# RunV100 settings{note}\r\n{CONFIG_HELP}ndiv={}\r\n\
                 # core_mhz: NVIDIA application clock for the core, 0 = leave alone.\r\n\
                 # V100 PCIe allows up to 1380; stock is 1230.\r\n\
                 core_mhz={}\r\n\
                 # power_w: board power limit in W, 0 = leave alone (V100 PCIe stock 250).\r\n\
                 power_w={}\r\n\
                 # max_temp: the optimizer's temperature limit in °C, {MIN_TEMP}..{MAX_TEMP}.\r\n\
                 max_temp={}\r\n\
                 # max_mem_temp: the optimizer's HBM2 temperature limit in °C, {MIN_TEMP}..{MAX_MEM_TEMP}.\r\n\
                 max_mem_temp={}\r\n\
                 # profile: what the optimizer tunes for: llm (chat, text generation),\r\n\
                 # balanced, training (training, fine-tuning, image generation),\r\n\
                 # or efficient (the most LLM work per watt: lower power, cooler).\r\n\
                 profile={}\r\n\
                 # depth: how long and finely the optimizer searches, 1 (fast) to 10 (slow, most in depth).\r\n\
                 depth={}\r\n",
                self.ndiv, self.core_mhz, self.power_w, self.max_temp, self.max_mem_temp, self.profile.key(), self.depth
            )
        }

        /// Writes the file (the old one becomes RunV100.cfg.bak).
        fn save(&self) -> io::Result<String> {
            let path = Self::path();
            if path.exists() {
                std::fs::copy(&path, path.with_extension("cfg.bak"))?;
            }
            std::fs::write(&path, self.text(&format!(" (written by the optimizer {})", timestamp())))?;
            Ok(path.display().to_string())
        }
    }

    fn mhz(ndiv: u32) -> String {
        let tenths = ndiv * 135;
        format!("{}.{}", tenths / 10, tenths % 10)
    }

    fn apply_args(ndiv: u32) -> Vec<String> {
        if ndiv == DEFAULT_NDIV {
            vec!["apply".into()]
        } else {
            vec!["apply".into(), "--ndiv".into(), ndiv.to_string()]
        }
    }

    // ======================================================================
    // Helper driver
    // ======================================================================

    fn driver_path() -> PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        Path::new(&root).join("System32\\drivers\\v100bar0.sys")
    }

    fn service_exists() -> bool {
        !matches!(sc(&["query", "v100bar0"]), Some((1060, _)))
    }

    fn install_driver() -> Result<(), String> {
        if DRIVER.is_empty() {
            return Err("this RunV100.exe was built without the helper driver (build it with build.ps1)".into());
        }
        let path = driver_path();
        if std::fs::read(&path).ok().as_deref() != Some(DRIVER) {
            say("Copying the helper driver...");
            sc(&["stop", "v100bar0"]);
            std::thread::sleep(Duration::from_secs(1));
            std::fs::write(&path, DRIVER).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        }
        let bin = path.display().to_string();
        if service_exists() {
            sc(&["config", "v100bar0", "binPath=", &bin, "start=", "demand"]);
        } else {
            say("Registering the helper service...");
            match sc(&["create", "v100bar0", "type=", "kernel", "start=", "demand", "error=", "normal",
                "binPath=", &bin, "DisplayName=", "V100 BAR0 helper (HBM clock)"]) {
                Some((0, _)) => {}
                Some((code, out)) => return Err(format!("sc create failed ({code}): {}", out.trim())),
                None => return Err("sc create did not finish".into()),
            }
        }
        say("Starting the helper driver...");
        match sc(&["start", "v100bar0"]) {
            Some((0, _)) | Some((1056, _)) => {
                say("Helper driver running.");
                Ok(())
            }
            Some((577, _)) => Err("Windows refused the helper's signature (577). Is test signing on and Secure Boot off?".into()),
            Some((code, out)) => Err(format!("the helper did not start ({code}): {}", out.trim())),
            None => Err("sc start did not finish".into()),
        }
    }

    // ======================================================================
    // Watchdog
    // ======================================================================

    fn watchdog_running() -> bool {
        let name = wide(MUTEX);
        let h = unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) };
        if h.is_null() {
            return false;
        }
        unsafe { CloseHandle(h) };
        true
    }

    fn stop_watchdog() {
        let name = wide(STOP_EVENT);
        let h = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if h.is_null() {
            return;
        }
        unsafe {
            SetEvent(h);
            CloseHandle(h);
        }
        let until = Instant::now() + Duration::from_secs(15);
        while watchdog_running() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(200));
        }
        say("Watchdog stopped.");
    }

    /// Arguments: `--watchdog <ndiv> (<gpu-id> <corrected>)...`
    fn start_watchdog(ndiv: u32, baseline: &[(String, Ecc)]) -> io::Result<()> {
        let exe = std::env::current_exe()?;
        let mut args = vec!["--watchdog".to_string(), ndiv.to_string()];
        for (id, e) in baseline {
            args.push(id.clone());
            args.push(e.corrected.to_string());
        }
        dbg(&format!("starting watchdog: {}", args.join(" ")));
        let spawn = |flags: u32| {
            Command::new(&exe)
                .args(&args)
                .creation_flags(flags)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        };
        let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        spawn(base | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(base))?;
        let until = Instant::now() + Duration::from_secs(10);
        while !watchdog_running() {
            if Instant::now() > until {
                return Err(io::Error::other("it did not come up within 10 s"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        say(&format!("ECC watchdog running (log: {}).", log_path().display()));
        Ok(())
    }

    fn watchdog(args: &[String]) -> i32 {
        let mutex_name = wide(MUTEX);
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
        if mutex.is_null() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return 0;
        }
        let event_name = wide(STOP_EVENT);
        let stop: HANDLE = unsafe { CreateEventW(std::ptr::null(), 1, 0, event_name.as_ptr()) };
        if stop.is_null() {
            wlog("watchdog: cannot create the stop event; restoring stock clocks");
            restore_with_retries(&mut |line| wlog(line));
            return 2;
        }

        let ndiv = args.first().cloned().unwrap_or_default();
        let mut last: Vec<(String, Ecc)> = args[1.min(args.len())..]
            .chunks(2)
            .filter_map(|pair| match pair {
                [id, corrected] => Some((
                    id.clone(),
                    Ecc { corrected: corrected.parse().ok()?, uncorrected: 0, pending: false },
                )),
                _ => None,
            })
            .collect();
        if last.is_empty() {
            wlog("watchdog: started without GPUs; restoring stock clocks");
            restore_with_retries(&mut |line| wlog(line));
            return 2;
        }
        wlog(&format!(
            "watchdog: NDIV {ndiv}, watching {}",
            last.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ")
        ));

        loop {
            if unsafe { WaitForSingleObject(stop, WATCH_MS) } == WAIT_OBJECT_0 {
                wlog("watchdog: stopped by RunV100");
                return 0;
            }
            for (id, before) in last.iter_mut() {
                let why = match read_ecc(id) {
                    None => Some(format!("ECC counters of {id} unreadable (nvidia-smi failed or hung)")),
                    Some(now) if now.corrected > before.corrected || now.uncorrected > 0 || now.pending => Some(format!(
                        "ECC change on {id}: corrected {} -> {}, uncorrected {}, pending retirement {}",
                        before.corrected, now.corrected, now.uncorrected, if now.pending { "yes" } else { "no" }
                    )),
                    Some(now) => {
                        *before = now;
                        None
                    }
                };
                if let Some(why) = why {
                    wlog(&format!("watchdog: {why}"));
                    let code = restore_with_retries(&mut |line| wlog(line));
                    reset_board_knobs(); // core clock and power limit back to default too
                    let result = if code == 0 { "restore succeeded" } else { "RESTORE FAILED: reboot to return stock clocks" };
                    set_tripped(&format!("{}: {why}. NDIV {ndiv} disabled ({result}).", timestamp()));
                    return 3;
                }
            }
        }
    }

    /// `restore`, retried: another RunV100 may hold the helper for a moment.
    fn restore_with_retries(say: &mut dyn FnMut(&str)) -> i32 {
        for attempt in 1..=10 {
            let (code, out) = run_cli(&["restore".into()], false);
            say(out.trim_end());
            if code == 0 {
                say("Stock clocks restored.");
                return 0;
            }
            say(&format!("restore attempt {attempt} exited {code}; retrying"));
            std::thread::sleep(Duration::from_secs(3));
        }
        say("RESTORE FAILED after 10 tries: the memory clock may still be raised. A reboot returns stock clocks.");
        4
    }

    // ======================================================================
    // nvidia-smi and child processes
    // ======================================================================

    #[derive(Clone, Copy, Debug)]
    struct Ecc {
        corrected: u64,
        uncorrected: u64,
        pending: bool,
    }

    fn find_v100s() -> Vec<String> {
        let Some((0, out)) = run_timed("nvidia-smi", &["--query-gpu=pci.bus_id,name", "--format=csv,noheader"], SMI_TIMEOUT)
        else {
            return Vec::new();
        };
        out.lines()
            .filter_map(|row| row.split_once(','))
            .filter(|(_, name)| name.contains("V100"))
            .map(|(id, _)| id.trim().to_string())
            .collect()
    }

    fn read_ecc(id: &str) -> Option<Ecc> {
        let q = "--query-gpu=ecc.errors.corrected.volatile.total,ecc.errors.uncorrected.volatile.total,retired_pages.pending";
        let (code, out) = run_timed("nvidia-smi", &[&format!("--id={id}"), q, "--format=csv,noheader,nounits"], SMI_TIMEOUT)?;
        if code != 0 {
            return None;
        }
        let fields: Vec<&str> = out.lines().next()?.split(',').map(str::trim).collect();
        if fields.len() < 3 {
            return None;
        }
        Some(Ecc {
            corrected: fields[0].parse().ok()?,
            uncorrected: fields[1].parse().ok()?,
            pending: fields[2].eq_ignore_ascii_case("yes"),
        })
    }

    /// Runs the v100-unlock tool built into this exe (`RunV100 --cli ...`) and
    /// waits for it: a clock change is never killed halfway. With `live`, each
    /// line appears in the window as it is printed.
    fn run_cli(args: &[String], live: bool) -> (i32, String) {
        dbg(&format!("$ v100-unlock {}", args.join(" ")));
        let child = Command::new(exe_path())
            .arg("--cli")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                let text = format!("cannot start the built-in tool: {e}");
                if live {
                    say(&text);
                }
                return (-1, text);
            }
        };
        let stderr = child.stderr.take();
        let err_thread = std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut s) = stderr {
                let _ = s.read_to_string(&mut text);
            }
            text
        });
        let mut all = String::new();
        if let Some(stdout) = child.stdout.take() {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if live {
                    say(&line);
                } else {
                    dbg(&line);
                }
                all.push_str(&line);
                all.push('\n');
            }
        }
        let err = err_thread.join().unwrap_or_default();
        if !err.trim().is_empty() {
            if live {
                say(err.trim_end());
            } else {
                dbg(err.trim_end());
            }
            all.push_str(&err);
        }
        let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
        dbg(&format!("exit {code}"));
        (code, all)
    }

    /// Runs a program without a window. `None` if it could not start or ran
    /// longer than `limit` (it is then killed). Logged to the debug log.
    fn run_timed(program: &str, args: &[&str], limit: Duration) -> Option<(i32, String)> {
        dbg(&format!("$ {program} {}", args.join(" ")));
        let mut child = match Command::new(program)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                dbg(&format!("cannot start: {e}"));
                return None;
            }
        };
        let mut stdout = child.stdout.take()?;
        let mut stderr = child.stderr.take()?;
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let until = Instant::now() + limit;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let out = reader.join().ok()?;
                    let code = status.code().unwrap_or(-1);
                    dbg(&format!("exit {code}: {}", out.trim()));
                    return Some((code, out));
                }
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(100)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    dbg(&format!("timed out after {} s, killed", limit.as_secs()));
                    return None;
                }
            }
        }
    }

    fn sc(args: &[&str]) -> Option<(i32, String)> {
        run_timed("sc.exe", args, Duration::from_secs(30))
    }

    fn reg(args: &[&str]) -> Option<(i32, String)> {
        run_timed("reg.exe", args, Duration::from_secs(15))
    }

    fn tripped() -> Option<String> {
        let (code, out) = reg(&["query", REG_KEY, "/v", "Tripped"])?;
        if code != 0 {
            return None;
        }
        let line = out.lines().find(|l| l.trim_start().starts_with("Tripped"))?;
        Some(line.split_once("REG_SZ").map_or(line, |(_, v)| v).trim().to_string())
    }

    fn set_tripped(why: &str) {
        reg(&["add", REG_KEY, "/v", "Tripped", "/t", "REG_SZ", "/d", why, "/f"]);
    }

    // ======================================================================
    // Files, time, strings
    // ======================================================================

    fn exe_path() -> PathBuf {
        std::env::current_exe().unwrap_or_else(|_| PathBuf::from("RunV100.exe"))
    }

    fn data_dir() -> PathBuf {
        let root = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
        let dir = Path::new(&root).join("V100Unlock");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn log_path() -> PathBuf {
        data_dir().join("runv100.log")
    }

    fn save_debug(name: &str) -> String {
        let path = data_dir().join(name);
        let text = ui().debug.clone();
        let _ = std::fs::write(&path, text);
        path.display().to_string()
    }

    fn system_time() -> SYSTEMTIME {
        let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut t) };
        t
    }

    fn timestamp() -> String {
        let t = system_time();
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    }

    fn file_stamp() -> String {
        let t = system_time();
        format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    }

    fn wlog(text: &str) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_path()) {
            for line in text.lines() {
                let _ = writeln!(f, "{}  {line}", timestamp());
            }
        }
    }

    fn fnv64(data: &[u8]) -> u64 {
        data.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3))
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn relaunch_elevated(args: &[String]) -> i32 {
        let Ok(exe) = std::env::current_exe() else { return 2 };
        let params: Vec<String> = args.iter().map(|a| format!("\"{}\"", a.replace('"', ""))).collect();
        let (verb, file, params) = (wide("runas"), wide(&exe.display().to_string()), wide(&params.join(" ")));
        let h = unsafe {
            ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), params.as_ptr(), std::ptr::null(), SW_SHOWNORMAL)
        };
        if h as usize <= 32 {
            let (text, title) = (wide("RunV100 needs Administrator rights."), wide("RunV100"));
            unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING) };
            return 2;
        }
        0
    }

    // ======================================================================
    // Window
    // ======================================================================

    const EM_SETSEL: u32 = 0x00B1;
    const EM_REPLACESEL: u32 = 0x00C2;
    const EM_SETLIMITTEXT: u32 = 0x00C5;
    const WM_PRINTCLIENT: u32 = 0x0318;
    const WM_DRAWITEM: u32 = 0x002B;
    const WM_CTLCOLOREDIT: u32 = 0x0133;
    const BS_OWNERDRAW: u32 = 0x000B;
    const ODS_SELECTED: u32 = 0x0001;
    const ODS_DISABLED: u32 = 0x0004;

    const ID_LOG: i32 = 11;
    const ID_COPY: i32 = 21;
    const ID_RESTORE: i32 = 22;
    const ID_UNINSTALL: i32 = 23;
    const ID_CLOSE: i32 = 24;

    // Layout at 96 dpi.
    const CW: i32 = 1330;
    const CH: i32 = 740;
    const HEADER_H: i32 = 132;
    const STEPS_Y: i32 = 144;
    const ROW_H: i32 = 26;
    const BANNER_Y: i32 = STEPS_Y + ROW_H * STEP_COUNT as i32 + 8;
    const BANNER_H: i32 = 104;
    const PROGRESS_Y: i32 = BANNER_Y + BANNER_H + 12;
    const LOG_Y: i32 = PROGRESS_Y + 18;
    const BUTTON_Y: i32 = CH - 48;

    // Dark palette.
    const BG: (u8, u8, u8) = (18, 20, 24);
    const HEADER_TOP: (u8, u8, u8) = (32, 35, 42);
    const HEADER_BOTTOM: (u8, u8, u8) = (20, 22, 27);
    const GOLD: (u8, u8, u8) = (201, 168, 106);
    const TEXT: (u8, u8, u8) = (232, 234, 237);
    const MUTED: (u8, u8, u8) = (138, 145, 156);
    const DIM: (u8, u8, u8) = (84, 90, 100);
    const GREEN: (u8, u8, u8) = (52, 199, 123);
    const RED: (u8, u8, u8) = (229, 83, 75);
    const BLUE: (u8, u8, u8) = (76, 141, 255);
    const AMBER: (u8, u8, u8) = (214, 154, 20);
    const LOG_BG: (u8, u8, u8) = (11, 13, 16);
    const LOG_TEXT: (u8, u8, u8) = (184, 192, 204);
    const BUTTON: (u8, u8, u8) = (42, 47, 56);
    const BUTTON_DOWN: (u8, u8, u8) = (58, 64, 75);

    struct Gdi {
        dpi: i32,
        title: usize,
        sub: usize,
        body: usize,
        bold: usize,
        mono: usize,
        small: usize,
        tiny: usize,
        /// 13 px body text, for a banner that does not fit at 15 px.
        fine: usize,
        header: usize,
        header_w: i32,
        header_h: i32,
        log_brush: usize,
    }
    static GDI: OnceLock<Gdi> = OnceLock::new();
    static CHILDREN: Mutex<Vec<(i32, usize)>> = Mutex::new(Vec::new());

    fn s(v: i32) -> i32 {
        let dpi = GDI.get().map_or(96, |g| g.dpi);
        v * dpi / 96
    }

    fn rgb(c: (u8, u8, u8)) -> u32 {
        c.0 as u32 | (c.1 as u32) << 8 | (c.2 as u32) << 16
    }

    fn font(px: i32, weight: i32, face: &str, dpi: i32) -> usize {
        let name = wide(face);
        unsafe { CreateFontW(-(px * dpi / 96), 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 5, 0, name.as_ptr()) as usize }
    }

    /// The card render: premultiplied BGRA with a u32 width/height header.
    fn header_bitmap(data: &[u8]) -> (usize, i32, i32) {
        let w = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as i32;
        let h = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as i32;
        let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = unsafe { CreateDIBSection(std::ptr::null_mut(), &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0) };
        if bmp.is_null() || bits.is_null() {
            return (0, 0, 0);
        }
        let pixels = &data[8..];
        let len = (w * h * 4) as usize;
        if pixels.len() >= len {
            unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, len) };
        }
        (bmp as usize, w, h)
    }

    fn gui(preview: Option<(&str, &str)>) -> i32 {
        let dpi = unsafe { GetDpiForSystem() } as i32;
        let (header, header_w, header_h) = header_bitmap(if dpi > 120 { HEADER_2X } else { HEADER_1X });
        let _ = GDI.set(Gdi {
            dpi,
            title: font(26, 700, "Segoe UI", dpi),
            sub: font(15, 400, "Segoe UI", dpi),
            body: font(15, 400, "Segoe UI", dpi),
            bold: font(15, 600, "Segoe UI", dpi),
            mono: font(13, 400, "Consolas", dpi),
            small: font(12, 700, "Segoe UI", dpi),
            tiny: font(12, 400, "Segoe UI", dpi),
            fine: font(13, 400, "Segoe UI", dpi),
            header,
            header_w,
            header_h,
            log_brush: unsafe { CreateSolidBrush(rgb(LOG_BG)) } as usize,
        });
        let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
        // MAKEINTRESOURCEW(1): the icon group written by build.rs
        #[allow(clippy::manual_dangling_ptr)]
        let icon_id = 1usize as *const u16;
        let big = unsafe {
            LoadImageW(hinst, icon_id, IMAGE_ICON, GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON), 0)
        };
        let small = unsafe {
            LoadImageW(hinst, icon_id, IMAGE_ICON, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON), 0)
        };
        let class = wide("RunV100Window");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: big,
            hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: small,
        };
        unsafe { RegisterClassExW(&wc) };

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let ex = if preview.is_some() { WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE } else { 0 };
        let mut r = RECT { left: 0, top: 0, right: s(CW), bottom: s(CH) };
        unsafe { AdjustWindowRectEx(&mut r, style, 0, ex) };
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let (x, y) = if preview.is_some() {
            (-w - 200, 0)
        } else {
            unsafe { ((GetSystemMetrics(SM_CXSCREEN) - w) / 2, (GetSystemMetrics(SM_CYSCREEN) - h) / 2) }
        };
        let title = wide("RunV100 - Tesla V100 HBM2 unlock");
        let hwnd = unsafe {
            CreateWindowExW(ex, class.as_ptr(), title.as_ptr(), style, x, y, w, h,
                std::ptr::null_mut(), std::ptr::null_mut(), hinst, std::ptr::null())
        };
        if hwnd.is_null() {
            return 2;
        }
        dark_title_bar(hwnd);
        create_children(hwnd, hinst);
        MAIN_HWND.store(hwnd as usize, Ordering::Release);

        if let Some((path, mode)) = preview {
            PREVIEW.store(true, Ordering::Relaxed);
            manual_demo();
            demo_state(mode);
            unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            apply_update(hwnd);
            pump_for(Duration::from_millis(500));
            unsafe { RedrawWindow(hwnd, std::ptr::null(), std::ptr::null_mut(), RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN) };
            pump_for(Duration::from_millis(700));
            let ok = capture(hwnd, path);
            unsafe { DestroyWindow(hwnd) };
            return if ok { 0 } else { 2 };
        }

        unsafe {
            ShowWindow(hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(hwnd);
            SetTimer(hwnd, TIMER_ANIM, 33, None);
            SetTimer(hwnd, TIMER_COUNT, 1000, None);
        }
        apply_update(hwnd);
        std::thread::spawn(worker);
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        0
    }

    /// Dark title bar (Windows 11) in the header's colour.
    fn dark_title_bar(hwnd: HWND) {
        let on: i32 = 1;
        let caption = rgb(HEADER_TOP);
        let text = rgb(TEXT);
        unsafe {
            DwmSetWindowAttribute(hwnd, 20, &on as *const i32 as *const c_void, 4); // USE_IMMERSIVE_DARK_MODE
            DwmSetWindowAttribute(hwnd, 35, &caption as *const u32 as *const c_void, 4); // CAPTION_COLOR
            DwmSetWindowAttribute(hwnd, 36, &text as *const u32 as *const c_void, 4); // TEXT_COLOR
        }
    }

    fn create_children(parent: HWND, hinst: *mut c_void) {
        let g = GDI.get().expect("gdi");
        let make = |class: &str, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: i32, font: usize| {
            let (c, t) = (wide(class), wide(text));
            let hwnd = unsafe {
                CreateWindowExW(0, c.as_ptr(), t.as_ptr(), WS_CHILD | WS_VISIBLE | style,
                    s(x), s(y), s(w), s(h), parent, id as usize as _, hinst, std::ptr::null())
            };
            unsafe { SendMessageW(hwnd, WM_SETFONT, font, 1) };
            CHILDREN.lock().unwrap_or_else(|e| e.into_inner()).push((id, hwnd as usize));
            hwnd
        };
        let log_style = WS_VSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32;
        let log = make("EDIT", "", log_style, 21, LOG_Y + 1, LW - 42, BUTTON_Y - LOG_Y - 18, ID_LOG, g.mono);
        unsafe {
            SendMessageW(log, EM_SETLIMITTEXT, 0x7FFF_FFFE, 0);
            let theme = wide("DarkMode_Explorer");
            SetWindowTheme(log, theme.as_ptr(), std::ptr::null());
        }
        let button = BS_OWNERDRAW | WS_TABSTOP;
        make("BUTTON", "Copy debug log", button, 20, BUTTON_Y, 150, 34, ID_COPY, g.bold);
        make("BUTTON", "Restore stock", button, 180, BUTTON_Y, 130, 34, ID_RESTORE, g.bold);
        make("BUTTON", "Uninstall", button, 320, BUTTON_Y, 110, 34, ID_UNINSTALL, g.bold);
        make("BUTTON", "Close", button, CW - 130, BUTTON_Y, 110, 34, ID_CLOSE, g.bold);
        create_lab_controls(&make, g);
    }

    fn child(id: i32) -> HWND {
        CHILDREN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(i, _)| *i == id)
            .map_or(std::ptr::null_mut(), |(_, h)| *h as HWND)
    }

    /// Moves state from `UI` into the controls and repaints.
    fn apply_update(hwnd: HWND) {
        let (new_log, busy, menu, fail) = {
            let mut u = ui();
            (std::mem::take(&mut u.new_log), u.busy, u.menu, u.banner == BannerKind::Fail)
        };
        if !new_log.is_empty() {
            let log = child(ID_LOG);
            let text = wide(&new_log);
            unsafe {
                let len = GetWindowTextLengthW(log) as usize;
                SendMessageW(log, EM_SETSEL, len, len as isize);
                SendMessageW(log, EM_REPLACESEL, 0, text.as_ptr() as isize);
            }
        }
        unsafe {
            ShowWindow(child(ID_COPY), if fail { SW_SHOW } else { SW_HIDE });
            ShowWindow(child(ID_RESTORE), if menu { SW_SHOW } else { SW_HIDE });
            ShowWindow(child(ID_UNINSTALL), if menu { SW_SHOW } else { SW_HIDE });
            EnableWindow(child(ID_CLOSE), (!busy) as i32);
            InvalidateRect(child(ID_CLOSE), std::ptr::null(), 0);
            let r = RECT { left: 0, top: 0, right: s(LW), bottom: s(LOG_Y) };
            InvalidateRect(hwnd, &r, 0);
        }
        apply_lab_update(hwnd);
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_APP_UPDATE => {
                apply_update(hwnd);
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                // draw off screen, then copy in one go: no flicker, no half frames
                let (w, h) = (s(CW), s(CH));
                let mem = CreateCompatibleDC(hdc);
                let bmp = CreateCompatibleBitmap(hdc, w, h);
                let old = SelectObject(mem, bmp);
                paint(mem);
                BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old);
                DeleteObject(bmp);
                DeleteDC(mem);
                EndPaint(hwnd, &ps);
                0
            }
            WM_PRINTCLIENT => {
                paint(wparam as HDC);
                0
            }
            WM_TIMER => {
                lab_timer(hwnd, wparam);
                0
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
                let hdc = wparam as HDC;
                let lab_edit = lparam as HWND == child(ID_TEMP) || lparam as HWND == child(ID_HBM);
                SetTextColor(hdc, rgb(if lab_edit { TEXT } else { LOG_TEXT }));
                SetBkColor(hdc, rgb(LOG_BG));
                GDI.get().map_or(0, |g| g.log_brush as LRESULT)
            }
            WM_DRAWITEM => {
                // draw off screen, then copy in one go, as in WM_PAINT
                let item = &*(lparam as *const DRAWITEMSTRUCT);
                let r = item.rcItem;
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                let mem = CreateCompatibleDC(item.hDC);
                let bmp = CreateCompatibleBitmap(item.hDC, w, h);
                let old = SelectObject(mem, bmp);
                let mut off = *item;
                off.hDC = mem;
                off.rcItem = RECT { left: 0, top: 0, right: w, bottom: h };
                if !GDI.get().is_some_and(|g| draw_lab_button(&off, g)) {
                    draw_button(&off);
                }
                BitBlt(item.hDC, r.left, r.top, w, h, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old);
                DeleteObject(bmp);
                DeleteDC(mem);
                1
            }
            WM_COMMAND => {
                if lab_command(hwnd, (wparam & 0xFFFF) as i32, ((wparam >> 16) & 0xFFFF) as u32) {
                    apply_update(hwnd);
                    return 0;
                }
                match (wparam & 0xFFFF) as i32 {
                    ID_COPY => copy_debug(hwnd),
                    ID_RESTORE => send_choice(Choice::Restore),
                    ID_UNINSTALL => {
                        let (text, title) = (
                            wide("Restore stock clocks, stop the watchdog and remove the helper driver?"),
                            wide("RunV100"),
                        );
                        if MessageBoxW(hwnd, text.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES {
                            send_choice(Choice::Uninstall);
                        }
                    }
                    ID_CLOSE => {
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                if ui().busy {
                    let running = matches!(ui().lab.mode, LabMode::Bench | LabMode::Optimize);
                    let msg = if running {
                        "Please wait: RunV100 is still working.\n\nTo end the benchmark or optimizer early, press Stop: it puts stock settings back first."
                    } else {
                        "Please wait: RunV100 is still working."
                    };
                    let (text, title) = (wide(msg), wide("RunV100"));
                    MessageBoxW(hwnd, text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION);
                } else {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// Dark rounded buttons. Close is gold when it can be pressed; Copy debug
    /// log is red because it only appears after a failure.
    fn draw_button(item: &DRAWITEMSTRUCT) {
        let g = GDI.get().expect("gdi");
        let hdc = item.hDC;
        let r = item.rcItem;
        let id = item.CtlID as i32;
        let down = item.itemState & ODS_SELECTED != 0;
        let disabled = item.itemState & ODS_DISABLED != 0;
        let (face, border, ink) = match id {
            _ if disabled => (BUTTON, BUTTON, DIM),
            ID_CLOSE => (if down { (170, 140, 86) } else { GOLD }, GOLD, (20, 18, 14)),
            ID_COPY => (if down { (92, 38, 36) } else { (70, 30, 30) }, RED, (255, 190, 186)),
            _ => (if down { BUTTON_DOWN } else { BUTTON }, (70, 76, 88), TEXT),
        };
        fill(hdc, r, rgb(BG));
        rounded(hdc, r, s(10), rgb(face), rgb(border));
        let mut buf = [0u16; 64];
        let n = unsafe { GetWindowTextW(item.hwndItem, buf.as_mut_ptr(), buf.len() as i32) };
        let label = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        text(hdc, &label, r, g.bold, rgb(ink), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }

    fn send_choice(choice: Choice) {
        if manual().saving {
            return; // a Save is changing the cards: Restore/Uninstall wait for it
        }
        if let Some(tx) = CHOICE.lock().unwrap_or_else(|e| e.into_inner()).take() {
            update(|u| {
                u.busy = true;
                u.menu = false;
            });
            let _ = tx.send(choice);
        }
    }

    fn copy_debug(hwnd: HWND) {
        let (text, file) = {
            let u = ui();
            (u.debug.clone(), u.debug_file.clone())
        };
        let data = wide(&text);
        let ok = unsafe {
            let mut ok = false;
            if OpenClipboard(hwnd) != 0 {
                EmptyClipboard();
                let mem = GlobalAlloc(0x0002, data.len() * 2); // GMEM_MOVEABLE
                if !mem.is_null() {
                    let p = GlobalLock(mem) as *mut u16;
                    if !p.is_null() {
                        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
                        GlobalUnlock(mem);
                        ok = !SetClipboardData(13, mem).is_null(); // CF_UNICODETEXT
                    }
                }
                CloseClipboard();
            }
            ok
        };
        let msg = if ok {
            format!("The debug log is on the clipboard. Paste it into your message.\n\nIt is also saved at:\n{file}")
        } else {
            format!("Could not use the clipboard. The debug log is saved at:\n{file}")
        };
        let (m, t) = (wide(&msg), wide("RunV100"));
        unsafe { MessageBoxW(hwnd, m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONINFORMATION) };
    }

    fn fill(hdc: HDC, r: RECT, color: u32) {
        unsafe {
            let b = CreateSolidBrush(color);
            FillRect(hdc, &r, b);
            DeleteObject(b);
        }
    }

    fn rounded(hdc: HDC, area: RECT, radius: i32, face: u32, border: u32) {
        unsafe {
            let pen = CreatePen(PS_SOLID, s(1).max(1), border);
            let brush = CreateSolidBrush(face);
            let (op, ob) = (SelectObject(hdc, pen), SelectObject(hdc, brush));
            RoundRect(hdc, area.left, area.top, area.right, area.bottom, radius, radius);
            SelectObject(hdc, op);
            SelectObject(hdc, ob);
            DeleteObject(pen);
            DeleteObject(brush);
        }
    }

    fn text(hdc: HDC, s_: &str, mut r: RECT, font: usize, color: u32, flags: u32) {
        // DrawTextW faults on an empty buffer, so there is nothing to draw then.
        if s_.is_empty() {
            return;
        }
        let mut w: Vec<u16> = OsStr::new(s_).encode_wide().collect();
        unsafe {
            SetBkMode(hdc, TRANSPARENT as i32);
            SelectObject(hdc, font as HGDIOBJ);
            SetTextColor(hdc, color);
            DrawTextW(hdc, w.as_mut_ptr(), w.len() as i32, &mut r, flags);
        }
    }

    /// Height of word-wrapped text in the width of `r`, with this font.
    fn text_height(hdc: HDC, s_: &str, r: RECT, font: usize) -> i32 {
        if s_.is_empty() {
            return 0;
        }
        let mut w: Vec<u16> = OsStr::new(s_).encode_wide().collect();
        let mut calc = RECT { bottom: r.top, ..r };
        unsafe {
            SelectObject(hdc, font as HGDIOBJ);
            DrawTextW(hdc, w.as_mut_ptr(), w.len() as i32, &mut calc, DT_LEFT | DT_WORDBREAK | DT_CALCRECT);
        }
        calc.bottom - calc.top
    }

    fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT { left: s(l), top: s(t), right: s(r), bottom: s(b) }
    }

    fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: i32, of: i32) -> (u8, u8, u8) {
        let m = |x: u8, y: u8| (x as i32 + (y as i32 - x as i32) * t / of) as u8;
        (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
    }

    fn paint(hdc: HDC) {
        let g = GDI.get().expect("gdi");
        let u = ui();
        fill(hdc, rect(0, 0, CW, CH), rgb(BG));

        // header: dark gradient, the card on its glow, title, thin gold rule
        for i in 0..HEADER_H {
            fill(hdc, rect(0, i, CW, i + 1), rgb(mix(HEADER_TOP, HEADER_BOTTOM, i, HEADER_H)));
        }
        fill(hdc, rect(0, HEADER_H - 2, CW, HEADER_H), rgb(GOLD));
        if g.header != 0 {
            unsafe {
                let mem = CreateCompatibleDC(hdc);
                let old = SelectObject(mem, g.header as HGDIOBJ);
                let blend = BLENDFUNCTION { BlendOp: 0, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: 1 };
                AlphaBlend(hdc, s(14), s(14), s(190), s(104), mem, 0, 0, g.header_w, g.header_h, blend);
                SelectObject(mem, old);
                DeleteDC(mem);
            }
        }
        text(hdc, "Tesla V100 HBM2 Unlock", rect(222, 28, CW - 16, 66), g.title, rgb(TEXT), DT_SINGLELINE | DT_LEFT);
        let sub = if u.subtitle.is_empty() { "Starting..." } else { u.subtitle.as_str() };
        text(hdc, sub, rect(224, 68, CW - 16, 92), g.sub, rgb(MUTED), DT_SINGLELINE | DT_LEFT);
        let cards = if u.cards.is_empty() { "Tesla V100" } else { u.cards.as_str() };
        text(hdc, cards, rect(224, 92, CW - 16, 114), g.sub, rgb(GOLD), DT_SINGLELINE | DT_LEFT);

        // steps
        for (i, (label, st, detail)) in u.steps.iter().enumerate() {
            let y = STEPS_Y + i as i32 * ROW_H;
            if *st == St::Busy {
                rounded(hdc, rect(16, y, LW - 16, y + ROW_H - 2), s(8), rgb((26, 36, 54)), rgb((26, 36, 54)));
            }
            marker(hdc, s(26), s(y + 4), s(17), *st);
            let (font, color) = match st {
                St::Busy => (g.bold, TEXT),
                St::Wait | St::Skip => (g.body, DIM),
                St::Fail => (g.bold, RED),
                St::Ok => (g.body, TEXT),
            };
            text(hdc, label, rect(56, y + 3, 400, y + ROW_H), font, rgb(color), DT_SINGLELINE | DT_LEFT);
            let detail = if *st == St::Busy && detail.is_empty() { "working..." } else { detail.as_str() };
            let dcolor = match st {
                St::Fail => RED,
                St::Busy => BLUE,
                _ => MUTED,
            };
            text(hdc, detail, rect(400, y + 3, LW - 26, y + ROW_H), g.body, rgb(dcolor), DT_SINGLELINE | DT_RIGHT | DT_END_ELLIPSIS);
        }

        // result banner
        let colors = match u.banner {
            BannerKind::None => None,
            BannerKind::Pass => Some(((16, 41, 28), GREEN, (111, 227, 154))),
            BannerKind::Fail => Some(((46, 20, 22), RED, (255, 138, 132))),
            BannerKind::Info => Some(((44, 36, 18), AMBER, (242, 196, 106))),
        };
        if let Some((bg, border, fg)) = colors {
            rounded(hdc, rect(20, BANNER_Y, LW - 20, BANNER_Y + BANNER_H), s(14), rgb(bg), rgb(border));
            fill(hdc, rect(20, BANNER_Y + 10, 24, BANNER_Y + BANNER_H - 10), rgb(border));
            text(hdc, &u.banner_title, rect(38, BANNER_Y + 10, 130, BANNER_Y + 50), g.title, rgb(border), DT_SINGLELINE | DT_LEFT);
            // the largest font at which the whole text fits the box
            let area = rect(132, BANNER_Y + 8, LW - 32, BANNER_Y + BANNER_H - 6);
            let font = [g.body, g.fine, g.tiny]
                .into_iter()
                .find(|&f| text_height(hdc, &u.banner_text, area, f) <= area.bottom - area.top)
                .unwrap_or(g.tiny);
            text(hdc, &u.banner_text, area, font, rgb(fg), DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS);
        }

        // progress bar
        let track = rect(20, PROGRESS_Y, LW - 20, PROGRESS_Y + 6);
        rounded(hdc, track, s(6), rgb((38, 42, 50)), rgb((38, 42, 50)));
        let width = (track.right - track.left) * u.progress.min(100) as i32 / 100;
        if width > s(6) {
            let bar = match u.banner {
                BannerKind::Fail => RED,
                BannerKind::Info => AMBER,
                BannerKind::Pass => GREEN,
                BannerKind::None => GOLD,
            };
            rounded(hdc, RECT { left: track.left, top: track.top, right: track.left + width, bottom: track.bottom }, s(6), rgb(bar), rgb(bar));
        }

        // frame around the log
        rounded(hdc, rect(20, LOG_Y, LW - 20, BUTTON_Y - 16), s(8), rgb(LOG_BG), rgb((44, 48, 56)));

        paint_lab(hdc, g, &u);
    }

    fn marker(hdc: HDC, x: i32, y: i32, d: i32, st: St) {
        let (fill_c, line_c) = match st {
            St::Wait => (BG, (58, 63, 72)),
            St::Skip => ((36, 40, 46), (36, 40, 46)),
            St::Busy => (BLUE, BLUE),
            St::Ok => (GREEN, GREEN),
            St::Fail => (RED, RED),
        };
        unsafe {
            let pen = CreatePen(PS_SOLID, s(2).max(1), rgb(line_c));
            let brush = CreateSolidBrush(rgb(fill_c));
            let (op, ob) = (SelectObject(hdc, pen), SelectObject(hdc, brush));
            Ellipse(hdc, x, y, x + d, y + d);
            SelectObject(hdc, op);
            SelectObject(hdc, ob);
            DeleteObject(pen);
            DeleteObject(brush);
            let ink = CreatePen(PS_SOLID, s(2).max(2), rgb(BG));
            let op = SelectObject(hdc, ink);
            let mut p = POINT { x: 0, y: 0 };
            match st {
                St::Ok => {
                    MoveToEx(hdc, x + d * 27 / 100, y + d * 52 / 100, &mut p);
                    LineTo(hdc, x + d * 43 / 100, y + d * 68 / 100);
                    LineTo(hdc, x + d * 74 / 100, y + d * 34 / 100);
                }
                St::Fail => {
                    MoveToEx(hdc, x + d * 32 / 100, y + d * 32 / 100, &mut p);
                    LineTo(hdc, x + d * 68 / 100, y + d * 68 / 100);
                    MoveToEx(hdc, x + d * 68 / 100, y + d * 32 / 100, &mut p);
                    LineTo(hdc, x + d * 32 / 100, y + d * 68 / 100);
                }
                St::Busy => {
                    let b = CreateSolidBrush(rgb(TEXT));
                    let ob = SelectObject(hdc, b);
                    Ellipse(hdc, x + d * 35 / 100, y + d * 35 / 100, x + d * 65 / 100, y + d * 65 / 100);
                    SelectObject(hdc, ob);
                    DeleteObject(b);
                }
                _ => {}
            }
            SelectObject(hdc, op);
            DeleteObject(ink);
        }
    }

    // ======================================================================
    // Preview (layout check without touching anything)
    // ======================================================================

    fn preview(args: &[String]) -> i32 {
        let path = args.first().map(String::as_str).unwrap_or("runv100-preview.bmp");
        let mode = args.get(1).map(String::as_str).unwrap_or("pass");
        gui(Some((path, mode)))
    }

    fn demo_state(mode: &str) {
        init_steps(78);
        let mut u = ui();
        u.subtitle = "Target 1053.0 MHz memory (NDIV 78)".into();
        u.cards = "Tesla V100-PCIE-32GB".into();
        let details = ["elevated", "on", "running", "1 card, ECC clean", "off", "off", "1053.0 MHz", "every 30 s", "off", "passed"];
        for (i, d) in details.iter().enumerate() {
            u.steps[i].1 = if *d == "off" { St::Skip } else { St::Ok };
            u.steps[i].2 = d.to_string();
        }
        if matches!(mode, "lab" | "bench" | "optimize" | "result") {
            demo_lab(mode, &mut u);
            let upto = match mode {
                "lab" => S_BENCH1,
                "bench" => S_BENCH1,
                "optimize" => S_OPT,
                _ => STEP_COUNT,
            };
            u.steps[S_BENCH1].2 = "742 GB/s · 91.3 TFLOPS".into();
            u.steps[S_BENCH1].1 = St::Ok;
            u.steps[S_OPT].2 = "AI score 111".into();
            u.steps[S_OPT].1 = St::Ok;
            u.steps[S_BENCH2].2 = "889 GB/s (+20%)".into();
            u.steps[S_BENCH2].1 = St::Ok;
            for step in u.steps.iter_mut().skip(upto) {
                step.1 = St::Wait;
                step.2.clear();
            }
            if upto < STEP_COUNT {
                u.steps[upto].1 = St::Busy;
                u.steps[upto].2 = if mode == "lab" { "choose at right, then Start".into() } else { String::new() };
                u.busy = true;
                u.progress = (upto * 100 / STEP_COUNT) as u32;
                u.new_log = "31:00.0: ECC this boot: 0 corrected, 0 uncorrected\r\n".into();
                if mode == "optimize" {
                    u.new_log.push_str("Optimizer: max 83 °C. Memory NDIV [65, 69, 72, 75, 78, 80, 82], core [1230, 1260, 1290, 1320, 1350, 1380] MHz\r\n\
                        Trial 1 (Stock): memory 877.5 MHz (NDIV 65), core 1230 MHz, 250 W\r\n  -> Pass: 742 GB/s, 91.3 TFLOPS, 66 °C, 221 W, score 100\r\n\
                        Trial 5 (Memory): memory 1080.0 MHz (NDIV 80), core 1230 MHz, 250 W\r\n  -> 31:00.0: copied data changed at word 18446\r\n  -> Errors: score 0\r\n\
                        Trial 6 (Core): memory 1053.0 MHz (NDIV 78), core 1290 MHz, 250 W\r\n");
                }
            } else {
                u.subtitle = "Optimized: memory 1053.0 MHz (NDIV 78), core 1290 MHz, 250 W".into();
                u.banner = BannerKind::Pass;
                u.banner_title = "PASS".into();
                u.banner_text = "HBM2 measured at 1053.0 MHz on 1 Tesla V100.\nMemory 742 -> 889 GB/s (+20%), tensor +6% -> AI score 114.\nECC clean, watchdog running. Safe to close this window.".into();
                u.progress = 100;
            }
            return;
        }
        u.lab.mode = LabMode::Off;
        u.lab.note = "Benchmark and optimizer are off for this run.".into();
        u.new_log = "31:00.0: ECC this boot: 0 corrected, 0 uncorrected\r\nFound V100-PCIE-32GB\r\n\
            31:00.0 · 877.5 MHz\r\n31:00.0 · 1053.0 MHz · locked in 0.2 ms\r\n31:00.0 · metered 1053.0 MHz\r\n\r\n\
            done: hbm 877.5 → 1053.0 MHz (+20%) · 1 card\r\n"
            .into();
        u.busy = false;
        match mode {
            "busy" => {
                for step in u.steps.iter_mut().skip(S_CLOCK) {
                    step.1 = St::Wait;
                    step.2.clear();
                }
                u.steps[S_CLOCK].1 = St::Busy;
                u.progress = 57;
                u.busy = true;
            }
            "fail" => {
                u.steps[S_CHECK].1 = St::Fail;
                u.steps[S_CHECK].2 = "failed".into();
                u.banner = BannerKind::Fail;
                u.banner_title = "FAIL".into();
                u.banner_text = "a card is not at NDIV 78: 31:00.0 · V100-PCIE-32GB · 877.5 MHz (NDIV 65)\nStock clocks were put back.\n\
                    Press \"Copy debug log\" and paste it to get help."
                    .into();
                u.progress = 86;
            }
            "pass-long" => {
                // the longest banner: a memory-at-stock lab run
                u.banner = BannerKind::Pass;
                u.banner_title = "PASS".into();
                u.banner_text = "Memory at stock (test signing is off). ECC clean.\nMemory 812 -> 412 GB/s (-49%), tensor -64% -> AI score 43.\n\
                                 The memory overclock needs test signing; it was left off.\n\
                                 Core clock and power last until reboot. Safe to close this window."
                    .into();
            }
            "active" => {
                u.subtitle = "Overclock active".into();
                u.banner = BannerKind::Pass;
                u.banner_title = "PASS".into();
                u.banner_text = "HBM2 measured at 1053.0 MHz on 1 Tesla V100.\nWatchdog running. Safe to close this window.".into();
                u.progress = 100;
                u.menu = true;
            }
            _ => {
                u.banner = BannerKind::Pass;
                u.banner_title = "PASS".into();
                u.banner_text = "HBM2 measured at 1053.0 MHz on 1 Tesla V100.\nECC clean, watchdog running. Safe to close this window.".into();
                u.progress = 100;
            }
        }
    }

    fn pump_for(d: Duration) {
        let until = Instant::now() + d;
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while Instant::now() < until {
            while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Renders the window into a 32-bit BMP file.
    fn capture(hwnd: HWND, path: &str) -> bool {
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        unsafe { GetWindowRect(hwnd, &mut r) };
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let mem = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, bmp);
            PrintWindow(hwnd, mem, 2); // PW_RENDERFULLCONTENT: what the screen would show
            SelectObject(mem, old);
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = w;
            info.bmiHeader.biHeight = h;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB;
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            let lines = GetDIBits(mem, bmp, 0, h as u32, pixels.as_mut_ptr() as *mut c_void, &mut info, DIB_RGB_COLORS);
            DeleteObject(bmp);
            DeleteDC(mem);
            ReleaseDC(std::ptr::null_mut(), screen);
            if lines == 0 {
                return false;
            }
            let mut file = Vec::with_capacity(pixels.len() + 54);
            file.extend_from_slice(b"BM");
            file.extend_from_slice(&((54 + pixels.len()) as u32).to_le_bytes());
            file.extend_from_slice(&0u32.to_le_bytes());
            file.extend_from_slice(&54u32.to_le_bytes());
            file.extend_from_slice(&40u32.to_le_bytes());
            file.extend_from_slice(&w.to_le_bytes());
            file.extend_from_slice(&h.to_le_bytes());
            file.extend_from_slice(&1u16.to_le_bytes());
            file.extend_from_slice(&32u16.to_le_bytes());
            file.extend_from_slice(&[0u8; 24]);
            file.extend_from_slice(&pixels);
            std::fs::write(path, file).is_ok()
        }
    }
}
