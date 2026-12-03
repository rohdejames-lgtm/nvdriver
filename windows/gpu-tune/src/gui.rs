//! The window: three tabs (Tune, History, Manual) on plain Win32 controls.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::app::{self, Machine};
use crate::model::{Goal, Settings, Workload};
use crate::rig::Shared;
use crate::store::{self, Prefs, Run};
use crate::tune::{estimate_secs, Config};

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

// ---- control ids
const TAB: i32 = 90;
const LV: i32 = 100;
const GOAL_MAX: i32 = 101;
const GOAL_EFF: i32 = 102;
const WORKLOAD: i32 = 103;
const DEPTH: i32 = 104;
const DEPTH_LABEL: i32 = 105;
const ESTIMATE: i32 = 106;
const START: i32 = 107;
const STOP: i32 = 108;
const PROGRESS: i32 = 109;
const LIVE: i32 = 110;
const LOG: i32 = 111;
const RESET_EXIT: i32 = 113;
const NOTE: i32 = 114;
const USE_VOLT: i32 = 115;
const ALLOW_OVER: i32 = 116;
const HIST: i32 = 200;
const HIST_TEXT: i32 = 201;
const HIST_APPLY: i32 = 202;
const HIST_DELETE: i32 = 203;
const AUTO_APPLY: i32 = 204;
const HIST_STATUS: i32 = 205;
const M_CARD: i32 = 300;
const M_POWER: i32 = 301;
const M_CORE: i32 = 302;
const M_MEM: i32 = 303;
const M_CAP: i32 = 304;
const M_APPLY: i32 = 305;
const M_RESET: i32 = 306;
const M_INFO: i32 = 307;
const M_LIVE: i32 = 308;
const M_VALUES: i32 = 310; // + 0..3 value labels
const TIMER: usize = 1;
const TBM_GETPOS: u32 = 0x0400;
const TASK_NAME: &str = "GpuTune-ApplyAtStartup";

struct Ui {
    hwnd: usize,
    font: usize,
    scale: f64,
    /// controls per tab, for show/hide
    pages: [Vec<usize>; 3],
}

struct State {
    machine: Arc<Machine>,
    shared: Arc<Shared>,
    ui: Mutex<Ui>,
    running: AtomicBool,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    runs: Mutex<Vec<(std::path::PathBuf, Run)>>,
}

static STATE: OnceLock<State> = OnceLock::new();

fn st() -> &'static State {
    STATE.get().expect("state")
}

fn hwnd() -> HWND {
    st().ui.lock().unwrap().hwnd as HWND
}

fn item(id: i32) -> HWND {
    unsafe { GetDlgItem(hwnd(), id) }
}

fn send(id: i32, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe { SendMessageW(item(id), msg, wp, lp) }
}

fn set_text(id: i32, s: &str) {
    unsafe { SetWindowTextW(item(id), w(s).as_ptr()) };
}

fn get_text(id: i32) -> String {
    let h = item(id);
    let n = unsafe { GetWindowTextLengthW(h) } as usize;
    let mut b = vec![0u16; n + 1];
    unsafe { GetWindowTextW(h, b.as_mut_ptr(), b.len() as i32) };
    String::from_utf16_lossy(&b[..n])
}

fn checked(id: i32) -> bool {
    send(id, BM_GETCHECK, 0, 0) == BST_CHECKED as isize
}

fn set_checked(id: i32, on: bool) {
    send(id, BM_SETCHECK, if on { BST_CHECKED } else { BST_UNCHECKED } as usize, 0);
}

fn enable(id: i32, on: bool) {
    unsafe { EnableWindow(item(id), on as i32) };
}

/// Creates one control at (x, y, w, h) in 96-dpi units.
fn make(class: &str, text: &str, style: u32, ex: u32, r: (i32, i32, i32, i32), id: i32, page: Option<usize>) -> HWND {
    let mut ui = st().ui.lock().unwrap();
    let s = ui.scale;
    let sc = |v: i32| (v as f64 * s).round() as i32;
    let h = unsafe {
        CreateWindowExW(
            ex,
            w(class).as_ptr(),
            w(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            sc(r.0),
            sc(r.1),
            sc(r.2),
            sc(r.3),
            ui.hwnd as HWND,
            id as isize as _,
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        )
    };
    unsafe { SendMessageW(h, WM_SETFONT, ui.font, 1) };
    if let Some(p) = page {
        ui.pages[p].push(h as usize);
    }
    h
}

fn label(text: &str, r: (i32, i32, i32, i32), id: i32, page: usize) {
    make("STATIC", text, 0, 0, r, id, Some(page));
}

pub fn run(machine: Machine) {
    let m = Arc::new(machine);
    let shared = Arc::new(Shared::default());
    let _ = STATE.set(State {
        machine: m,
        shared,
        ui: Mutex::new(Ui { hwnd: 0, font: 0, scale: 1.0, pages: [vec![], vec![], vec![]] }),
        running: AtomicBool::new(false),
        worker: Mutex::new(None),
        runs: Mutex::new(Vec::new()),
    });
    unsafe {
        let icc = INITCOMMONCONTROLSEX { dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_WIN95_CLASSES | ICC_TAB_CLASSES | ICC_LISTVIEW_CLASSES | ICC_BAR_CLASSES | ICC_PROGRESS_CLASS };
        InitCommonControlsEx(&icc);
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = w("GpuTuneWindow");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: LoadIconW(hinst, 1 as _),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as _,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: LoadIconW(hinst, 1 as _),
        };
        RegisterClassExW(&wc);
        let h = CreateWindowExW(
            0,
            class.as_ptr(),
            w("GpuTune: scan, baseline and tune NVIDIA GPUs").as_ptr(),
            WS_OVERLAPPEDWINDOW & !WS_MAXIMIZEBOX & !WS_THICKFRAME,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            100,
            100,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if let Some(prefix) = std::env::var_os("GPUTUNE_SHOT") {
            // off-screen self-check: draw every tab to a BMP and quit
            SetWindowPos(h, std::ptr::null_mut(), -12000, 0, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            ShowWindow(h, SW_SHOWNOACTIVATE);
            for page in 0..3usize {
                send(TAB, TCM_SETCURSEL, page, 0);
                show_page(page);
                tick();
                UpdateWindow(h);
                shot(h, &format!("{}-{}.bmp", prefix.to_string_lossy(), page));
            }
            DestroyWindow(h);
            return;
        }
        ShowWindow(h, SW_SHOW);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(h, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            {
                let mut ui = st().ui.lock().unwrap();
                ui.hwnd = h as usize;
                let dpi = GetDpiForWindow(h).max(96);
                ui.scale = dpi as f64 / 96.0;
                let height = -((15.0 * ui.scale) as i32);
                ui.font = CreateFontW(height, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, w("Segoe UI").as_ptr()) as usize;
                let s = ui.scale;
                SetWindowPos(h, std::ptr::null_mut(), 0, 0, (900.0 * s) as i32, (740.0 * s) as i32, SWP_NOMOVE | SWP_NOZORDER);
            }
            build();
            SetTimer(h, TIMER, 500, None);
            0
        }
        WM_NOTIFY => {
            let nm = &*(lp as *const NMHDR);
            if nm.idFrom == TAB as usize && nm.code == TCN_SELCHANGE {
                show_page(send(TAB, TCM_GETCURSEL, 0, 0) as usize);
            }
            if nm.idFrom == LV as usize && nm.code == LVN_ITEMCHANGED {
                update_estimate();
            }
            0
        }
        WM_HSCROLL => {
            let id = GetDlgCtrlID(lp as HWND);
            if id == DEPTH {
                update_estimate();
            } else {
                slider_labels();
            }
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as i32;
            let code = ((wp >> 16) & 0xFFFF) as u32;
            match id {
                START => start(),
                STOP => st().shared.stop.store(true, Ordering::Relaxed),
                GOAL_MAX | GOAL_EFF | WORKLOAD => update_estimate(),
                HIST => {
                    if code == LBN_SELCHANGE {
                        show_run_details();
                    }
                }
                HIST_APPLY => apply_selected(),
                HIST_DELETE => delete_selected(),
                AUTO_APPLY => toggle_autostart(),
                M_CARD => {
                    if code == CBN_SELCHANGE {
                        manual_load();
                    }
                }
                M_APPLY => manual_apply(),
                M_RESET => manual_reset(),
                _ => {}
            }
            0
        }
        WM_TIMER => {
            tick();
            0
        }
        WM_CLOSE => {
            if close() {
                DestroyWindow(h);
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

fn card_title(c: &app::Card) -> String {
    format!("{}  [{}]", c.info.name, c.info.bus_id)
}

fn build() {
    let m = st().machine.clone();
    let prefs = Prefs::load(&store::data_dir());
    // tabs
    make("SysTabControl32", "", (WS_TABSTOP as u32) | WS_CLIPSIBLINGS as u32, 0, (8, 8, 868, 30), TAB, None);
    for (i, name) in ["Tune", "History", "Manual"].iter().enumerate() {
        let mut item: TCITEMW = unsafe { std::mem::zeroed() };
        item.mask = TCIF_TEXT;
        let t = w(name);
        item.pszText = t.as_ptr() as _;
        send(TAB, TCM_INSERTITEMW, i, &item as *const _ as isize);
    }
    // ---- Tune page
    label(&format!("NVIDIA driver {}. Pick the cards to tune:", m.driver), (24, 44, 600, 20), 0, 0);
    make("SysListView32", "", (LVS_REPORT as u32) | (LVS_SINGLESEL as u32) | (WS_TABSTOP as u32) | WS_BORDER as u32, 0, (24, 66, 836, 140), LV, Some(0));
    send(LV, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, (LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_GRIDLINES) as isize);
    for (i, (name, width)) in [("Card", 250), ("PCI address", 110), ("VRAM", 70), ("Power limit", 150), ("What can be tuned", 250)].iter().enumerate() {
        let t = w(name);
        let mut col: LVCOLUMNW = unsafe { std::mem::zeroed() };
        col.mask = LVCF_TEXT | LVCF_WIDTH;
        col.pszText = t.as_ptr() as _;
        col.cx = (*width as f64 * st().ui.lock().unwrap().scale) as i32;
        send(LV, LVM_INSERTCOLUMNW, i, &col as *const _ as isize);
    }
    fill_cards(&prefs);

    label("Goal", (24, 216, 100, 20), 0, 0);
    make("BUTTON", "Max tokens/sec (power limit up, push the clocks)", (BS_AUTORADIOBUTTON as u32) | (WS_GROUP as u32) | WS_TABSTOP as u32, 0, (24, 238, 420, 22), GOAL_MAX, Some(0));
    make("BUTTON", "Efficiency: most tokens per watt", BS_AUTORADIOBUTTON as u32, 0, (24, 262, 420, 22), GOAL_EFF, Some(0));
    set_checked(GOAL_MAX, prefs.goal == Goal::MaxSpeed);
    set_checked(GOAL_EFF, prefs.goal == Goal::Efficiency);

    label("Workload to tune for", (470, 216, 200, 20), 0, 0);
    make("COMBOBOX", "", (CBS_DROPDOWNLIST as u32) | (WS_TABSTOP as u32) | WS_VSCROLL as u32, 0, (470, 238, 390, 200), WORKLOAD, Some(0));
    for wl in [Workload::Llm, Workload::Balanced, Workload::Training] {
        send(WORKLOAD, CB_ADDSTRING, 0, w(wl.label()).as_ptr() as isize);
    }
    send(WORKLOAD, CB_SETCURSEL, [Workload::Llm, Workload::Balanced, Workload::Training].iter().position(|&x| x == prefs.workload).unwrap_or(0), 0);

    label("Depth: 1 = quick run ... 10 = finds the most perfect settings", (24, 296, 440, 20), 0, 0);
    make("BUTTON", "Tune voltage too, via mVolt+ (depth 4+, run as admin)", (BS_AUTOCHECKBOX as u32) | WS_TABSTOP as u32, 0, (470, 270, 390, 22), USE_VOLT, Some(0));
    set_checked(USE_VOLT, prefs.use_volt);
    make("BUTTON", "Allow voltage boost (off = voltage only goes down)", (BS_AUTOCHECKBOX as u32) | WS_TABSTOP as u32, 0, (470, 294, 390, 22), ALLOW_OVER, Some(0));
    set_checked(ALLOW_OVER, prefs.allow_overvolt);
    make("msctls_trackbar32", "", (TBS_AUTOTICKS as u32) | WS_TABSTOP as u32, 0, (24, 318, 560, 34), DEPTH, Some(0));
    send(DEPTH, TBM_SETRANGE, 1, ((10 << 16) | 1) as isize);
    send(DEPTH, TBM_SETPOS, 1, prefs.depth as isize);
    label("", (600, 322, 260, 22), DEPTH_LABEL, 0);
    label("", (24, 354, 836, 20), ESTIMATE, 0);

    make("BUTTON", "Start tuning the checked cards", (BS_DEFPUSHBUTTON as u32) | WS_TABSTOP as u32, 0, (24, 382, 250, 32), START, Some(0));
    make("BUTTON", "Stop", (WS_TABSTOP as u32) | WS_DISABLED as u32, 0, (284, 382, 100, 32), STOP, Some(0));
    make("BUTTON", "Put the cards back to stock when I close this program", (BS_AUTOCHECKBOX as u32) | WS_TABSTOP as u32, 0, (404, 388, 456, 22), RESET_EXIT, Some(0));
    set_checked(RESET_EXIT, prefs.reset_on_exit);

    make("msctls_progress32", "", 0, 0, (24, 424, 836, 16), PROGRESS, Some(0));
    send(PROGRESS, PBM_SETRANGE32, 0, 1000);
    label("", (24, 446, 836, 20), LIVE, 0);
    make("EDIT", "", (ES_MULTILINE as u32) | (ES_READONLY as u32) | (ES_AUTOVSCROLL as u32) | (WS_VSCROLL as u32) | WS_BORDER as u32, 0, (24, 470, 836, 150), LOG, Some(0));
    label(
        "Voltage: NVIDIA does not let programs set voltage directly. Without mVolt+ the core and memory offsets move the voltage/frequency curve. With the box above ticked (depth 4+), GpuTune also drives the voltage limits through mVolt+.",
        (24, 626, 836, 40),
        NOTE,
        0,
    );

    // ---- History page
    label("Saved runs (newest first). Pick one and apply it again, for example after a reboot:", (24, 44, 836, 20), 0, 1);
    make("LISTBOX", "", (LBS_NOTIFY as u32) | (WS_VSCROLL as u32) | (WS_BORDER as u32) | (WS_TABSTOP as u32) | LBS_NOINTEGRALHEIGHT as u32, 0, (24, 66, 836, 220), HIST, Some(1));
    make("EDIT", "", (ES_MULTILINE as u32) | (ES_READONLY as u32) | (ES_AUTOVSCROLL as u32) | (WS_VSCROLL as u32) | WS_BORDER as u32, 0, (24, 296, 836, 190), HIST_TEXT, Some(1));
    make("BUTTON", "Apply the selected run", WS_TABSTOP as u32, 0, (24, 496, 220, 32), HIST_APPLY, Some(1));
    make("BUTTON", "Delete it", WS_TABSTOP as u32, 0, (254, 496, 110, 32), HIST_DELETE, Some(1));
    make("BUTTON", "Apply the newest run of every card automatically when Windows starts", (BS_AUTOCHECKBOX as u32) | WS_TABSTOP as u32, 0, (24, 540, 836, 24), AUTO_APPLY, Some(1));
    label("", (24, 572, 836, 60), HIST_STATUS, 1);
    set_checked(AUTO_APPLY, autostart_enabled());
    reload_runs();

    // ---- Manual page
    label("Card", (24, 44, 100, 20), 0, 2);
    make("COMBOBOX", "", (CBS_DROPDOWNLIST as u32) | (WS_TABSTOP as u32) | WS_VSCROLL as u32, 0, (24, 66, 836, 200), M_CARD, Some(2));
    for c in &m.cards {
        send(M_CARD, CB_ADDSTRING, 0, w(&card_title(c)).as_ptr() as isize);
    }
    send(M_CARD, CB_SETCURSEL, 0, 0);
    label("", (24, 100, 836, 40), M_INFO, 2);
    for (i, (name, id)) in [("Power limit (W)", M_POWER), ("Core offset (V/F curve)", M_CORE), ("Memory offset", M_MEM), ("Core clock ceiling (MHz)", M_CAP)].iter().enumerate() {
        let y = 150 + i as i32 * 64;
        label(name, (24, y, 300, 20), 0, 2);
        make("msctls_trackbar32", "", (TBS_AUTOTICKS as u32) | WS_TABSTOP as u32, 0, (24, y + 20, 640, 34), *id, Some(2));
        label("", (680, y + 26, 180, 22), M_VALUES + i as i32, 2);
    }
    make("BUTTON", "Apply these values", WS_TABSTOP as u32, 0, (24, 420, 200, 32), M_APPLY, Some(2));
    make("BUTTON", "Back to stock", WS_TABSTOP as u32, 0, (234, 420, 160, 32), M_RESET, Some(2));
    label("", (24, 462, 836, 22), M_LIVE, 2);
    label(
        "Unlike the Tune tab these apply at once and are not tested: raise the offsets a little at a time and watch for artifacts, crashes or a lower score. Offsets reset when the driver reloads or the PC restarts.",
        (24, 490, 836, 60),
        0,
        2,
    );
    manual_load();
    show_page(0);
    update_estimate();
}

fn show_page(page: usize) {
    let ui = st().ui.lock().unwrap();
    for (i, hs) in ui.pages.iter().enumerate() {
        for &h in hs {
            unsafe { ShowWindow(h as HWND, if i == page { SW_SHOW } else { SW_HIDE }) };
        }
    }
}

fn fill_cards(prefs: &Prefs) {
    let m = &st().machine;
    send(LV, LVM_DELETEALLITEMS, 0, 0);
    let ready: Vec<bool> = m.cards.iter().map(|c| m.blocker(c).is_none()).collect();
    for (i, c) in m.cards.iter().enumerate() {
        let k = &c.info.caps;
        let cells = [
            c.info.name.clone(),
            c.info.bus_id.clone(),
            format!("{} MB", c.info.vram_mb),
            format!("{:.0} W (max {:.0})", c.info.power_limit_w, k.power_max_w),
            match m.blocker(c) {
                Some(b) => format!("not tunable: {b}"),
                None => format!(
                    "{}{}{}{}",
                    if k.power_max_w > k.power_default_w + 1.0 { "power " } else { "" },
                    if k.core_range.is_some() { "core " } else { "" },
                    if k.mem_range.is_some() { "memory " } else { "" },
                    if k.can_lock_clocks { "clock-cap" } else { "" }
                ),
            },
        ];
        for (col, text) in cells.iter().enumerate() {
            let t = w(text);
            let mut it: LVITEMW = unsafe { std::mem::zeroed() };
            it.mask = LVIF_TEXT;
            it.iItem = i as i32;
            it.iSubItem = col as i32;
            it.pszText = t.as_ptr() as _;
            send(LV, if col == 0 { LVM_INSERTITEMW } else { LVM_SETITEMTEXTW }, if col == 0 { 0 } else { i }, &it as *const _ as isize);
        }
        let want = if prefs.selected.is_empty() { ready[i] } else { prefs.selected.iter().any(|s| *s == c.info.uuid || *s == c.info.bus_id) && ready[i] };
        set_row_check(i, want);
    }
    if m.cards.is_empty() {
        set_text(LOG, "No NVIDIA GPU was found by NVML.");
    }
}

fn set_row_check(i: usize, on: bool) {
    let mut it: LVITEMW = unsafe { std::mem::zeroed() };
    it.stateMask = LVIS_STATEIMAGEMASK;
    it.state = (if on { 2 } else { 1 }) << 12;
    send(LV, LVM_SETITEMSTATE, i, &it as *const _ as isize);
}

fn row_checked(i: usize) -> bool {
    (send(LV, LVM_GETITEMSTATE, i, LVIS_STATEIMAGEMASK as isize) as u32 >> 12) == 2
}

fn current_config() -> Config {
    let goal = if checked(GOAL_EFF) { Goal::Efficiency } else { Goal::MaxSpeed };
    let workload = [Workload::Llm, Workload::Balanced, Workload::Training][send(WORKLOAD, CB_GETCURSEL, 0, 0).clamp(0, 2) as usize];
    let depth = send(DEPTH, TBM_GETPOS, 0, 0).clamp(1, 10) as u32;
    Config { goal, workload, depth, max_temp_c: 85.0, allow_overvolt: checked(ALLOW_OVER) }
}

fn selected_cards() -> Vec<usize> {
    let n = st().machine.cards.len();
    (0..n).filter(|&i| row_checked(i)).collect()
}

fn update_estimate() {
    let cfg = current_config();
    let m = &st().machine;
    let sel: Vec<usize> = selected_cards().into_iter().filter(|&i| m.blocker(&m.cards[i]).is_none()).collect();
    let secs: f64 = sel.iter().map(|&i| estimate_secs(&cfg, &m.cards[i].info.caps)).sum();
    set_text(DEPTH_LABEL, &format!("Depth {} of 10", cfg.depth));
    let t = if sel.is_empty() {
        "Check at least one card that can be tuned.".to_string()
    } else {
        let mins = (secs / 60.0).ceil() as u64;
        format!("About {} for {} card{}, one after the other. The cards are loaded hard the whole time.", if mins >= 90 { format!("{:.1} hours", mins as f64 / 60.0) } else { format!("{mins} min") }, sel.len(), if sel.len() == 1 { "" } else { "s" })
    };
    set_text(ESTIMATE, &t);
    enable(START, !sel.is_empty() && !st().running.load(Ordering::Relaxed));
}

fn start() {
    let s = st();
    if s.running.load(Ordering::Relaxed) {
        return;
    }
    let cfg = current_config();
    let m = &s.machine;
    let sel: Vec<usize> = selected_cards().into_iter().filter(|&i| m.blocker(&m.cards[i]).is_none()).collect();
    if sel.is_empty() {
        return;
    }
    if let Some(j) = store::journal_pending(&store::data_dir()) {
        s.shared.say(&format!("Note: the last run ended while testing {j}. Those settings crashed or hung the driver; the tuner will find a lower value."));
        store::journal_clear(&store::data_dir());
    }
    save_prefs();
    s.shared.stop.store(false, Ordering::Relaxed);
    s.shared.set_progress(0.0, 1.0);
    s.running.store(true, Ordering::Relaxed);
    enable(START, false);
    enable(STOP, true);
    set_text(LOG, "");
    let (m, shared) = (s.machine.clone(), s.shared.clone());
    let handle = std::thread::spawn(move || {
        let volt = app::VoltOpts::from_prefs(&Prefs::load(&store::data_dir()));
        app::tune_cards(&m, &sel, &cfg, &volt, &shared);
        shared.say("Done.");
        st().running.store(false, Ordering::Relaxed);
    });
    *s.worker.lock().unwrap() = Some(handle);
}

fn append_log(lines: &[String]) {
    let h = item(LOG);
    for l in lines {
        let t = w(&format!("{}\r\n", l.replace('\n', "\r\n")));
        unsafe {
            let len = GetWindowTextLengthW(h) as usize;
            SendMessageW(h, EM_SETSEL, len, len as isize);
            SendMessageW(h, EM_REPLACESEL, 0, t.as_ptr() as isize);
            SendMessageW(h, EM_SCROLLCARET, 0, 0);
        }
    }
}

fn tick() {
    let s = st();
    let lines: Vec<String> = std::mem::take(&mut *s.shared.log.lock().unwrap());
    if !lines.is_empty() {
        append_log(&lines);
    }
    let running = s.running.load(Ordering::Relaxed);
    send(PROGRESS, PBM_SETPOS, (s.shared.progress() * 1000.0) as usize, 0);
    if running {
        set_text(LIVE, &format!("Live: {}", s.shared.live.lock().unwrap()));
    } else if !item(STOP).is_null() && unsafe { IsWindowEnabled(item(STOP)) } != 0 {
        // the worker just finished
        enable(STOP, false);
        set_text(LIVE, "Finished. The settings found are applied and saved under History.");
        if let Some(h) = s.worker.lock().unwrap().take() {
            let _ = h.join();
        }
        let m = &s.machine;
        for c in &m.cards {
            let _ = c; // card info is re-read below for the manual page
        }
        reload_runs();
        update_estimate();
        manual_load();
    }
    if send(TAB, TCM_GETCURSEL, 0, 0) == 2 {
        manual_live();
    }
}

fn save_prefs() {
    let m = &st().machine;
    let cfg = current_config();
    let selected = selected_cards().iter().map(|&i| m.cards[i].info.uuid.clone()).collect();
    let old = Prefs::load(&store::data_dir());
    let use_volt = checked(USE_VOLT);
    // remember where mVolt+ is: the apply-at-startup task runs as another user and cannot guess it
    let mvolt_path = if use_volt && old.mvolt_path.is_empty() {
        crate::mvolt::find_exe(None).map(|p| p.to_string_lossy().to_string()).unwrap_or_default()
    } else {
        old.mvolt_path
    };
    let _ = Prefs { goal: cfg.goal, workload: cfg.workload, depth: cfg.depth, selected, reset_on_exit: checked(RESET_EXIT), use_volt, allow_overvolt: checked(ALLOW_OVER), mvolt_path }
        .save(&store::data_dir());
}

/// True when the window may close.
fn close() -> bool {
    let s = st();
    if s.running.load(Ordering::Relaxed) {
        let r = unsafe {
            MessageBoxW(hwnd(), w("Tuning is still running. Stop it and close? The best settings found so far are kept and saved.").as_ptr(), w("GpuTune").as_ptr(), MB_YESNO | MB_ICONQUESTION)
        };
        if r != IDYES {
            return false;
        }
        s.shared.stop.store(true, Ordering::Relaxed);
        if let Some(h) = s.worker.lock().unwrap().take() {
            let _ = h.join();
        }
    }
    save_prefs();
    if checked(RESET_EXIT) {
        for c in &s.machine.cards {
            s.machine.nv.reset(c.gpu, &c.info.caps);
            let _ = reset_volt_of(c);
        }
    }
    true
}

// ---- History

fn reload_runs() {
    let runs = store::list_runs(&store::data_dir());
    send(HIST, LB_RESETCONTENT, 0, 0);
    for (_, r) in &runs {
        send(HIST, LB_ADDSTRING, 0, w(&r.title()).as_ptr() as isize);
    }
    if !runs.is_empty() {
        send(HIST, LB_SETCURSEL, 0, 0);
    }
    *st().runs.lock().unwrap() = runs;
    show_run_details();
}

fn selected_run() -> Option<(std::path::PathBuf, Run)> {
    let i = send(HIST, LB_GETCURSEL, 0, 0);
    if i < 0 {
        return None;
    }
    st().runs.lock().unwrap().get(i as usize).cloned()
}

fn show_run_details() {
    let t = match selected_run() {
        None => "No saved runs yet. Run a tuning on the Tune tab; every finished run is saved here.".to_string(),
        Some((p, r)) => format!(
            "{}\r\nWhen: {}\r\nCard: {} ({})\r\nGoal: {}, workload: {}, depth {}\r\n\r\nSettings:\r\n  power limit {}\r\n  core offset {:+}\r\n  memory offset {:+}\r\n  clock ceiling {}\r\n\r\nMeasured (stock -> tuned):\r\n  memory bandwidth {:.0} -> {:.0} GB/s\r\n  tensor {:.1} -> {:.1} TFLOPS\r\n  power {:.0} -> {:.0} W\r\n  speed x{:.3}, per watt x{:.3}\r\n{}{}\r\nFile: {}",
            r.gpu,
            store::format_time(r.when),
            r.gpu,
            r.bus_id,
            r.goal.label(),
            r.workload.label(),
            r.depth,
            if r.settings.power_w > 0.0 { format!("{:.0} W", r.settings.power_w) } else { "stock".into() },
            r.settings.core_offset,
            r.settings.mem_offset,
            if r.settings.clock_cap_mhz > 0 { format!("{} MHz", r.settings.clock_cap_mhz) } else { "none".into() },
            r.base_bandwidth,
            r.final_bandwidth,
            r.base_tensor,
            r.final_tensor,
            r.base_power,
            r.final_power,
            r.speed_gain,
            r.efficiency_gain,
            if r.finished { "" } else { "This run was stopped early.\r\n" },
            if r.notes.is_empty() { String::new() } else { format!("Notes: {}\r\n", r.notes) },
            p.display()
        ),
    };
    set_text(HIST_TEXT, &t);
}

fn apply_selected() {
    let Some((_, run)) = selected_run() else { return };
    if st().running.load(Ordering::Relaxed) {
        set_text(HIST_STATUS, "Wait for the running tuning to finish.");
        return;
    }
    let msg = match app::apply_run(&st().machine, &run) {
        Ok(s) => format!("Applied: {s}"),
        Err(e) => format!("Could not apply: {e}"),
    };
    set_text(HIST_STATUS, &msg);
}

fn delete_selected() {
    if let Some((p, _)) = selected_run() {
        let _ = std::fs::remove_file(p);
        reload_runs();
    }
}

fn exe_path() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
}

fn schtasks(args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("schtasks").args(args).creation_flags(0x0800_0000).output().map(|o| o.status.success()).unwrap_or(false)
}

fn autostart_enabled() -> bool {
    schtasks(&["/Query", "/TN", TASK_NAME])
}

fn toggle_autostart() {
    let on = checked(AUTO_APPLY);
    let ok = if on {
        let cmd = format!("\"{}\" --apply-last --wait", exe_path());
        schtasks(&["/Create", "/TN", TASK_NAME, "/TR", &cmd, "/SC", "ONSTART", "/RU", "SYSTEM", "/RL", "HIGHEST", "/F"])
    } else {
        schtasks(&["/Delete", "/TN", TASK_NAME, "/F"])
    };
    if ok {
        set_text(HIST_STATUS, if on { "Done: your newest saved settings will be applied every time Windows starts." } else { "Automatic applying at startup is off." });
    } else {
        set_checked(AUTO_APPLY, !on);
        set_text(HIST_STATUS, "Could not change the startup task (run GpuTune as Administrator).");
    }
}

// ---- Manual

fn manual_card() -> Option<&'static app::Card> {
    let i = send(M_CARD, CB_GETCURSEL, 0, 0);
    if i < 0 {
        return None;
    }
    st().machine.cards.get(i as usize)
}

fn set_slider(id: i32, range: Option<(i32, i32)>, pos: i32) {
    match range {
        Some((lo, hi)) => {
            enable(id, true);
            send(id, TBM_SETRANGEMIN, 0, lo as isize);
            send(id, TBM_SETRANGEMAX, 1, hi as isize);
            send(id, TBM_SETPOS, 1, pos.clamp(lo, hi) as isize);
        }
        None => {
            enable(id, false);
            send(id, TBM_SETRANGE, 1, 0);
        }
    }
}

fn manual_load() {
    let Some(c) = manual_card() else { return };
    let k = &c.info.caps;
    // read the card's present values
    let m = &st().machine;
    let power = m.nv.power_limit_w(c.gpu);
    let core = m.nv.core_offset(c.gpu).unwrap_or(0);
    let mem = m.nv.mem_offset(c.gpu).unwrap_or(0);
    let power_range = (k.power_max_w > k.power_min_w).then_some((k.power_min_w.round() as i32, k.power_max_w.round() as i32));
    set_slider(M_POWER, power_range, power.round() as i32);
    set_slider(M_CORE, k.core_range, core);
    set_slider(M_MEM, k.mem_range, mem);
    let cap_range = (k.can_lock_clocks && k.max_clock_mhz > 300).then_some((300, k.max_clock_mhz as i32 + 15));
    set_slider(M_CAP, cap_range, k.max_clock_mhz as i32 + 15);
    set_text(M_INFO, &app::capability_text(c));
    slider_labels();
}

fn slider_values() -> Settings {
    let k = manual_card().map(|c| c.info.caps.clone()).unwrap_or_default();
    let cap = send(M_CAP, TBM_GETPOS, 0, 0) as u32;
    Settings {
        volt: Default::default(),
        power_w: if unsafe { IsWindowEnabled(item(M_POWER)) } != 0 { send(M_POWER, TBM_GETPOS, 0, 0) as f64 } else { 0.0 },
        core_offset: send(M_CORE, TBM_GETPOS, 0, 0) as i32,
        mem_offset: send(M_MEM, TBM_GETPOS, 0, 0) as i32,
        clock_cap_mhz: if k.can_lock_clocks && cap <= k.max_clock_mhz { cap } else { 0 },
    }
}

fn slider_labels() {
    let s = slider_values();
    set_text(M_VALUES, &if s.power_w > 0.0 { format!("{:.0} W", s.power_w) } else { "fixed".into() });
    set_text(M_VALUES + 1, &format!("{:+}", s.core_offset));
    set_text(M_VALUES + 2, &format!("{:+}", s.mem_offset));
    set_text(M_VALUES + 3, &if s.clock_cap_mhz > 0 { format!("{} MHz", s.clock_cap_mhz) } else { "no ceiling".into() });
}

fn manual_apply() {
    let Some(c) = manual_card() else { return };
    if st().running.load(Ordering::Relaxed) {
        set_text(M_LIVE, "Wait for the running tuning to finish.");
        return;
    }
    let msg = match crate::rig::apply_settings(&st().machine.nv, c.gpu, &c.info.caps, &slider_values()) {
        Ok(()) => "Applied.".to_string(),
        Err(e) => format!("Applied with problems: {e}"),
    };
    set_text(M_LIVE, &msg);
}

fn manual_reset() {
    let Some(c) = manual_card() else { return };
    let mut errs = st().machine.nv.reset(c.gpu, &c.info.caps);
    errs.extend(reset_volt_of(c).err());
    manual_load();
    set_text(M_LIVE, &if errs.is_empty() { "Back to stock.".to_string() } else { errs.join("; ") });
}

/// Voltage offsets back to stock, when voltage tuning is switched on in the settings.
fn reset_volt_of(c: &app::Card) -> Result<(), String> {
    let prefs = Prefs::load(&store::data_dir());
    if !prefs.use_volt {
        return Ok(());
    }
    let path = (!prefs.mvolt_path.is_empty()).then(|| std::path::PathBuf::from(&prefs.mvolt_path));
    app::reset_volt(&st().machine, c, path.as_deref())
}

fn manual_live() {
    let Some(c) = manual_card() else { return };
    let nv = &st().machine.nv;
    if !get_text(M_LIVE).starts_with("Applied") && !get_text(M_LIVE).starts_with("Back") && !get_text(M_LIVE).is_empty() && !get_text(M_LIVE).starts_with("Live") {
        return;
    }
    set_text(
        M_LIVE,
        &format!(
            "Live: {} MHz core, {} MHz memory, {:.0} W, {:.0} C",
            nv.clock_mhz(c.gpu, 0),
            nv.clock_mhz(c.gpu, 2),
            nv.power_w(c.gpu),
            nv.temperature(c.gpu)
        ),
    );
}


/// Window contents to a 24-bit BMP.
unsafe fn shot(h: HWND, path: &str) {
    let mut r: windows_sys::Win32::Foundation::RECT = std::mem::zeroed();
    GetClientRect(h, &mut r);
    let (wd, ht) = (r.right, r.bottom);
    let dc = GetDC(h);
    let mem = CreateCompatibleDC(dc);
    let bmp = CreateCompatibleBitmap(dc, wd, ht);
    let old = SelectObject(mem, bmp);
    PrintWindow(h, mem, 1); // PW_CLIENTONLY
    let mut bi: BITMAPINFO = std::mem::zeroed();
    bi.bmiHeader = BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: wd, biHeight: ht, biPlanes: 1, biBitCount: 24, biCompression: 0, ..std::mem::zeroed() };
    let stride = ((wd * 3 + 3) / 4 * 4) as usize;
    let mut px = vec![0u8; stride * ht as usize];
    GetDIBits(mem, bmp, 0, ht as u32, px.as_mut_ptr() as *mut _, &mut bi, DIB_RGB_COLORS);
    let mut f = Vec::new();
    f.extend_from_slice(b"BM");
    f.extend_from_slice(&((54 + px.len()) as u32).to_le_bytes());
    f.extend_from_slice(&[0; 4]);
    f.extend_from_slice(&54u32.to_le_bytes());
    f.extend_from_slice(&40u32.to_le_bytes());
    f.extend_from_slice(&wd.to_le_bytes());
    f.extend_from_slice(&ht.to_le_bytes());
    f.extend_from_slice(&1u16.to_le_bytes());
    f.extend_from_slice(&24u16.to_le_bytes());
    f.extend_from_slice(&[0; 24]);
    f.extend_from_slice(&px);
    let _ = std::fs::write(path, f);
    SelectObject(mem, old);
    DeleteObject(bmp);
    DeleteDC(mem);
    ReleaseDC(h, dc);
}
