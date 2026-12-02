//! `RunV100.exe`: one double-click after each reboot.
//!
//! A window shows each step as it happens:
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
//! Hidden modes: `--watchdog`, `--cli <v100-unlock args>` (used internally so
//! the tool's output can be streamed into the window) and
//! `--preview <file.bmp> <busy|pass|fail|active>` (renders the window to a
//! bitmap for checking the layout).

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
mod win {
    use std::ffi::{c_void, OsStr};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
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
    use windows_sys::Win32::UI::Controls::{InitCommonControlsEx, INITCOMMONCONTROLSEX};
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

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
    });
    static MAIN_HWND: AtomicUsize = AtomicUsize::new(0);
    static CHOICE: Mutex<Option<Sender<Choice>>> = Mutex::new(None);

    const WM_APP_UPDATE: u32 = WM_APP + 1;
    const STEP_COUNT: usize = 7;
    const S_ADMIN: usize = 0;
    const S_SIGN: usize = 1;
    const S_DRIVER: usize = 2;
    const S_ECC: usize = 3;
    const S_CLOCK: usize = 4;
    const S_WATCH: usize = 5;
    const S_CHECK: usize = 6;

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
            (format!("Raise HBM2 clock to {} MHz", mhz(ndiv)), St::Wait, String::new()),
            ("Start ECC watchdog".into(), St::Wait, String::new()),
            ("Final check".into(), St::Wait, String::new()),
        ];
    }

    fn ask(question: &str) -> bool {
        dbg(&format!("ask: {question}"));
        let (text, title) = (wide(question), wide("RunV100"));
        let answer = unsafe { MessageBoxW(hwnd(), text.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONQUESTION) };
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
                fail(S_ADMIN, &e, false);
                return;
            }
        };
        init_steps(cfg.ndiv);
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

    fn setup(cfg: &Config) -> Result<String, Failure> {
        // -- test signing
        step(S_SIGN, St::Busy, "");
        let options = reg(&["query", "HKLM\\SYSTEM\\CurrentControlSet\\Control", "/v", "SystemStartOptions"]);
        dbg(&format!("SystemStartOptions: {:?}", options));
        let on = matches!(&options, Some((0, out)) if out.to_ascii_uppercase().contains("TESTSIGNING"));
        if !on {
            step(S_SIGN, St::Fail, "off");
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
                "RunV100 needs test signing. Nothing was changed."
            };
            for i in S_DRIVER..STEP_COUNT {
                step(i, St::Skip, "");
            }
            banner(BannerKind::Info, "Reboot needed", msg);
            return Err((usize::MAX, String::new(), false));
        }
        step(S_SIGN, St::Ok, "on");

        // -- trip flag from an earlier watchdog run
        if let Some(why) = tripped() {
            say(&format!("The ECC watchdog stopped the overclock earlier:\n  {why}"));
            if !ask(&format!(
                "The ECC watchdog stopped the overclock earlier:\n\n{why}\n\nConsider a lower ndiv in RunV100.cfg first.\n\nClear this and continue?"
            )) {
                for i in S_DRIVER..STEP_COUNT {
                    step(i, St::Skip, "");
                }
                banner(BannerKind::Info, "Stopped", "The trip flag was kept. The card stays at stock clocks.");
                return Err((usize::MAX, String::new(), false));
            }
            reg(&["delete", REG_KEY, "/v", "Tripped", "/f"]);
        }

        // -- helper driver
        step(S_DRIVER, St::Busy, "installing");
        install_driver().map_err(|e| (S_DRIVER, e, false))?;
        step(S_DRIVER, St::Ok, "running");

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
            return Err((S_ECC, "nvidia-smi lists no Tesla V100 (or nvidia-smi did not answer)".into(), false));
        }
        let mut baseline = Vec::new();
        for id in &gpus {
            match read_ecc(id) {
                Some(e) if e.uncorrected > 0 || e.pending => {
                    return Err((S_ECC, format!(
                        "{id}: uncorrected ECC errors or a pending page retirement already this boot. Reboot, then try a lower ndiv."
                    ), false));
                }
                Some(e) => {
                    say(&format!("{id}: ECC this boot: {} corrected, 0 uncorrected", e.corrected));
                    baseline.push((id.clone(), e));
                }
                None => return Err((S_ECC, format!("{id}: cannot read the ECC counters"), false)),
            }
        }
        step(S_ECC, St::Ok, &format!("{} card{}, ECC clean", gpus.len(), if gpus.len() == 1 { "" } else { "s" }));

        // -- clocks
        step(S_CLOCK, St::Busy, "");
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
        let code = run_cli(&apply_args(cfg.ndiv), true).0;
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
        step(S_CLOCK, St::Ok, &format!("{} MHz", mhz(cfg.ndiv)));

        // -- watchdog
        step(S_WATCH, St::Busy, "");
        start_watchdog(cfg.ndiv, &baseline).map_err(|e| (S_WATCH, format!("the watchdog did not start: {e}"), true))?;
        step(S_WATCH, St::Ok, "every 30 s");

        // -- final check
        step(S_CHECK, St::Busy, "");
        let summary = final_check(Some(cfg.ndiv), &baseline).map_err(|e| (S_CHECK, e, true))?;
        step(S_CHECK, St::Ok, "passed");
        Ok(format!("{summary}\nECC clean, watchdog running. Safe to close this window."))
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
                Some(now) if now.corrected > before.corrected || now.uncorrected > 0 || now.pending => {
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
            say("Putting stock clocks back...");
            stop_watchdog();
            let code = restore_with_retries(&mut |line| say(line));
            text.push_str(if code == 0 {
                "\nStock clocks were put back."
            } else {
                "\nRESTORE FAILED: reboot to return stock clocks."
            });
        }
        let path = save_debug(&format!("debug-{}.txt", file_stamp()));
        update(|u| u.debug_file = path.clone());
        text.push_str(&format!("\nPress \"Copy debug log\" and paste it to get help. Saved to {path}"));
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
                banner(BannerKind::Fail, "FAIL", &format!("{e}\nUse Restore stock, then Copy debug log. Saved to {path}"));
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
        if code == 0 {
            let what = match choice {
                Choice::Restore => "Stock clocks restored (877.5 MHz).",
                Choice::Uninstall => "Restored and removed. Test signing is still on: run 'bcdedit /set testsigning off' as Administrator and reboot if you no longer need it.",
            };
            banner(BannerKind::Pass, "DONE", &format!("{what}\nSafe to close this window."));
        } else {
            let path = save_debug(&format!("debug-{}.txt", file_stamp()));
            update(|u| u.debug_file = path.clone());
            banner(BannerKind::Fail, "FAIL", &format!("Restore did not succeed. Reboot to return stock clocks.\nSaved to {path}"));
        }
        update(|u| u.busy = false);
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

    struct Config {
        ndiv: u32,
        core_mhz: u32,
    }

    impl Config {
        fn path() -> PathBuf {
            exe_path().with_file_name("RunV100.cfg")
        }

        fn load() -> Result<Config, String> {
            let path = Self::path();
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(_) => {
                    let default = "# RunV100 settings\r\n\
                        # ndiv: HBM2 clock = 13.5 MHz x ndiv. 65 = stock 877 MHz, 72 = 972,\r\n\
                        # 75 = 1012, 78 = 1053 (+20%), 80 = 1080, 82 = 1107. Allowed 66..82.\r\n\
                        ndiv=78\r\n\
                        # core_mhz: NVIDIA application clock for the core, 0 = leave alone.\r\n\
                        # V100 PCIe allows up to 1380; stock is 1230.\r\n\
                        core_mhz=0\r\n";
                    let _ = std::fs::write(&path, default);
                    default.to_string()
                }
            };
            let mut cfg = Config { ndiv: DEFAULT_NDIV, core_mhz: 0 };
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let Some((key, value)) = line.split_once('=') else {
                    return Err(format!("{}: cannot read line '{line}'", path.display()));
                };
                let value: u32 = value
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .map_err(|_| format!("{}: '{line}' is not a number", path.display()))?;
                match key.trim() {
                    "ndiv" if (66..=82).contains(&value) => cfg.ndiv = value,
                    "core_mhz" if value == 0 || (877..=1380).contains(&value) => cfg.core_mhz = value,
                    "ndiv" => return Err(format!("{}: ndiv must be 66..82", path.display())),
                    "core_mhz" => return Err(format!("{}: core_mhz must be 0 or 877..1380", path.display())),
                    other => return Err(format!("{}: unknown setting '{other}'", path.display())),
                }
            }
            dbg(&format!("config {}: ndiv={} core_mhz={}", path.display(), cfg.ndiv, cfg.core_mhz));
            Ok(cfg)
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

    const ID_LOG: i32 = 11;
    const ID_PROGRESS: i32 = 12;
    const ID_COPY: i32 = 21;
    const ID_RESTORE: i32 = 22;
    const ID_UNINSTALL: i32 = 23;
    const ID_CLOSE: i32 = 24;

    // Layout at 96 dpi.
    const CW: i32 = 660;
    const CH: i32 = 680;
    const HEADER_H: i32 = 128;
    const STEPS_Y: i32 = 140;
    const ROW_H: i32 = 30;
    const BANNER_Y: i32 = STEPS_Y + ROW_H * STEP_COUNT as i32 + 8;
    const BANNER_H: i32 = 74;
    const PROGRESS_Y: i32 = BANNER_Y + BANNER_H + 10;
    const LOG_Y: i32 = PROGRESS_Y + 20;
    const BUTTON_Y: i32 = CH - 44;

    struct Gdi {
        dpi: i32,
        title: usize,
        sub: usize,
        body: usize,
        bold: usize,
        mono: usize,
        header: usize,
        header_w: i32,
        header_h: i32,
    }
    static GDI: OnceLock<Gdi> = OnceLock::new();
    static CHILDREN: Mutex<Vec<(i32, usize)>> = Mutex::new(Vec::new());

    fn s(v: i32) -> i32 {
        let dpi = GDI.get().map_or(96, |g| g.dpi);
        v * dpi / 96
    }

    fn rgb(r: u8, g: u8, b: u8) -> u32 {
        r as u32 | (g as u32) << 8 | (b as u32) << 16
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
            header,
            header_w,
            header_h,
        });
        unsafe {
            let icc = INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: 0x0000_0020, // ICC_PROGRESS_CLASS
            };
            InitCommonControlsEx(&icc);
        }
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
            hbrBackground: unsafe { GetStockObject(WHITE_BRUSH) },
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
        create_children(hwnd, hinst);
        MAIN_HWND.store(hwnd as usize, Ordering::Release);

        if let Some((path, mode)) = preview {
            demo_state(mode);
            unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            apply_update(hwnd);
            pump_for(Duration::from_millis(800));
            let ok = capture(hwnd, path);
            unsafe { DestroyWindow(hwnd) };
            return if ok { 0 } else { 2 };
        }

        unsafe {
            ShowWindow(hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(hwnd);
        }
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

    fn create_children(parent: HWND, hinst: *mut c_void) {
        let g = GDI.get().expect("gdi");
        let make = |class: &str, text: &str, style: u32, ex: u32, x: i32, y: i32, w: i32, h: i32, id: i32, font: usize| {
            let (c, t) = (wide(class), wide(text));
            let hwnd = unsafe {
                CreateWindowExW(ex, c.as_ptr(), t.as_ptr(), WS_CHILD | WS_VISIBLE | style,
                    s(x), s(y), s(w), s(h), parent, id as usize as _, hinst, std::ptr::null())
            };
            unsafe { SendMessageW(hwnd, WM_SETFONT, font, 1) };
            CHILDREN.lock().unwrap_or_else(|e| e.into_inner()).push((id, hwnd as usize));
            hwnd
        };
        let progress = make("msctls_progress32", "", 0, 0, 20, PROGRESS_Y, CW - 40, 10, ID_PROGRESS, g.body);
        unsafe { SendMessageW(progress, 0x0406, 0, 100) }; // PBM_SETRANGE32
        let log_style = WS_VSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32;
        let log = make("EDIT", "", log_style, WS_EX_CLIENTEDGE, 20, LOG_Y, CW - 40, BUTTON_Y - LOG_Y - 12, ID_LOG, g.mono);
        unsafe { SendMessageW(log, EM_SETLIMITTEXT, 0x7FFF_FFFE, 0) };
        let button = BS_PUSHBUTTON as u32 | WS_TABSTOP;
        make("BUTTON", "Copy debug log", button, 0, 20, BUTTON_Y, 140, 30, ID_COPY, g.body);
        make("BUTTON", "Restore stock", button, 0, 170, BUTTON_Y, 120, 30, ID_RESTORE, g.body);
        make("BUTTON", "Uninstall", button, 0, 300, BUTTON_Y, 100, 30, ID_UNINSTALL, g.body);
        make("BUTTON", "Close", button, 0, CW - 120, BUTTON_Y, 100, 30, ID_CLOSE, g.body);
    }

    fn child(id: i32) -> HWND {
        CHILDREN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(i, _)| *i == id)
            .map_or(std::ptr::null_mut(), |(_, h)| *h as HWND)
    }

    /// Moves state from `UI` into the controls.
    fn apply_update(hwnd: HWND) {
        let (new_log, progress, busy, menu, fail) = {
            let mut u = ui();
            (std::mem::take(&mut u.new_log), u.progress, u.busy, u.menu, u.banner == BannerKind::Fail)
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
            SendMessageW(child(ID_PROGRESS), 0x0402, progress as usize, 0); // PBM_SETPOS
            ShowWindow(child(ID_COPY), if fail { SW_SHOW } else { SW_HIDE });
            ShowWindow(child(ID_RESTORE), if menu { SW_SHOW } else { SW_HIDE });
            ShowWindow(child(ID_UNINSTALL), if menu { SW_SHOW } else { SW_HIDE });
            EnableWindow(child(ID_CLOSE), (!busy) as i32);
            let r = RECT { left: 0, top: 0, right: s(CW), bottom: s(PROGRESS_Y) };
            InvalidateRect(hwnd, &r, 1);
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_APP_UPDATE => {
                apply_update(hwnd);
                0
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                paint(hdc);
                EndPaint(hwnd, &ps);
                0
            }
            WM_CTLCOLORSTATIC => {
                // the read-only log: white, not dialog grey
                SetBkColor(wparam as HDC, rgb(255, 255, 255));
                GetStockObject(WHITE_BRUSH) as LRESULT
            }
            WM_COMMAND => {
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
                    let (text, title) = (wide("Please wait: RunV100 is still working."), wide("RunV100"));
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

    fn send_choice(choice: Choice) {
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

    fn text(hdc: HDC, s_: &str, mut r: RECT, font: usize, color: u32, flags: u32) {
        let mut w: Vec<u16> = OsStr::new(s_).encode_wide().collect();
        unsafe {
            SelectObject(hdc, font as HGDIOBJ);
            SetTextColor(hdc, color);
            DrawTextW(hdc, w.as_mut_ptr(), w.len() as i32, &mut r, flags);
        }
    }

    fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT { left: s(l), top: s(t), right: s(r), bottom: s(b) }
    }

    fn paint(hdc: HDC) {
        let g = GDI.get().expect("gdi");
        let u = ui();
        unsafe { SetBkMode(hdc, TRANSPARENT as i32) };

        // header: soft light gradient (like a product photo), card render, title
        for i in 0..HEADER_H {
            let t = i * 255 / HEADER_H;
            let c = (246 - t * 22 / 255) as u8;
            fill(hdc, rect(0, i, CW, i + 1), rgb(c, c, c.saturating_add(2)));
        }
        fill(hdc, rect(0, HEADER_H - 2, CW, HEADER_H), rgb(201, 176, 122));
        if g.header != 0 {
            unsafe {
                let mem = CreateCompatibleDC(hdc);
                let old = SelectObject(mem, g.header as HGDIOBJ);
                let blend = BLENDFUNCTION { BlendOp: 0, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: 1 };
                AlphaBlend(hdc, s(14), s(12), s(190), s(104), mem, 0, 0, g.header_w, g.header_h, blend);
                SelectObject(mem, old);
                DeleteDC(mem);
            }
        }
        text(hdc, "Tesla V100 HBM2 Unlock", rect(222, 26, CW - 16, 64), g.title, rgb(24, 26, 30), DT_SINGLELINE | DT_LEFT);
        let sub = if u.subtitle.is_empty() { "Starting..." } else { u.subtitle.as_str() };
        text(hdc, sub, rect(224, 66, CW - 16, 90), g.sub, rgb(92, 96, 104), DT_SINGLELINE | DT_LEFT);
        text(hdc, "Tesla V100-PCIE-32GB", rect(224, 90, CW - 16, 112), g.sub, rgb(150, 124, 70), DT_SINGLELINE | DT_LEFT);

        // steps
        for (i, (label, st, detail)) in u.steps.iter().enumerate() {
            let y = STEPS_Y + i as i32 * ROW_H;
            marker(hdc, s(28), s(y + 5), s(18), *st);
            let (font, color) = match st {
                St::Busy => (g.bold, rgb(20, 22, 26)),
                St::Wait | St::Skip => (g.body, rgb(150, 154, 160)),
                St::Fail => (g.bold, rgb(196, 48, 48)),
                St::Ok => (g.body, rgb(30, 32, 36)),
            };
            text(hdc, label, rect(58, y + 4, 420, y + ROW_H), font, color, DT_SINGLELINE | DT_LEFT);
            let detail = if *st == St::Busy && detail.is_empty() { "working..." } else { detail.as_str() };
            let dcolor = if *st == St::Fail { rgb(196, 48, 48) } else { rgb(110, 116, 124) };
            text(hdc, detail, rect(420, y + 4, CW - 24, y + ROW_H), g.body, dcolor, DT_SINGLELINE | DT_RIGHT);
        }

        // result banner
        let colors = match u.banner {
            BannerKind::None => None,
            BannerKind::Pass => Some((rgb(232, 246, 236), rgb(46, 160, 80), rgb(18, 98, 44))),
            BannerKind::Fail => Some((rgb(253, 236, 236), rgb(210, 66, 66), rgb(150, 30, 30))),
            BannerKind::Info => Some((rgb(255, 246, 224), rgb(214, 150, 20), rgb(120, 80, 0))),
        };
        if let Some((bg, border, fg)) = colors {
            unsafe {
                let pen = CreatePen(PS_SOLID, s(2), border);
                let brush = CreateSolidBrush(bg);
                let (op, ob) = (SelectObject(hdc, pen), SelectObject(hdc, brush));
                RoundRect(hdc, s(20), s(BANNER_Y), s(CW - 20), s(BANNER_Y + BANNER_H), s(12), s(12));
                SelectObject(hdc, op);
                SelectObject(hdc, ob);
                DeleteObject(pen);
                DeleteObject(brush);
            }
            text(hdc, &u.banner_title, rect(34, BANNER_Y + 8, 120, BANNER_Y + 48), g.title, fg, DT_SINGLELINE | DT_LEFT);
            text(hdc, &u.banner_text, rect(124, BANNER_Y + 8, CW - 32, BANNER_Y + BANNER_H - 4), g.body, fg,
                DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS);
        }
    }

    fn marker(hdc: HDC, x: i32, y: i32, d: i32, st: St) {
        let (fill_c, line_c) = match st {
            St::Wait => (rgb(255, 255, 255), rgb(190, 194, 200)),
            St::Skip => (rgb(226, 228, 232), rgb(200, 204, 210)),
            St::Busy => (rgb(52, 120, 220), rgb(52, 120, 220)),
            St::Ok => (rgb(46, 160, 80), rgb(46, 160, 80)),
            St::Fail => (rgb(210, 66, 66), rgb(210, 66, 66)),
        };
        unsafe {
            let pen = CreatePen(PS_SOLID, s(2).max(1), line_c);
            let brush = CreateSolidBrush(fill_c);
            let (op, ob) = (SelectObject(hdc, pen), SelectObject(hdc, brush));
            Ellipse(hdc, x, y, x + d, y + d);
            SelectObject(hdc, op);
            SelectObject(hdc, ob);
            DeleteObject(pen);
            DeleteObject(brush);
            let white = CreatePen(PS_SOLID, s(2).max(2), rgb(255, 255, 255));
            let op = SelectObject(hdc, white);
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
                    let b = CreateSolidBrush(rgb(255, 255, 255));
                    let ob = SelectObject(hdc, b);
                    Ellipse(hdc, x + d * 35 / 100, y + d * 35 / 100, x + d * 65 / 100, y + d * 65 / 100);
                    SelectObject(hdc, ob);
                    DeleteObject(b);
                }
                _ => {}
            }
            SelectObject(hdc, op);
            DeleteObject(white);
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
        let details = ["elevated", "on", "running", "1 card, ECC clean", "1053.0 MHz", "every 30 s", "passed"];
        for (i, d) in details.iter().enumerate() {
            u.steps[i].1 = St::Ok;
            u.steps[i].2 = d.to_string();
        }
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
                    Press \"Copy debug log\" and paste it to get help. Saved to C:\\ProgramData\\V100Unlock\\debug-20261202-120000.txt"
                    .into();
                u.progress = 86;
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
            PrintWindow(hwnd, mem, 2); // PW_RENDERFULLCONTENT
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
