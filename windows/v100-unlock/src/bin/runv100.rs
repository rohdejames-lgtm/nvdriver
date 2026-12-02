//! `RunV100.exe`: one double-click after each reboot.
//!
//! 1. Asks for Administrator rights (UAC) if it does not have them.
//! 2. Checks Windows test signing; offers to turn it on (a reboot is then
//!    needed, which the user does).
//! 3. Installs and starts the embedded `v100bar0.sys` helper.
//! 4. Reads the V100s' ECC counters through `nvidia-smi` and refuses if this
//!    boot already has uncorrected errors or a pending page retirement.
//! 5. Optionally sets NVIDIA application clocks (`core_mhz` in RunV100.cfg).
//! 6. Raises the HBM2 memory clock (`ndiv` in RunV100.cfg, 78 = 1053 MHz).
//! 7. Leaves a hidden copy of itself running as an ECC watchdog: on the first
//!    new ECC error it restores stock clocks and blocks later runs until the
//!    user clears the trip flag.
//!
//! Running it again while the watchdog is active shows the status and offers
//! restore-to-stock and uninstall.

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
    use std::ffi::OsStr;
    use std::io::{self, BufRead, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, SYSTEMTIME, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, OpenMutexW, SetEvent, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    use v100_unlock::app;

    const DRIVER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/v100bar0.sys"));
    const MUTEX: &str = "Global\\V100HbmWatchdog";
    const STOP_EVENT: &str = "Global\\V100HbmStop";
    const REG_KEY: &str = "HKLM\\SOFTWARE\\V100Unlock";
    const STOCK_NDIV: u32 = 78;
    const WATCH_MS: u32 = 30_000;
    const SMI_TIMEOUT: Duration = Duration::from_secs(20);
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const EVENT_MODIFY_STATE: u32 = 0x0002;

    pub fn main() -> i32 {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.first().map(String::as_str) == Some("--watchdog") {
            return watchdog(&args[1..]);
        }
        if unsafe { IsUserAnAdmin() } == 0 {
            return relaunch_elevated(&args);
        }
        let code = interactive();
        pause("\nPress Enter to close.");
        code
    }

    // ---- interactive front end ---------------------------------------------

    fn interactive() -> i32 {
        println!("RunV100: Tesla V100 HBM2 memory-clock unlock\n");
        let cfg = match Config::load() {
            Ok(cfg) => cfg,
            Err(e) => {
                println!("{e}");
                return 2;
            }
        };

        if watchdog_running() {
            return already_running();
        }
        if !test_signing_on() {
            return offer_test_signing();
        }
        if let Some(why) = tripped() {
            println!("The ECC watchdog stopped the overclock earlier:\n  {why}\n");
            println!("Lower ndiv in {} before clearing this.", Config::path().display());
            if !ask("Clear the trip flag and continue? [y/N] ") {
                return 2;
            }
            reg(&["delete", REG_KEY, "/v", "Tripped", "/f"]);
        }
        if let Err(e) = install_driver() {
            println!("{e}");
            return 2;
        }

        let gpus = find_v100s();
        if gpus.is_empty() {
            println!("nvidia-smi lists no Tesla V100: nothing to do.");
            return 2;
        }
        let mut baseline = Vec::new();
        for id in &gpus {
            match read_ecc(id) {
                Some(e) if e.uncorrected > 0 || e.pending => {
                    println!("{id}: uncorrected ECC errors or a pending page retirement already this boot.");
                    println!("Staying at stock clocks. Reboot and try again with a lower ndiv.");
                    return 2;
                }
                Some(e) => {
                    println!("{id}: ECC this boot: {} corrected, 0 uncorrected", e.corrected);
                    baseline.push((id.clone(), e));
                }
                None => {
                    println!("{id}: cannot read ECC counters; refusing to overclock without the watchdog.");
                    return 2;
                }
            }
        }

        if cfg.core_mhz > 0 {
            for id in &gpus {
                let arg = format!("877,{}", cfg.core_mhz);
                match run_timed("nvidia-smi", &[&format!("--id={id}"), "-ac", &arg], SMI_TIMEOUT) {
                    Some((0, _)) => println!("{id}: core application clock {} MHz", cfg.core_mhz),
                    Some((_, out)) => println!("{id}: nvidia-smi -ac failed: {}", out.trim()),
                    None => println!("{id}: nvidia-smi -ac timed out"),
                }
            }
        }

        println!("\nRaising the memory clock to {} MHz (NDIV {}):\n", mhz(cfg.ndiv), cfg.ndiv);
        let code = app::main(&apply_args(cfg.ndiv));
        match code {
            0 => {}
            2 | 3 => {
                println!("\nThe clock was not changed (exit {code}); the cards are at their previous clock.");
                return code;
            }
            _ => {
                println!("\nThe run ended in an unknown state (exit {code}). Restoring stock clocks.");
                restore_with_retries(&mut |_| {});
                set_tripped(&format!("apply ended in an unknown state (exit {code})"));
                return code;
            }
        }

        match start_watchdog(cfg.ndiv, &baseline) {
            Ok(()) => {
                println!("\nDone. The ECC watchdog runs in the background (log: {}).", log_path().display());
                println!("You can close this window. Run RunV100 again for status, restore or uninstall.");
                0
            }
            Err(e) => {
                println!("\nCould not start the ECC watchdog ({e}). Restoring stock clocks.");
                restore_with_retries(&mut |_| {});
                2
            }
        }
    }

    fn already_running() -> i32 {
        println!("The overclock and its ECC watchdog are active.\n");
        app::main(&["status".to_string()]);
        println!("\n  R  restore stock clocks and stop the watchdog");
        println!("  U  uninstall (restore, stop the watchdog, remove the helper)");
        println!("  Enter  leave it running");
        let choice = prompt("> ").trim().to_ascii_uppercase();
        match choice.as_str() {
            "R" => {
                stop_watchdog();
                restore_with_retries(&mut |line| println!("{line}"))
            }
            "U" => uninstall(),
            _ => 0,
        }
    }

    fn uninstall() -> i32 {
        stop_watchdog();
        let mut code = 0;
        if service_exists() {
            sc(&["start", "v100bar0"]);
            code = restore_with_retries(&mut |line| println!("{line}"));
        }
        sc(&["stop", "v100bar0"]);
        sc(&["delete", "v100bar0"]);
        let _ = std::fs::remove_file(driver_path());
        reg(&["delete", REG_KEY, "/f"]);
        println!("Removed. Test signing is still on; to turn it off run");
        println!("  bcdedit /set testsigning off");
        println!("in an Administrator prompt and reboot.");
        code
    }

    fn offer_test_signing() -> i32 {
        println!("Windows test signing is off. The helper driver is signed with a local");
        println!("test certificate, so Windows loads it only with test signing on.");
        println!("(Secure Boot must be off; a \"Test Mode\" watermark appears on the desktop.)\n");
        if !ask("Turn test signing on now? [y/N] ") {
            return 2;
        }
        match run_timed("bcdedit", &["/set", "testsigning", "on"], Duration::from_secs(30)) {
            Some((0, _)) => {
                println!("\nTest signing is on from the next boot. Reboot, then run RunV100 again.");
                0
            }
            Some((_, out)) => {
                println!("\nbcdedit failed: {}", out.trim());
                2
            }
            None => {
                println!("\nbcdedit did not finish.");
                2
            }
        }
    }

    // ---- config ------------------------------------------------------------

    struct Config {
        ndiv: u32,
        core_mhz: u32,
    }

    impl Config {
        fn path() -> PathBuf {
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("RunV100.exe"));
            exe.with_file_name("RunV100.cfg")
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
            let mut cfg = Config { ndiv: STOCK_NDIV, core_mhz: 0 };
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let Some((key, value)) = line.split_once('=') else {
                    return Err(format!("{}: cannot read line '{line}'", path.display()));
                };
                let value: u32 = value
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
            println!("Settings ({}): ndiv={} ({} MHz), core_mhz={}", path.display(), cfg.ndiv, mhz(cfg.ndiv), cfg.core_mhz);
            Ok(cfg)
        }
    }

    fn mhz(ndiv: u32) -> String {
        let tenths = ndiv * 135;
        format!("{}.{}", tenths / 10, tenths % 10)
    }

    fn apply_args(ndiv: u32) -> Vec<String> {
        if ndiv == STOCK_NDIV {
            vec!["apply".into()]
        } else {
            vec!["apply".into(), "--ndiv".into(), ndiv.to_string()]
        }
    }

    // ---- driver --------------------------------------------------------------

    fn driver_path() -> PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        Path::new(&root).join("System32\\drivers\\v100bar0.sys")
    }

    fn service_exists() -> bool {
        !matches!(sc(&["query", "v100bar0"]), Some((1060, _)))
    }

    fn install_driver() -> Result<(), String> {
        if DRIVER.is_empty() {
            return Err("This RunV100.exe was built without the helper driver (build it with build.ps1).".into());
        }
        let path = driver_path();
        if std::fs::read(&path).ok().as_deref() != Some(DRIVER) {
            sc(&["stop", "v100bar0"]);
            std::thread::sleep(Duration::from_secs(1));
            std::fs::write(&path, DRIVER).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        }
        let bin = path.display().to_string();
        if service_exists() {
            sc(&["config", "v100bar0", "binPath=", &bin, "start=", "demand"]);
        } else {
            match sc(&["create", "v100bar0", "type=", "kernel", "start=", "demand", "error=", "normal",
                "binPath=", &bin, "DisplayName=", "V100 BAR0 helper (HBM clock)"]) {
                Some((0, _)) => {}
                Some((code, out)) => return Err(format!("sc create failed ({code}):\n{out}")),
                None => return Err("sc create did not finish".into()),
            }
        }
        match sc(&["start", "v100bar0"]) {
            Some((0, _)) | Some((1056, _)) => Ok(()),
            Some((577, _)) => Err("Windows refused the helper's signature (577). Is test signing on and Secure Boot off?".into()),
            Some((code, out)) => Err(format!("the helper did not start ({code}):\n{out}")),
            None => Err("sc start did not finish".into()),
        }
    }

    // ---- watchdog ------------------------------------------------------------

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
        println!("Watchdog stopped.");
    }

    /// Arguments: `--watchdog <ndiv> (<gpu-id> <corrected>)...`
    fn start_watchdog(ndiv: u32, baseline: &[(String, Ecc)]) -> io::Result<()> {
        let exe = std::env::current_exe()?;
        let mut args = vec!["--watchdog".to_string(), ndiv.to_string()];
        for (id, e) in baseline {
            args.push(id.clone());
            args.push(e.corrected.to_string());
        }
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
                return Err(io::Error::other("it did not come up"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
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
            log("watchdog: cannot create the stop event; restoring stock clocks");
            restore_with_retries(&mut |line| log(line));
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
            log("watchdog: started without GPUs; restoring stock clocks");
            restore_with_retries(&mut |line| log(line));
            return 2;
        }
        log(&format!(
            "watchdog: NDIV {ndiv}, watching {}",
            last.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ")
        ));

        loop {
            if unsafe { WaitForSingleObject(stop, WATCH_MS) } == WAIT_OBJECT_0 {
                log("watchdog: stopped by RunV100");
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
                    log(&format!("watchdog: {why}"));
                    let code = restore_with_retries(&mut |line| log(line));
                    let result = if code == 0 { "restore succeeded" } else { "RESTORE FAILED: reboot to return stock clocks" };
                    set_tripped(&format!("{}: {why}. NDIV {ndiv} disabled ({result}).", timestamp()));
                    return 3;
                }
            }
        }
    }

    /// `restore`, retried: another RunV100 may hold the helper for a moment.
    fn restore_with_retries(say: &mut dyn FnMut(&str)) -> i32 {
        for _ in 0..10 {
            let code = app::main(&["restore".to_string()]);
            if code == 0 {
                say("stock clocks restored");
                return 0;
            }
            std::thread::sleep(Duration::from_secs(3));
        }
        say("RESTORE FAILED after 10 tries: the memory clock may still be raised. A reboot returns stock clocks.");
        4
    }

    // ---- nvidia-smi ----------------------------------------------------------

    #[derive(Clone, Copy)]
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

    // ---- small helpers -------------------------------------------------------

    /// Runs a program without a window. `None` if it could not start or ran
    /// longer than `limit` (it is then killed).
    fn run_timed(program: &str, args: &[&str], limit: Duration) -> Option<(i32, String)> {
        let mut child = Command::new(program)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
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
                Ok(Some(status)) => return Some((status.code().unwrap_or(-1), reader.join().ok()?)),
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(100)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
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

    fn test_signing_on() -> bool {
        match reg(&["query", "HKLM\\SYSTEM\\CurrentControlSet\\Control", "/v", "SystemStartOptions"]) {
            Some((0, out)) => out.to_ascii_uppercase().contains("TESTSIGNING"),
            _ => false,
        }
    }

    fn log_path() -> PathBuf {
        let root = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
        Path::new(&root).join("V100Unlock").join("runv100.log")
    }

    fn timestamp() -> String {
        let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut t) };
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    }

    fn log(text: &str) {
        let path = log_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{}  {text}", timestamp());
        }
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
            println!("RunV100 needs Administrator rights (the UAC prompt was declined).");
            pause("Press Enter to close.");
            return 2;
        }
        0
    }

    fn prompt(text: &str) -> String {
        print!("{text}");
        let _ = io::stdout().flush();
        let mut line = String::new();
        let _ = io::stdin().lock().read_line(&mut line);
        line
    }

    fn ask(text: &str) -> bool {
        prompt(text).trim().eq_ignore_ascii_case("y")
    }

    fn pause(text: &str) {
        prompt(text);
    }
}
