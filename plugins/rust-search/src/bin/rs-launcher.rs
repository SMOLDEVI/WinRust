// Alt+Space opens a search card; results come from the `rs --serve` services (one pipe per drive).
// Type to search, Up/Down (or mouse) to pick, Enter to open, Ctrl+Enter to show in Explorer, Esc to close.
// `rs-launcher --autostart` registers it to start at logon.
//
// Everything is drawn by hand into one back buffer (GDI+ for the anti-aliased shapes, GDI for ClearType
// text), so the window can animate: fade + slide on show, a selection highlight that glides between
// rows, and a height that eases as results come and go.
#![windows_subsystem = "windows"]
#![allow(unsafe_op_in_unsafe_fn)]
#[path = "../common.rs"]
mod common;
#[path = "../regsweep.rs"]
mod regsweep;
#[path = "../run.rs"]
mod run;
#[path = "../quick.rs"]
mod quick;
#[path = "../script.rs"]
mod script;
#[path = "../signed.rs"]
mod signed;
#[path = "../store_win.rs"]
mod store_win;
#[path = "../script_host.rs"]
mod script_host;
#[path = "../mods_rt.rs"]
mod mods_rt;
use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::DwmSetWindowAttribute,
        Gdi::*,
        GdiPlus::{
            FillModeAlternate, GdipAddPathArc, GdipClosePathFigure, GdipCreateFromHDC, GdipCreatePath, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath, GdipFillPath,
            GdipSetSmoothingMode, GdiplusStartup, GdiplusStartupInput, GpBrush, GpGraphics, GpPath, GpSolidFill, SmoothingModeAntiAlias,
        },
    },
    Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::*,
        Shell::{
            FO_DELETE, FOF_ALLOWUNDO, FOF_NOERRORUI, FOF_SILENT, SHFILEINFOW, SHFILEOPSTRUCTW, SHFileOperationW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
            ShellExecuteW,
        },
        WindowsAndMessaging::*,
    },
};

type Rgb = (u8, u8, u8);
// Colours of the WinRust style the topbar gear picks (normal, terminal, dock, tiling): the same palette as the bar.
use winrust_common::style::{pal, style, ui_face};
fn cr(c: u32) -> Rgb {
    (c as u8, (c >> 8) as u8, (c >> 16) as u8)
}
fn mixc(a: u32, b: u32, t: f32) -> u32 {
    let ch = |sh: u32| (((a >> sh) & 255) as f32 + ((((b >> sh) & 255) as f32) - ((a >> sh) & 255) as f32) * t) as u32;
    ch(0) | ch(8) << 8 | ch(16) << 16
}
fn c_bg() -> Rgb {
    cr(pal().bg)
}
fn c_border() -> Rgb {
    cr(pal().line)
}
fn c_sel() -> Rgb {
    // Soft translucent accent tint matching the taskbar & GlazeWM active pills
    let (bg, ac) = (cr(pal().bg), cr(pal().accent));
    let m = |a: u8, b: u8| ((a as u16 * 82 + b as u16 * 18) / 100) as u8;
    (m(bg.0, ac.0), m(bg.1, ac.1), m(bg.2, ac.2))
}
fn c_accent() -> Rgb {
    cr(pal().accent)
}
fn c_text() -> Rgb {
    cr(pal().text)
}
fn c_dim() -> Rgb {
    cr(pal().dim)
}
fn c_faint() -> Rgb {
    cr(mixc(pal().dim, pal().bg, 0.4))
}
fn c_menu_bg() -> Rgb {
    cr(mixc(pal().bg, pal().line, 0.5))
}
fn c_menu_hot() -> Rgb {
    cr(pal().active)
}

// logical pixels; multiplied by the screen scale when used
const W: i32 = 680;
const INPUT_H: i32 = 64;
const ROW_H: i32 = 52;
const PAD: i32 = 8;
const FOOT_H: i32 = 34;
const MAX_ROWS: usize = 7;
const RADIUS: i32 = 14;

const T_DEBOUNCE: usize = 1;
const T_ANIM: usize = 2;
const T_CARET: usize = 3;

const F_INPUT: usize = 0;
const F_NAME: usize = 1;
const F_PATH: usize = 2;
const F_ICON: usize = 3;
const F_HINT: usize = 4;

#[derive(Default)]
struct St {
    scale: f32,
    round_with_region: bool, // DWM could not round the corners (Windows 10): clip with a region instead
    main_hw: isize,
    veil: isize,
    acrylic: bool,
    fonts: [isize; 5],
    text: Vec<u16>,
    results: Vec<String>,
    top: usize, // first visible result
    sel: usize,
    sel_f: f32, // animated selection row, relative to `top`
    height: f32,
    th: f32, // target height
    alpha: f32,
    ta: f32, // target alpha
    slide: f32,
    x: i32,
    y: i32,
    last: Option<Instant>,
    caret: bool,
    all: bool, // Ctrl+A: the whole field is selected
    mouse: (i32, i32),
    icons: HashMap<String, isize>,
    rename: Option<String>, // full path being renamed in the input box
    saved: Vec<u16>,        // the search text to restore when the rename ends
    busy: bool,             // a dialog is up: losing focus must not close the card
    menu: Option<MenuSt>,
    purge: Option<Purge>,
    run: bool,              // Run mode (Win+R through the topbar): rows are commands, Enter starts the selected one
    run_src: Vec<run::Src>, // where each row of `results` comes from, in Run mode
    programs: Vec<String>,  // what Run can start by name (PATH, App Paths): read when Run mode opens
    mods: Vec<winrust_common::mods::Mod>, // the user's mods, re-read on every open
    mod_keys: Vec<String>,  // command of each registered mod hotkey (hotkey id = MOD_KEY0 + index)
    scripts: Vec<(std::path::PathBuf, std::time::SystemTime, Option<std::sync::Arc<script::Script>>)>, // loaded script mods (None: failed)
    ime: Option<(i32, i32, i32)>, // (caret x, composition y, candidate y) for the TSF fallback, see `place_ime`
}
thread_local!(static ST: RefCell<St> = RefCell::new(St::default()));

// Keep borrows short: window messages re-enter the proc, so never call Win32 from inside `f`.
fn st<R>(f: impl FnOnce(&mut St) -> R) -> R {
    ST.with(|s| f(&mut s.borrow_mut()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn rgb(c: Rgb) -> u32 {
    c.0 as u32 | (c.1 as u32) << 8 | (c.2 as u32) << 16
}
fn argb(c: Rgb) -> u32 {
    0xff00_0000 | (c.0 as u32) << 16 | (c.1 as u32) << 8 | c.2 as u32
}

/// Asks every drive's service, in drive order; a drive whose service is down or busy is skipped.
fn ask(q: &str) -> Vec<String> {
    winrust_common::search::ask_all(q)
}

fn is_app(path: &str) -> bool {
    let l = path.to_lowercase();
    l.ends_with(".lnk") && l.contains("\\start menu\\programs\\")
}

/// (title, subtitle) for a result row.
fn labels(path: &str) -> (String, String) {
    use winrust_common::t;
    if let Some((a, b, ..)) = quick::split(path) {
        return (a.into(), b.into());
    }
    let (dir, file) = path.rsplit_once('\\').unwrap_or(("", path));
    if is_app(path) {
        (
            file.trim_end_matches(".lnk").trim_end_matches(".LNK").to_string(),
            t!("Приложение", "Application", ja: "アプリケーション", pt: "Aplicativo", zh: "应用", es: "Aplicación", de: "Anwendung", tr: "Uygulama", tw: "應用程式", ko: "앱").into(),
        )
    } else {
        (file.to_string(), dir.to_string())
    }
}

/// (title, subtitle) for a Run mode row.
fn run_labels(line: &str, src: Option<run::Src>) -> (String, String) {
    use winrust_common::t;
    let desc = |i: usize| {
        winrust_common::tables::extra(run::KNOWN[i].2, t!(run::KNOWN[i].1, run::KNOWN[i].2, ja: run::KNOWN[i].3, pt: run::KNOWN[i].4, zh: run::KNOWN[i].5))
    };
    let known = run::describe(line).map(desc); // a typed or recent command we know gets its description too
    match src {
        Some(run::Src::Typed) => (line.to_string(), known.unwrap_or(t!("Выполнить", "Run", ja: "実行", pt: "Executar", zh: "运行", es: "Ejecutar", de: "Ausführen", fr: "Exécuter", tr: "Çalıştır", tw: "執行", ko: "실행")).into()),
        Some(run::Src::Folder) => {
            let (dir, name) = line.trim_end_matches('\\').rsplit_once('\\').unwrap_or(("", line));
            (format!("{name}{}", if line.ends_with('\\') { "\\" } else { "" }), dir.to_string())
        }
        Some(run::Src::Known(i)) => (line.to_string(), desc(i).into()),
        Some(run::Src::Program) => (line.to_string(), t!("Программа", "Program", ja: "プログラム", pt: "Programa", zh: "程序", es: "Programa", de: "Programm", fr: "Programme", tw: "程式", ko: "프로그램").into()),
        _ => (line.to_string(), known.map_or(t!("Недавнее", "Recent", ja: "最近", pt: "Recentes", zh: "最近", es: "Recientes", de: "Zuletzt verwendet", fr: "Récents", tr: "Son kullanılanlar", tw: "最近", ko: "최근 항목").into(), |d| format!("{}  \u{00B7}  {d}", t!("Недавнее", "Recent", ja: "最近", pt: "Recentes", zh: "最近", es: "Recientes", de: "Zuletzt verwendet", fr: "Récents", tr: "Son kullanılanlar", tw: "最近", ko: "최근 항목")))),
    }
}

fn target_height(s: &St) -> f32 {
    let p = |v: i32| v as f32 * s.scale;
    let rows = s.results.len().min(MAX_ROWS).max(1) as i32;
    let base = if s.text.is_empty() && s.results.is_empty() { p(INPUT_H) } else { p(INPUT_H + PAD + rows * ROW_H + if s.results.is_empty() { PAD } else { FOOT_H }) };
    if s.purge.is_some() {
        p(INPUT_H + PAD + PANEL_H)
    } else if s.menu.is_some() {
        base.max(p(INPUT_H + PAD + MENU_PAD * 2 + menu_len() as i32 * MENU_ITEM_H + 6))
    } else {
        base
    }
}

unsafe fn start_anim(h: HWND) {
    SetTimer(h, T_ANIM, 15, None);
}

fn acrylic_enabled() -> bool {
    let Some(dir) = std::env::var_os("APPDATA") else { return false };
    std::fs::read_to_string(std::path::PathBuf::from(dir).join("topbar-acrylic.txt"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(|v| v != 0)
}

#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: u32,
    pv_data: *mut core::ffi::c_void,
    cb_data: usize,
}

#[repr(C)]
struct DwmMargins {
    left: i32,
    right: i32,
    top: i32,
    bottom: i32,
}

unsafe fn set_dwm_acrylic(hwnd: HWND, enable: bool, bg_colorref: u32) {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    type SetWcaFn = unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> i32;
    type ExtendFrameFn = unsafe extern "system" fn(HWND, *const DwmMargins) -> i32;

    if let Some(dwm) = {
        let m = GetModuleHandleW(wide("dwmapi.dll").as_ptr());
        if !m.is_null() { GetProcAddress(m, c"DwmExtendFrameIntoClientArea".as_ptr() as *const u8) } else { None }
    } {
        let extend: ExtendFrameFn = core::mem::transmute(dwm);
        let margins = if enable {
            DwmMargins { left: -1, right: -1, top: -1, bottom: -1 }
        } else {
            DwmMargins { left: 0, right: 0, top: 0, bottom: 0 }
        };
        extend(hwnd, &margins);
    }

    let user32 = GetModuleHandleW(wide("user32.dll").as_ptr());
    if user32.is_null() {
        return;
    }
    let Some(proc_ptr) = GetProcAddress(user32, c"SetWindowCompositionAttribute".as_ptr() as *const u8) else {
        return;
    };
    let set_wca: SetWcaFn = core::mem::transmute(proc_ptr);
    let mut policy = if enable {
        let tint_a: u32 = if style().light() { 195 } else { 155 };
        AccentPolicy {
            accent_state: 4, // ACCENT_ENABLE_ACRYLICBLURBEHIND
            accent_flags: 2,
            gradient_color: (tint_a << 24) | (bg_colorref & 0x00FF_FFFF),
            animation_id: 0,
        }
    } else {
        AccentPolicy { accent_state: 0, accent_flags: 0, gradient_color: 0, animation_id: 0 }
    };
    let mut data = WindowCompositionAttribData {
        attrib: 19, // WCA_ACCENT_POLICY
        pv_data: (&mut policy as *mut AccentPolicy).cast(),
        cb_data: size_of::<AccentPolicy>(),
    };
    set_wca(hwnd, &mut data);
}

/// Porter-Duff color unmixing against flat `bg` (DIB `0x00RRGGBB`): untouched pixels become pure transparent Acrylic.
fn unmix_pixel(bg: u32, fg: u32) -> u32 {
    let rgb = fg & 0x00FF_FFFF;
    if rgb == bg {
        return 0;
    }
    let need = |s: u32| -> u32 {
        let f = (rgb >> s) & 255;
        let b = (bg >> s) & 255;
        if f > b {
            let denom = (255 - b).max(1);
            ((f - b) * 255 + denom / 2) / denom
        } else if f < b {
            let denom = b.max(1);
            ((b - f) * 255 + denom / 2) / denom
        } else {
            0
        }
    };
    let a = need(16).max(need(8)).max(need(0)).clamp(1, 255);
    let inv = 255 - a;
    let ch = |s: u32| {
        let f = (rgb >> s) & 255;
        let b = (bg >> s) & 255;
        let bg_part = (b * inv + 127) / 255;
        f.saturating_sub(bg_part).min(a) << s
    };
    (a << 24) | ch(16) | ch(8) | ch(0)
}

unsafe extern "system" fn veil_proc(hw: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hw, &mut ps);
            let mut r: RECT = zeroed();
            GetClientRect(hw, &mut r);
            let br = CreateSolidBrush(0x0008_0505);
            FillRect(dc, &r, br);
            DeleteObject(br);
            EndPaint(hw, &ps);
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            let main = st(|s| s.main_hw) as HWND;
            if !main.is_null() {
                hide(main);
            }
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        _ => DefWindowProcW(hw, m, wp, lp),
    }
}

unsafe fn show(h: HWND, run: bool) {
    load_mods(h);
    if acrylic_enabled() != st(|s| s.acrylic) {
        apply_style(h);
    }
    if run {
        let p = run::programs(); // a few thousand names, ~10 ms: fresh on every open, so new installs show up
        st(|s| s.programs = p);
    }
    let ((x, y), mon_rc) = {
        let mut pt: POINT = zeroed();
        GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
        let mut mi: MONITORINFO = zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(mon, &mut mi);
        let w = st(|s| (W as f32 * s.scale) as i32);
        (
            (mi.rcWork.left + (mi.rcWork.right - mi.rcWork.left - w) / 2, mi.rcWork.top + (mi.rcWork.bottom - mi.rcWork.top) / 5),
            mi.rcMonitor,
        )
    };
    st(|s| {
        s.text.clear();
        s.all = false;
        s.run = run;
        // Run mode opens on the recent history; search starts empty
        (s.results, s.run_src) = if run { run::suggest("", &run::history(), &[]).into_iter().unzip() } else { (vec![], vec![]) };
        (s.rename, s.menu) = (None, None);
        if matches!(s.purge, Some(Purge::Confirm { .. })) {
            s.purge = None;
        }
        (s.top, s.sel, s.sel_f, s.caret) = (0, 0, 0.0, true);
        s.th = target_height(s);
        (s.height, s.alpha, s.ta, s.slide, s.x, s.y, s.last) = (s.th, 0.0, 1.0, 16.0 * s.scale, x, y, None);
    });
    let (w, hgt, slide, veil, acrylic) = st(|s| ((W as f32 * s.scale) as i32, s.height as i32, s.slide as i32, s.veil as HWND, s.acrylic));
    if !veil.is_null() {
        SetLayeredWindowAttributes(veil, 0, 0, LWA_ALPHA);
        SetWindowPos(
            veil,
            HWND_TOPMOST,
            mon_rc.left,
            mon_rc.top,
            (mon_rc.right - mon_rc.left).max(1),
            (mon_rc.bottom - mon_rc.top).max(1),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    if !acrylic {
        SetLayeredWindowAttributes(h, 0, 0, LWA_ALPHA);
    }
    SetWindowPos(h, HWND_TOPMOST, x, y + slide, w, hgt, SWP_SHOWWINDOW);
    winrust_common::fg::force(h); // a plain SetForegroundWindow may be refused: the card shows, typing goes elsewhere (#72)
    place_ime(h); // before the first keystroke: an IME turned on inside the card must not fall back to (0, 0)
    SetTimer(h, T_CARET, 530, None);
    start_anim(h);
}

unsafe fn hide(h: HWND) {
    st(|s| s.ta = 0.0);
    start_anim(h);
}

fn ease(v: &mut f32, target: f32, k: f32, eps: f32, moving: &mut bool) {
    *v += (target - *v) * k;
    if (*v - target).abs() < eps {
        *v = target;
    } else {
        *moving = true;
    }
}

unsafe fn step(h: HWND) {
    let (alpha, x, y, w, hgt, moving, gone, region, veil, acrylic) = st(|s| {
        let now = Instant::now();
        let dt = s.last.map_or(0.016, |l| (now - l).as_secs_f32()).min(0.05);
        s.last = Some(now);
        let (k, ks) = (1.0 - (-dt * 20.0).exp(), 1.0 - (-dt * 32.0).exp());
        let mut moving = false;
        let want_row = (s.sel - s.top) as f32;
        ease(&mut s.alpha, s.ta, k, 0.004, &mut moving);
        ease(&mut s.height, s.th, k, 0.6, &mut moving);
        ease(&mut s.slide, 0.0, k, 0.6, &mut moving);
        ease(&mut s.sel_f, want_row, ks, 0.01, &mut moving);
        let gone = s.ta == 0.0 && s.alpha == 0.0;
        (s.alpha, s.x, s.y + s.slide as i32, (W as f32 * s.scale) as i32, s.height.round() as i32, moving, gone, s.round_with_region, s.veil as HWND, s.acrylic)
    });
    if !veil.is_null() {
        let veil_a = (alpha * if style().light() { 70.0 } else { 115.0 }).round() as u8;
        SetLayeredWindowAttributes(veil, 0, veil_a, LWA_ALPHA);
    }
    if !acrylic {
        SetLayeredWindowAttributes(h, 0, (alpha * 255.0).round() as u8, LWA_ALPHA);
    }
    // no z-order change: show() put the card on top, and raising it every frame covered the IME candidate list (#138)
    SetWindowPos(h, null_mut(), x, y, w, hgt, SWP_NOACTIVATE | SWP_NOZORDER);
    if region {
        let r = (RADIUS as f32 * st(|s| s.scale)) as i32 * 2;
        SetWindowRgn(h, CreateRoundRectRgn(0, 0, w + 1, hgt + 1, r, r), 1);
    }
    InvalidateRect(h, null(), 0);
    if gone {
        ShowWindow(h, SW_HIDE);
        if !veil.is_null() {
            ShowWindow(veil, SW_HIDE);
        }
        KillTimer(h, T_ANIM);
        KillTimer(h, T_CARET);
    } else if !moving {
        KillTimer(h, T_ANIM);
    }
}

// The pipe query runs on a worker thread: a service that is slow or stuck must never freeze the card
// (Windows killed the launcher once for exactly that). Only the newest query's answer is applied.
const WM_RESULTS: u32 = WM_APP + 8;
static QUERY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ANSWER: std::sync::Mutex<Option<(u64, Vec<String>)>> = std::sync::Mutex::new(None);

unsafe fn refresh(h: HWND) {
    use std::sync::atomic::Ordering::SeqCst;
    let q = st(|s| String::from_utf16_lossy(&s.text));
    let seq = QUERY_SEQ.fetch_add(1, SeqCst) + 1;
    if q.trim().is_empty() {
        return apply_results(h, vec![]);
    }
    let hw = h as isize;
    let mods = st(|s| s.mods.clone());
    let scripts: Vec<_> = st(|s| s.scripts.iter().map(|x| x.2.clone()).collect());
    std::thread::spawn(move || {
        let mut res = quick::answers(&q, &mods, winrust_common::proc::list);
        res.extend(mods_rt::search_rows(&q, &scripts));
        res.extend(ask(&q));
        if QUERY_SEQ.load(SeqCst) == seq {
            *ANSWER.lock().unwrap() = Some((seq, res));
            unsafe { PostMessageW(hw as HWND, WM_RESULTS, 0, 0) };
        }
    });
}

unsafe fn apply_results(h: HWND, res: Vec<String>) {
    st(|s| {
        s.results = res;
        s.menu = None;
        (s.top, s.sel, s.sel_f) = (0, 0, 0.0);
        s.th = target_height(s);
    });
    start_anim(h);
}

unsafe fn open(h: HWND, reveal: bool) {
    if st(|s| s.run) {
        return run_selected(h, reveal && GetKeyState(VK_SHIFT as i32) < 0); // Ctrl+Shift+Enter: as administrator
    }
    let Some(p) = st(|s| if s.rename.is_some() { None } else { s.results.get(s.sel).cloned() }) else { return };
    AllowSetForegroundWindow(u32::MAX); // while we are still in front: what opens may come to the front (#272)
    hide(h);
    if let Some((.., act)) = quick::split(&p) {
        return quick_act(h, act);
    }
    if reveal {
        winrust_common::reveal(&p);
    } else {
        open_path(p);
    }
}

/// Opens a search result. Without Explorer as the shell its folder verb hung for 30 s and ended in "class not registered"
/// (#255): folders go to rust-explorer, the rest off the UI thread.
fn open_path(p: String) {
    use windows_sys::Win32::{System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx}, UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW}};
    std::thread::spawn(move || unsafe {
        if let Some(rx) = winrust_common::file_manager().filter(|_| std::path::Path::new(&p).is_dir())
            && std::process::Command::new(rx).arg(&p).spawn().is_ok()
        {
            return;
        }
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let file = wide(&p);
        let mut ei: SHELLEXECUTEINFOW = zeroed();
        ei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        ei.fMask = SEE_MASK_NOASYNC; // this thread ends right after
        ei.lpFile = file.as_ptr();
        ei.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut ei);
    });
}

/// Run mode: starts the selected row (the typed text unless another row was picked), from the user's folder
/// like the Windows Run box. Only what started goes into the history.
unsafe fn run_selected(h: HWND, admin: bool) {
    let Some(line) = st(|s| s.results.get(s.sel).cloned()) else { return };
    AllowSetForegroundWindow(u32::MAX);
    hide(h);
    if start_cmd(&line, admin) {
        run::remember(&line);
    }
}

/// Starts a command line from the user's folder like the Windows Run box; false (after telling why) if it did not start.
unsafe fn start_cmd(line: &str, admin: bool) -> bool {
    use windows_sys::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW, ShellExecuteExW};
    let (file, args) = run::split_cmd(&run::expand(line), |p| std::path::Path::new(p).exists());
    if !admin && args.is_empty() && winrust_common::open_this_pc(&file) {
        return true;
    }
    let (file, args) = run::control_applet(file, args);
    let file = run::past_alias(&file);
    if !admin && let Some(rx) = winrust_common::replacement_file_manager() {
        use winrust_common::files::{Target, windows_explorer};
        // A bare Explorer command is still available for starting the Windows shell.
        let target = if windows_explorer(&file) && !args.is_empty() { Target::explorer_args(&args) }
            else if args.is_empty() { Target::directory(&file) }
            else { None };
        if let Some(target) = target {
            return target.launch(&rx, false);
        }
    }
    let (verb, file_w, args_w, dir_w) = (wide(if admin { "runas" } else { "open" }), wide(&file), wide(&args), wide(&std::env::var("USERPROFILE").unwrap_or_default()));
    let mut ei: SHELLEXECUTEINFOW = zeroed();
    ei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    ei.fMask = SEE_MASK_FLAG_NO_UI;
    ei.lpVerb = verb.as_ptr();
    ei.lpFile = file_w.as_ptr();
    ei.lpParameters = if args.is_empty() { null() } else { args_w.as_ptr() };
    ei.lpDirectory = dir_w.as_ptr();
    ei.nShow = SW_SHOWNORMAL;
    if ShellExecuteExW(&mut ei) != 0 {
        return true;
    }
    if GetLastError() != ERROR_CANCELLED {
        note(&winrust_common::tf!("Не удалось найти «{}». Проверьте имя и попробуйте ещё раз.", "Windows cannot find '{}'. Make sure you typed the name correctly, and then try again.", ja: "Windows が '{}' を見つけられません。名前が正しいか確認して、もう一度お試しください。", pt: "O Windows não encontrou '{}'. Verifique se digitou o nome corretamente e tente novamente.", zh: "Windows 找不到“{}”。请检查名称拼写是否正确，然后重试。", es: "Windows no encuentra «{}». Asegúrate de que escribiste bien el nombre y vuelve a intentarlo.", de: "Windows kann „{}“ nicht finden. Stellen Sie sicher, dass Sie den Namen richtig eingegeben haben, und versuchen Sie es erneut.", fr: "Windows ne trouve pas « {} ». Vérifiez que le nom est correct, puis réessayez.", tr: "Windows '{}' öğesini bulamıyor. Adı doğru yazdığından emin olup tekrar dene.", tw: "Windows 找不到「{}」。請確定您輸入的名稱正確，然後再試一次。", file), MB_ICONERROR);
    }
    false
}

// What the moderator signed: file → SHA-256 of the checked copy (filled by store_catalog, read when installing).
static CHECKED: std::sync::Mutex<Option<HashMap<String, String>>> = std::sync::Mutex::new(None);

/// The store's catalog with each mod's "checked by a moderator" mark, downloaded at most every 10 minutes (each keystroke
/// asks again). Worker threads only. A missing or wrongly signed verified list just leaves every mod unchecked.
fn store_catalog() -> Option<Vec<(winrust_common::mods::Entry, bool)>> {
    use winrust_common::mods;
    static CACHE: std::sync::Mutex<Option<(Instant, Vec<mods::Entry>)>> = std::sync::Mutex::new(None);
    let cached = CACHE.lock().unwrap().as_ref().filter(|(at, _)| at.elapsed().as_secs() < 600).map(|(_, l)| l.clone());
    let list = match cached {
        Some(l) => l,
        None => {
            let l = mods::catalog()?;
            let signed = mods::fetch(&format!("{}verified.txt", mods::STORE))
                .zip(mods::fetch(&format!("{}verified.sig", mods::STORE)))
                .and_then(|(t, s)| signed::verified(t.as_bytes(), &s, signed::KEY))
                .unwrap_or_default();
            *CHECKED.lock().unwrap() = Some(signed.into_iter().map(|(h, f)| (f, h)).collect());
            *CACHE.lock().unwrap() = Some((Instant::now(), l.clone()));
            l
        }
    };
    let checked = CHECKED.lock().unwrap().clone().unwrap_or_default();
    Some(list.into_iter().map(|e| { let ok = checked.contains_key(&e.file); (e, ok) }).collect())
}

// A mod file downloaded by a worker thread: lParam = Box<(file name, checked mark of its row, text or None)>.
const WM_MODGOT: u32 = WM_APP + 10;

/// Store: shows what the downloaded mod is and does and saves it when the user agrees. A mod marked as checked must be
/// byte for byte the copy the moderator signed; scripts must compile. Startup programs and the script's top level run at once.
unsafe fn mod_got(h: HWND, file: &str, checked: bool, text: Option<String>) {
    use winrust_common::{mods::{self, Mod}, t, tf};
    store_win::refresh(); // the download is over: the store's button stops saying "Downloading"
    let Some(text) = text else {
        return note(&tf!("Не удалось скачать мод {file}. Проверьте подключение к интернету.", "Could not download the mod {file}. Check the internet connection.", ja: "MOD {file} をダウンロードできませんでした。インターネット接続を確認してください。", pt: "Não foi possível baixar o mod {file}. Verifique a conexão com a internet.", zh: "无法下载模组 {file}。请检查网络连接。", es: "No se pudo descargar el mod {file}. Revisa la conexión a internet.", de: "Der Mod {file} konnte nicht heruntergeladen werden. Prüfen Sie die Internetverbindung.", fr: "Impossible de télécharger le mod {file}. Vérifiez votre connexion Internet.", tr: "{file} modu indirilemedi. İnternet bağlantını kontrol et.", tw: "無法下載模組 {file}。請檢查網路連線。"), MB_ICONERROR);
    };
    if checked && CHECKED.lock().unwrap().as_ref().and_then(|c| c.get(file).cloned()) != Some(signed::sha256_hex(text.as_bytes())) {
        return note(&tf!("Мод {file} изменён после проверки модератором и не будет установлен.", "The mod {file} changed after the moderator checked it and will not be installed.", ja: "MOD {file} はモデレーターの確認後に変更されているため、インストールしません。", pt: "O mod {file} mudou depois da verificação do moderador e não será instalado.", zh: "模组 {file} 在审核后被修改过，不会安装。", es: "El mod {file} cambió después de que el moderador lo revisara y no se instalará.", de: "Der Mod {file} wurde nach der Prüfung durch den Moderator geändert und wird nicht installiert.", fr: "Le mod {file} a été modifié après sa vérification par un modérateur et ne sera pas installé.", tr: "{file} modu, moderatörün incelemesinden sonra değişmiş; yüklenmeyecek.", tw: "模組 {file} 在審核人員檢查後已遭修改，因此不會安裝。"), MB_ICONERROR);
    }
    let mark = if checked {
        t!("✓ Проверено модератором WinRust", "✓ Checked by a WinRust moderator", ja: "✓ WinRust モデレーターが確認済み", pt: "✓ Verificado por um moderador da WinRust", zh: "✓ 已由 WinRust 审核员审核", es: "✓ Revisado por un moderador de WinRust", de: "✓ Von einem WinRust-Moderator geprüft", fr: "✓ Vérifié par un modérateur WinRust", tr: "✓ WinRust moderatörü tarafından kontrol edildi", tw: "✓ 已由 WinRust 審核人員檢查")
    } else {
        t!("⚠ Не проверено модератором: ставьте, только если доверяете автору", "⚠ Not checked by a moderator: install only if you trust the author", ja: "⚠ モデレーター未確認: 作者を信頼できる場合のみインストールしてください", pt: "⚠ Não verificado por um moderador: instale só se confiar no autor", zh: "⚠ 未经审核：仅在信任作者时安装", es: "⚠ Sin revisar por un moderador: instálalo solo si confías en el autor", de: "⚠ Nicht von einem Moderator geprüft: Installieren Sie ihn nur, wenn Sie dem Autor vertrauen", fr: "⚠ Non vérifié par un modérateur : installez-le uniquement si vous faites confiance à son auteur", tr: "⚠ Moderatör kontrolünden geçmedi: yalnızca yazara güveniyorsan yükle", tw: "⚠ 未經審核人員檢查：僅在信任作者時安裝")
    };
    let body = if file.ends_with(".rhai") {
        let perms = match script::check(&text) {
            Ok(sc) => sc.perms.describe(),
            Err(e) => return note(&tf!("Мод {file} содержит ошибку:\n{e}", "The mod {file} has an error:\n{e}", ja: "MOD {file} にエラーがあります:\n{e}", pt: "O mod {file} tem um erro:\n{e}", zh: "模组 {file} 有错误：\n{e}", es: "El mod {file} tiene un error:\n{e}", de: "Der Mod {file} enthält einen Fehler:\n{e}", fr: "Le mod {file} contient une erreur :\n{e}", tr: "{file} modunda hata var:\n{e}", tw: "模組 {file} 發生錯誤：\n{e}"), MB_ICONERROR),
        };
        let head = |k| script::header(&text, k).unwrap_or("").to_string();
        let can = if perms.is_empty() {
            t!("Разрешений не просит: только свои хоткеи, команды и уведомления.", "Asks for no permissions: only its own hotkeys, commands and messages.", ja: "権限は不要です: 自分のホットキー、コマンド、通知のみ。", pt: "Não pede permissões: só os próprios atalhos, comandos e mensagens.", zh: "不需要任何权限：只有自己的快捷键、命令和提示。", es: "No pide permisos: solo sus propios atajos, comandos y mensajes.", de: "Verlangt keine Berechtigungen: nur eigene Hotkeys, Befehle und Meldungen.", fr: "Ne demande aucune autorisation : uniquement ses propres raccourcis clavier, commandes et messages.", tr: "İzin istemiyor: yalnızca kendi kısayolları, komutları ve mesajları.", tw: "不需要任何權限：僅使用自身的快速鍵、命令與訊息。").to_string()
        } else {
            tf!("Просит разрешения:\n• {}", "Asks for:\n• {}", ja: "必要な権限:\n• {}", pt: "Pede permissão para:\n• {}", zh: "需要的权限：\n• {}", es: "Pide:\n• {}", de: "Verlangt:\n• {}", fr: "Demande les autorisations suivantes :\n• {}", tr: "İstenen izinler:\n · {}", tw: "要求權限：\n• {}", perms.join("\n• "))
        };
        tf!("{}\nАвтор: {}\n{}\n\n{can}\n\nСкрипт-мод работает в песочнице WinRust: не запускает программы и не трогает ваши файлы.", "{}\nAuthor: {}\n{}\n\n{can}\n\nScript mods run in the WinRust sandbox: they cannot start programs or touch your files.", ja: "{}\n作者: {}\n{}\n\n{can}\n\nスクリプト MOD は WinRust のサンドボックスで動作し、プログラムの起動やファイルへのアクセスはできません。", pt: "{}\nAutor: {}\n{}\n\n{can}\n\nMods de script rodam na sandbox da WinRust: não iniciam programas nem mexem nos seus arquivos.", zh: "{}\n作者：{}\n{}\n\n{can}\n\n脚本模组在 WinRust 沙盒中运行：不能启动程序，也碰不到你的文件。", es: "{}\nAutor: {}\n{}\n\n{can}\n\nLos mods de script se ejecutan en el entorno aislado de WinRust: no pueden abrir programas ni tocar tus archivos.", de: "{}\nAutor: {}\n{}\n\n{can}\n\nSkript-Mods laufen in der WinRust-Sandbox: Sie können keine Programme starten und Ihre Dateien nicht anfassen.", fr: "{}\nAuteur : {}\n{}\n\n{can}\n\nLes mods scriptés s’exécutent dans l’environnement isolé de WinRust : ils ne peuvent ni lancer de programmes ni accéder à vos fichiers.", tr: "{}\nYazar: {}\n{}\n\n{can}\n\nBetik modları WinRust sandbox'ında çalışır: program başlatamaz veya dosyalarına dokunamaz.", tw: "{}\n作者：{}\n{}\n\n{can}\n\n指令碼模組在 WinRust 沙箱中執行：無法啟動程式，也無法存取您的檔案。", head("name"), head("author"), head("description"))
    } else {
        let what: Vec<String> = mods::parse(&text).iter().map(|m| match m {
            Mod::Hotkey { cmd, .. } => format!("{}  {cmd}", t!("клавиши:", "hotkey:", ja: "ホットキー:", pt: "atalho:", zh: "快捷键：", es: "atajo:", de: "Hotkey:", fr: "raccourci clavier :", tr: "kısayol:", tw: "快速鍵：")),
            Mod::Command { name, cmd } => format!("{} {name}  →  {cmd}", t!("команда:", "command:", ja: "コマンド:", pt: "comando:", zh: "命令：", es: "comando:", de: "Befehl:", fr: "commande :", tr: "komut:", tw: "命令：")),
            Mod::Startup { name, cmd } => format!("{} {name}  →  {cmd}", t!("при входе:", "at logon:", ja: "ログオン時:", pt: "ao entrar:", zh: "登录时：", es: "al iniciar sesión:", de: "bei der Anmeldung:", fr: "à l’ouverture de session :", tr: "oturum açınca:", tw: "登入時：")),
        }).collect();
        tf!("Он запускает с вашими обычными правами:\n{}", "It runs, with your normal rights:\n{}", ja: "通常の権限で次を実行します:\n{}", pt: "Ele executa, com seus direitos normais:\n{}", zh: "它会以你的普通权限运行：\n{}", es: "Ejecuta, con tus permisos normales:\n{}", de: "Er führt mit Ihren normalen Rechten aus:\n{}", fr: "Il s’exécute avec vos droits habituels :\n{}", tr: "Normal kullanıcı izninle çalışır:\n{}", tw: "它將以您的一般權限執行：\n{}", what.join("\n"))
    };
    let ask = tf!("Установить мод {file}?\n\n{mark}\n\n{body}", "Install the mod {file}?\n\n{mark}\n\n{body}", ja: "MOD {file} をインストールしますか?\n\n{mark}\n\n{body}", pt: "Instalar o mod {file}?\n\n{mark}\n\n{body}", zh: "安装模组 {file}？\n\n{mark}\n\n{body}", es: "¿Instalar el mod {file}?\n\n{mark}\n\n{body}", de: "Mod {file} installieren?\n\n{mark}\n\n{body}", fr: "Installer le mod {file} ?\n\n{mark}\n\n{body}", tr: "{file} modu yüklensin mi?\n\n{mark}\n\n{body}", tw: "安裝模組 {file}？\n\n{mark}\n\n{body}");
    if ask_box(h, &ask, MB_YESNO | if checked { MB_ICONQUESTION } else { MB_ICONWARNING }) != IDYES {
        return;
    }
    match mods::install(file, &text) {
        Ok(new) => {
            load_mods(h);
            run_startups(&new);
        }
        Err(e) => note(&e, MB_ICONERROR),
    }
    store_win::refresh();
}

/// The `startup` lines: at the card's own start (logon) and when their mod is installed.
unsafe fn run_startups(mods: &[winrust_common::mods::Mod]) {
    for m in mods {
        if let winrust_common::mods::Mod::Startup { cmd, .. } = m {
            run_mod_cmd(cmd);
        }
    }
}

/// A mod's command: a script mod's closure (on a worker thread, so a slow script never freezes the card), else a command line.
unsafe fn run_mod_cmd(cmd: &str) {
    let Some(rest) = cmd.strip_prefix(quick::SCRIPT) else {
        start_cmd(cmd, false);
        return;
    };
    let Some((si, which)) = rest.split_once(':') else { return };
    let Some(sc) = si.parse::<usize>().ok().and_then(|i| st(|s| s.scripts.get(i).and_then(|x| x.2.clone()))) else { return };
    let (hot, idx) = (which.starts_with('h'), which[1..].parse::<usize>().unwrap_or(usize::MAX));
    std::thread::spawn(move || {
        let f = if hot { sc.hotkeys.get(idx).map(|x| &x.1) } else { sc.commands.get(idx).map(|x| &x.1) };
        if let Some(Err(e)) = f.map(|f| sc.call(f, ())) {
            note(&winrust_common::tf!("Ошибка в моде: {e}", "Mod error: {e}", ja: "MOD のエラー: {e}", pt: "Erro no mod: {e}", zh: "模组错误：{e}", es: "Error del mod: {e}", de: "Mod-Fehler: {e}", fr: "Erreur du mod : {e}", tr: "Mod hatası: {e}", tw: "模組錯誤：{e}"), MB_ICONERROR);
        }
    });
}

/// What Enter does on an instant row (quick.rs).
unsafe fn quick_act(h: HWND, act: &str) {
    if let Some((add, checked, file)) = quick::store_act(act) {
        let file = file.to_string();
        if add {
            let hw = h as isize;
            std::thread::spawn(move || {
                let text = winrust_common::mods::fetch(&format!("{}{file}", winrust_common::mods::STORE));
                unsafe { PostMessageW(hw as HWND, WM_MODGOT, 0, Box::into_raw(Box::new((file, checked, text))) as isize) };
            });
        } else {
            let ask = winrust_common::tf!("Удалить мод {file}?", "Remove the mod {file}?", ja: "MOD {file} を削除しますか?", pt: "Remover o mod {file}?", zh: "移除模组 {file}？", es: "¿Quitar el mod {file}?", de: "Mod {file} entfernen?", fr: "Supprimer le mod {file} ?", tr: "{file} modu kaldırılsın mı?", tw: "移除模組 {file}？");
            if ask_box(h, &ask, MB_YESNO | MB_ICONQUESTION) == IDYES {
                if let Err(e) = winrust_common::mods::remove(&file) {
                    note(&e, MB_ICONERROR);
                }
                load_mods(h);
                store_win::refresh();
            }
        }
        return;
    }
    if let Some(text) = act.strip_prefix("copy:") {
        set_clip(text);
    } else if let Some(url) = act.strip_prefix("sopen:") {
        if script::may_open(url) {
            ShellExecuteW(null_mut(), wide("open").as_ptr(), wide(url).as_ptr(), null(), null(), SW_SHOWNORMAL); // a mod's search row: sandbox rules
        }
    } else if let Some(cmd) = act.strip_prefix("run:") {
        run_mod_cmd(cmd);
    } else if let Some(pid) = act.strip_prefix("kill:").and_then(|p| p.parse().ok()) {
        winrust_common::proc::kill(pid);
    } else if act == "store" {
        store_win::open(h);
    } else if act == "mods" {
        if let Some(d) = winrust_common::mods::dir() {
            let _ = fs::create_dir_all(&d);
            open_path(d.to_string_lossy().into_owned());
        }
    }
}

unsafe fn get_clip() -> String {
    use windows_sys::Win32::System::{DataExchange::*, Memory::*};
    if OpenClipboard(null_mut()) == 0 {
        return String::new();
    }
    let g = GetClipboardData(13); // CF_UNICODETEXT
    let mut s = String::new();
    if !g.is_null() {
        let p = GlobalLock(g as _) as *const u16;
        if !p.is_null() {
            let n = (0..).take_while(|&i| *p.add(i) != 0).count();
            s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            GlobalUnlock(g as _);
        }
    }
    CloseClipboard();
    s
}

unsafe fn set_clip(text: &str) {
    use windows_sys::Win32::System::{DataExchange::*, Memory::*};
    let w = wide(text);
    if OpenClipboard(null_mut()) == 0 {
        return;
    }
    EmptyClipboard();
    let g = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
    if !g.is_null() {
        std::ptr::copy_nonoverlapping(w.as_ptr(), GlobalLock(g) as *mut u16, w.len());
        GlobalUnlock(g);
        if SetClipboardData(13, g as _).is_null() {
            GlobalFree(g); // CF_UNICODETEXT refused: the memory is still ours
        }
    }
    CloseClipboard();
}

// Mod hotkeys: ids from MOD_KEY0 up, re-registered on every open so an edited mod file takes effect without a restart.
const MOD_KEY0: i32 = 100;
unsafe fn load_mods(h: HWND) {
    use winrust_common::mods::Mod;
    // an elevated card would run a user-writable file as admin: mods only with normal rights
    if winrust_common::proc::elevated() {
        return;
    }
    let mut mods = winrust_common::mods::load();
    load_scripts();
    // a script's hotkeys and commands join the list as "rhai:<script>:<h|c><n>" commands
    let scripts = st(|s| s.scripts.iter().map(|x| x.2.clone()).collect::<Vec<_>>());
    for (si, sc) in scripts.iter().enumerate() {
        let Some(sc) = sc else { continue };
        for (i, (combo, _)) in sc.hotkeys.iter().enumerate() {
            if let Some((m, vk)) = winrust_common::mods::combo(combo) {
                mods.push(Mod::Hotkey { mods: m, vk, cmd: format!("{}{si}:h{i}", quick::SCRIPT) });
            }
        }
        for (i, (name, _)) in sc.commands.iter().enumerate() {
            mods.push(Mod::Command { name: name.clone(), cmd: format!("{}{si}:c{i}", quick::SCRIPT) });
        }
    }
    let old = st(|s| s.mod_keys.len());
    for i in 0..old {
        UnregisterHotKey(h, MOD_KEY0 + i as i32);
    }
    let mut keys = vec![];
    for m in &mods {
        if let Mod::Hotkey { mods, vk, cmd } = m {
            if RegisterHotKey(h, MOD_KEY0 + keys.len() as i32, mods | MOD_NOREPEAT, *vk) != 0 {
                keys.push(cmd.clone());
            } // taken by another program: skipped
        }
    }
    st(|s| (s.mods, s.mod_keys) = (mods, keys));
    mods_rt::reset(h);
}

/// The script mods, loaded again only when a file is new or changed (loading runs the script's top level). A script that
/// fails to load says why once, and stays out until it is edited.
unsafe fn load_scripts() {
    let Some(d) = winrust_common::mods::dir() else { return };
    let mut files: Vec<(std::path::PathBuf, std::time::SystemTime)> = fs::read_dir(&d).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("rhai")))
        .filter_map(|e| Some((e.path(), e.metadata().ok()?.modified().ok()?)))
        .collect();
    files.sort();
    let old = st(|s| std::mem::take(&mut s.scripts));
    let mut out = vec![];
    for (p, t) in files {
        if let Some(keep) = old.iter().find(|o| o.0 == p && o.1 == t) {
            out.push(keep.clone());
            continue;
        }
        let ctx = script::Ctx { name: p.file_stem().unwrap_or_default().to_string_lossy().into_owned(), dir: d.clone() };
        let loaded = fs::read_to_string(&p).map_err(|e| e.to_string()).and_then(|src| script::load(&src, std::sync::Arc::new(script_host::WinHost), ctx));
        match loaded {
            Ok(sc) => out.push((p, t, Some(std::sync::Arc::new(sc)))),
            Err(e) => {
                note(&winrust_common::tf!("Мод {} не загружен:\n{e}", "The mod {} did not load:\n{e}", ja: "MOD {} を読み込めませんでした:\n{e}", pt: "O mod {} não carregou:\n{e}", zh: "模组 {} 加载失败：\n{e}", es: "El mod {} no se cargó:\n{e}", de: "Der Mod {} wurde nicht geladen:\n{e}", fr: "Le mod {} ne s’est pas chargé :\n{e}", tr: "{} modu yüklenemedi:\n{e}", tw: "模組 {} 載入失敗：\n{e}", p.display()), MB_ICONERROR);
                out.push((p, t, None));
            }
        }
    }
    st(|s| s.scripts = out);
}

fn move_sel(delta: isize) {
    st(|s| {
        if s.results.is_empty() || s.rename.is_some() {
            return;
        }
        s.sel = (s.sel as isize + delta).clamp(0, s.results.len() as isize - 1) as usize;
        if s.sel >= s.top + MAX_ROWS {
            s.top = s.sel + 1 - MAX_ROWS;
        }
        if s.sel < s.top {
            s.top = s.sel;
        }
    });
}

fn row_at(y: i32) -> Option<usize> {
    st(|s| {
        let rel = y as f32 - (INPUT_H + PAD) as f32 * s.scale;
        let row = (rel / (ROW_H as f32 * s.scale)).floor();
        (s.purge.is_none() && rel >= 0.0 && (row as usize) < MAX_ROWS && s.top + (row as usize) < s.results.len()).then(|| s.top + row as usize)
    })
}

unsafe fn on_char(h: HWND, c: u16) {
    if c >= 0x20 && c != 0x7f && st(|s| s.menu.is_none() && s.purge.is_none()) {
        st(|s| {
            if std::mem::take(&mut s.all) {
                s.text.clear(); // typing replaces the selection
            }
            if s.text.len() < 200 {
                s.text.push(c);
            }
        });
        text_changed(h);
    }
}

unsafe fn backspace(h: HWND, word: bool) {
    st(|s| {
        let drop_one = |t: &mut Vec<u16>| {
            if let Some(c) = t.pop() {
                if (0xDC00..0xE000).contains(&c) {
                    t.pop(); // second half of a surrogate pair
                }
            }
        };
        if std::mem::take(&mut s.all) {
            s.text.clear();
        } else {
            drop_one(&mut s.text);
        }
        if word {
            while s.text.last().is_some_and(|c| *c != 0x20) {
                drop_one(&mut s.text);
            }
        }
        s.caret = true;
    });
    text_changed(h);
}

unsafe fn text_changed(h: HWND) {
    st(|s| s.all = false);
    QUERY_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst); // any answer still in flight is for older text
    if st(|s| s.rename.is_some()) {
        // editing a file name: the results must stay put
    } else if st(|s| s.run) {
        // Run mode: history and folder entries are local and quick, no service to ask
        let (res, src): (Vec<_>, Vec<_>) = st(|s| run::suggest(&String::from_utf16_lossy(&s.text), &run::history(), &s.programs)).into_iter().unzip();
        apply_results(h, res);
        st(|s| s.run_src = src);
    } else if st(|s| s.text.is_empty()) {
        KillTimer(h, T_DEBOUNCE);
        st(|s| {
            s.results.clear();
            (s.top, s.sel, s.sel_f) = (0, 0, 0.0);
            s.th = target_height(s);
        });
        start_anim(h);
    } else {
        SetTimer(h, T_DEBOUNCE, 70, None); // wait for a pause in typing before asking
    }
    ime_follow(h); // the caret moved with the text: keep the candidate list under it
    InvalidateRect(h, null(), 0);
}

/// Fonts and frame of the current WinRust style: at start, and again when the topbar broadcasts a style change.
unsafe fn apply_style(main: HWND) {
    let scale = st(|s| s.scale);
    let acrylic = acrylic_enabled();
    st(|s| s.acrylic = acrylic);
    let qual = CLEARTYPE_QUALITY as u32;
    let font = |px: i32, weight: i32, face: &str| {
        CreateFontW(-((px as f32 * scale).round() as i32), 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET as _, 0, 0, qual, 0, wide(face).as_ptr()) as isize
    };
    let face = ui_face();
    let fonts = [font(22, 400, face), font(16, 600, face), font(13, 400, face), font(20, 400, winrust_common::style::icon_face()), font(12, 400, face)];
    for f in st(|s| std::mem::replace(&mut s.fonts, fonts)) {
        if f != 0 {
            DeleteObject(f as _);
        }
    }
    let ex = GetWindowLongPtrW(main, GWL_EXSTYLE);
    if acrylic {
        if ex & (WS_EX_LAYERED as isize) != 0 {
            SetWindowLongPtrW(main, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as isize));
        }
    } else if ex & (WS_EX_LAYERED as isize) == 0 {
        SetWindowLongPtrW(main, GWL_EXSTYLE, ex | (WS_EX_LAYERED as isize));
    }
    // Windows 11: rounded corners (square in the terminal and tiling styles), dark frame, border colour. Windows 10 rejects the corner attribute.
    let square = style().square();
    let (round, dark, border) = (if square { 1i32 } else { 2i32 }, !style().light() as i32, rgb(c_border()) as i32);
    let hr = DwmSetWindowAttribute(main, 33, &round as *const _ as _, 4);
    DwmSetWindowAttribute(main, 20, &dark as *const _ as _, 4);
    DwmSetWindowAttribute(main, 34, &border as *const _ as _, 4);
    set_dwm_acrylic(main, acrylic, rgb(c_bg()));
    st(|s| s.round_with_region = hr != 0 && !square && !acrylic);
    if square || acrylic {
        SetWindowRgn(main, null_mut(), 1);
    }
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if m == winrust_common::style::msg() {
        winrust_common::style::reload();
        apply_style(h);
        InvalidateRect(h, null(), 0);
        return 0;
    }
    match m {
        WM_HOTKEY if wp >= MOD_KEY0 as usize => {
            if let Some(cmd) = st(|s| s.mod_keys.get(wp - MOD_KEY0 as usize).cloned()) {
                run_mod_cmd(&cmd);
            }
            0
        }
        WM_HOTKEY if wp == 3 => {
            store_win::open(h); // id 3: the topbar's Start banner opens the mod store window
            0
        }
        WM_HOTKEY => {
            // id 1: our Alt+Space; 2: the topbar asks for Run mode (Win+R). The same key again closes, the other switches.
            let run = wp == 2;
            if IsWindowVisible(h) != 0 && st(|s| s.ta > 0.0 && s.run == run) { hide(h) } else { show(h, run) }
            0
        }
        WM_ACTIVATE => {
            if (wp & 0xffff) as u32 == WA_INACTIVE && st(|s| s.ta > 0.0 && !s.busy && !matches!(s.purge, Some(Purge::Scanning(_) | Purge::Working(_)))) {
                hide(h);
            }
            0
        }
        WM_TIMER => {
            match wp {
                T_DEBOUNCE => {
                    KillTimer(h, T_DEBOUNCE);
                    refresh(h);
                }
                T_ANIM => step(h),
                mods_rt::T_MODS => mods_rt::tick(),
                T_CARET => {
                    st(|s| s.caret = !s.caret);
                    InvalidateRect(h, null(), 0);
                }
                _ => {}
            }
            0
        }
        WM_CHAR => {
            on_char(h, wp as u16);
            0
        }
        mods_rt::WM_EXPAND => {
            mods_rt::expand(wp);
            0
        }
        0x031D => {
            mods_rt::clipboard_changed(); // WM_CLIPBOARDUPDATE: a mod listens to `on clipboard`
            0
        }
        WM_MODGOT => {
            let (file, checked, text) = *Box::from_raw(lp as *mut (String, bool, Option<String>));
            mod_got(h, &file, checked, text);
            0
        }
        WM_PURGE => {
            let p = *Box::from_raw(lp as *mut Purge);
            set_purge(h, Some(p));
            0
        }
        WM_KEYDOWN => {
            if st(|s| s.purge.is_some()) {
                let idle = st(|s| matches!(s.purge, Some(Purge::Confirm { .. } | Purge::Done { .. })));
                match wp as u16 {
                    VK_ESCAPE if idle => close_purge(h),
                    VK_ESCAPE => hide(h), // the work goes on; its result is shown on the next open
                    VK_RETURN => purge_press(h, st(|s| match &s.purge {
                        Some(Purge::Confirm { hot, .. } | Purge::Done { hot, .. }) => *hot,
                        _ => 0,
                    })),
                    VK_LEFT | VK_RIGHT | VK_TAB => {
                        let n = st(|s| purge_buttons(s).len());
                        st(|s| {
                            if let Some(Purge::Confirm { hot, .. } | Purge::Done { hot, .. }) = s.purge.as_mut() {
                                *hot = if n > 1 { 1 - *hot } else { 0 };
                            }
                        });
                        InvalidateRect(h, null(), 0);
                    }
                    _ => {}
                }
                return 0;
            }
            if st(|s| s.menu.is_some()) {
                match wp as u16 {
                    VK_ESCAPE => close_menu(h),
                    VK_RETURN => run_menu(h, st(|s| s.menu.as_ref().map_or(0, |m| m.hot))),
                    k @ (VK_UP | VK_DOWN) => {
                        st(|s| {
                            if let Some(m) = s.menu.as_mut() {
                                m.hot = if k == VK_DOWN { (m.hot + 1) % menu_len() } else { (m.hot + menu_len() - 1) % menu_len() };
                            }
                        });
                        InvalidateRect(h, null(), 0);
                    }
                    _ => {}
                }
                return 0;
            }
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            match wp as u16 {
                VK_ESCAPE => {
                    if st(|s| s.rename.is_some()) { end_rename(h, None) } else { hide(h) }
                }
                VK_RETURN => {
                    if st(|s| s.rename.is_some()) { finish_rename(h) } else { open(h, ctrl) }
                }
                VK_DOWN => move_sel(1),
                VK_UP => move_sel(-1),
                VK_NEXT => move_sel(MAX_ROWS as isize),
                VK_PRIOR => move_sel(-(MAX_ROWS as isize)),
                VK_BACK => backspace(h, ctrl),
                // shortcut: no partial selection: copy/cut take the whole field (#289)
                0x41 if ctrl => {
                    st(|s| s.all = !s.text.is_empty());
                    InvalidateRect(h, null(), 0);
                }
                VK_DELETE if st(|s| s.all) => backspace(h, false),
                0x43 if ctrl => set_clip(&st(|s| String::from_utf16_lossy(&s.text))),
                0x58 if ctrl => {
                    set_clip(&st(|s| String::from_utf16_lossy(&std::mem::take(&mut s.text))));
                    text_changed(h);
                }
                0x56 if ctrl => get_clip().lines().next().unwrap_or("").encode_utf16().for_each(|c| on_char(h, c)),
                VK_TAB if st(|s| s.run) => {
                    // completes the input with the selected row (a folder row ends in \, so its entries show next)
                    if let Some(r) = st(|s| s.results.get(s.sel).cloned()) {
                        st(|s| (s.text, s.caret) = (r.encode_utf16().collect(), true));
                        text_changed(h);
                    }
                }
                _ => return 0,
            }
            start_anim(h);
            0
        }
        WM_MOUSEMOVE => {
            // Windows also sends this when the content under a *still* cursor changes (window appears,
            // rows move), and a resting hand jitters: only a real movement (>= 8 px) may take the
            // selection away from the keyboard.
            let pos = ((lp & 0xffff) as i16 as i32, ((lp >> 16) & 0xffff) as i16 as i32);
            if st(|s| s.purge.is_some()) {
                if let Some(i) = purge_hit(pos.0, pos.1) {
                    let changed = st(|s| match s.purge.as_mut() {
                        Some(Purge::Confirm { hot, .. } | Purge::Done { hot, .. }) => std::mem::replace(hot, i) != i,
                        _ => false,
                    });
                    if changed {
                        InvalidateRect(h, null(), 0);
                    }
                }
                return 0;
            }
            if let Some(hit) = menu_hit(pos.0, pos.1) {
                if let Some(i) = hit {
                    if st(|s| s.menu.as_mut().is_some_and(|m| std::mem::replace(&mut m.hot, i) != i)) {
                        InvalidateRect(h, null(), 0);
                    }
                }
                return 0;
            }
            let moved = st(|s| {
                let far = (pos.0 - s.mouse.0).abs() + (pos.1 - s.mouse.1).abs() >= 8;
                if far {
                    s.mouse = pos;
                }
                far
            });
            if let Some(i) = moved.then(|| row_at(pos.1)).flatten() {
                if st(|s| std::mem::replace(&mut s.sel, i)) != i {
                    start_anim(h);
                }
            }
            0
        }
        WM_MOUSEWHEEL => {
            if st(|s| s.menu.is_some() || s.purge.is_some()) {
                return 0;
            }
            move_sel(if ((wp >> 16) as i16) > 0 { -1 } else { 1 });
            start_anim(h);
            0
        }
        WM_LBUTTONUP => {
            if st(|s| s.purge.is_some()) {
                if let Some(i) = purge_hit((lp & 0xffff) as i16 as i32, ((lp >> 16) & 0xffff) as i16 as i32) {
                    purge_press(h, i);
                }
                return 0;
            }
            match menu_hit((lp & 0xffff) as i16 as i32, ((lp >> 16) & 0xffff) as i16 as i32) {
                Some(Some(i)) => return { run_menu(h, i); 0 },
                Some(None) => return { close_menu(h); 0 },
                None => {}
            }
            if let Some(i) = row_at(((lp >> 16) & 0xffff) as i16 as i32) {
                st(|s| s.sel = i);
                open(h, false);
            }
            0
        }
        WM_RBUTTONUP => {
            let (x, y) = ((lp & 0xffff) as i16 as i32, ((lp >> 16) & 0xffff) as i16 as i32);
            match row_at(y) {
                Some(i) if st(|s| s.rename.is_none() && s.purge.is_none() && !s.run && s.results.get(i).is_some_and(|r| quick::split(r).is_none())) => open_menu(h, i, x, y),
                _ => close_menu(h),
            }
            0
        }
        WM_RESULTS => {
            let a = ANSWER.lock().unwrap().take();
            // drop answers to queries the user has typed past, or that arrive after the card closed
            if let Some((seq, res)) = a {
                if seq == QUERY_SEQ.load(std::sync::atomic::Ordering::SeqCst) && st(|s| s.ta > 0.0 && s.rename.is_none()) {
                    apply_results(h, res);
                }
            }
            0
        }
        WM_IME_STARTCOMPOSITION | WM_IME_COMPOSITION => {
            place_ime(h);
            DefWindowProcW(h, m, wp, lp)
        }
        // the input method changed (a different IME, a different keyboard layout, or the IME was switched on again): the old
        // position is gone with it, so state it once more. Without this the candidate list of the newly picked IME opened at
        // the screen's top-left corner, because a popup with no child controls has nothing for the IME to anchor to.
        WM_INPUTLANGCHANGE | WM_IME_SETCONTEXT | WM_SETFOCUS => {
            ime_follow(h);
            DefWindowProcW(h, m, wp, lp)
        }
        // TSF input methods ask the window where the composition and the candidate list go instead of being told
        WM_IME_REQUEST => {
            let r = ime_request(h, wp, lp);
            if r != 0 { r } else { DefWindowProcW(h, m, wp, lp) }
        }
        WM_ICONS => {
            let done = std::mem::take(&mut *ICONS_DONE.lock().unwrap());
            st(|s| {
                for (p, i) in done {
                    if let Some(old) = s.icons.insert(p, i).filter(|o| *o != 0 && *o != i) {
                        DestroyIcon(old as _);
                    }
                }
            });
            InvalidateRect(h, null(), 0);
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint(h);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

// ---------------------------------------------------------------- right-click actions

// item 3 is "Add to Start" / "Remove from Start" (the label is picked when drawing)
fn menu_labels() -> [&'static str; 7] {
    [
        winrust_common::t!("Открыть", "Open", ja: "開く", pt: "Abrir", zh: "打开", es: "Abrir", de: "Öffnen", fr: "Ouvrir", tr: "Aç", tw: "開啟", ko: "열기"),
        winrust_common::t!("Запуск от имени администратора", "Run as administrator", ja: "管理者として実行", pt: "Executar como administrador", zh: "以管理员身份运行", es: "Ejecutar como administrador", de: "Als Administrator ausführen", fr: "Exécuter en tant qu’administrateur", tr: "Yönetici olarak çalıştır", tw: "以系統管理員身分執行", ko: "관리자 권한으로 실행"),
        winrust_common::t!("Показать в папке", "Show in folder", ja: "フォルダーで表示", pt: "Mostrar na pasta", zh: "在文件夹中显示", es: "Mostrar en la carpeta", de: "Im Ordner anzeigen", fr: "Afficher dans le dossier", tr: "Klasörde göster", tw: "在資料夾中顯示", ko: "폴더에서 보기"),
        winrust_common::t!("Добавить в Пуск", "Add to Start", ja: "スタートに追加", pt: "Adicionar ao Iniciar", zh: "添加到开始菜单", es: "Agregar a Inicio", de: "Zu Start hinzufügen", fr: "Ajouter à Démarrer", tr: "Başlat'a ekle", tw: "新增至開始功能表", ko: "시작 메뉴에 추가"),
        winrust_common::t!("Переименовать", "Rename", ja: "名前の変更", pt: "Renomear", zh: "重命名", es: "Cambiar nombre", de: "Umbenennen", fr: "Renommer", tr: "Yeniden adlandır", tw: "重新命名", ko: "이름 바꾸기"),
        winrust_common::t!("В корзину", "Move to Recycle Bin", ja: "ごみ箱に移動", pt: "Mover para a Lixeira", zh: "移动到回收站", es: "Mover a la Papelera de reciclaje", de: "In den Papierkorb verschieben", fr: "Déplacer vers la Corbeille", tr: "Geri Dönüşüm Kutusu'na taşı", tw: "移至資源回收筒", ko: "휴지통으로 이동"),
        winrust_common::t!("Удалить навсегда и очистить реестр", "Delete forever + clean registry", ja: "完全に削除してレジストリを整理", pt: "Excluir para sempre e limpar o registro", zh: "永久删除并清理注册表", es: "Eliminar para siempre + limpiar el registro", de: "Endgültig löschen + Registrierung bereinigen", fr: "Supprimer définitivement et nettoyer le registre", tr: "Kalıcı sil + kayıt defterini temizle", tw: "永久刪除並清理登錄檔", ko: "영구 삭제 및 레지스트리 정리"),
    ]
}

fn menu_len() -> usize {
    7
}

/// topbar's Start list: one path per line (the same file topbar reads when its Start panel opens).
fn start_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("topbar-start.txt")
}

fn start_pins() -> Vec<String> {
    fs::read_to_string(start_file()).map(|s| s.lines().filter(|l| !l.is_empty()).map(String::from).collect()).unwrap_or_default()
}

fn start_pinned(p: &str) -> bool {
    start_pins().iter().any(|x| x.eq_ignore_ascii_case(p))
}

fn start_toggle(p: &str) {
    let mut v = start_pins();
    match v.iter().position(|x| x.eq_ignore_ascii_case(p)) {
        Some(i) => drop(v.remove(i)),
        None => v.push(p.to_string()),
    }
    let _ = fs::write(start_file(), v.join("\n"));
}
const MENU_W: i32 = 270;
const MENU_ITEM_H: i32 = 32;
const MENU_PAD: i32 = 6;
const DANGER: Rgb = (248, 113, 113);

struct MenuSt {
    x: i32,
    y: i32,
    hot: usize,
    path: String,
}

/// Modal box over the card; `busy` keeps the card from closing when it loses focus to the box.
unsafe fn ask_box(h: HWND, text: &str, flags: u32) -> i32 {
    st(|s| s.busy = true);
    let r = MessageBoxW(h, wide(text).as_ptr(), wide("rs launcher").as_ptr(), flags | MB_TOPMOST | MB_SETFOREGROUND);
    st(|s| s.busy = false);
    r
}

/// Drive roots, system and profile folders are never touched from here.
fn protected(p: &str) -> bool {
    let l = p.trim_end_matches('\\').to_lowercase();
    if !l.contains('\\') {
        return true; // "c:"
    }
    let var = |k: &str| std::env::var(k).ok().map(|v| v.trim_end_matches('\\').to_lowercase());
    let win = var("SystemRoot");
    if win.as_ref().is_some_and(|w| l == *w || l.starts_with(&format!("{w}\\"))) {
        return true;
    }
    let profile = var("USERPROFILE");
    let users = profile.as_ref().and_then(|p| p.rsplit_once('\\').map(|(d, _)| d.to_string()));
    ["ProgramFiles", "ProgramFiles(x86)", "ProgramData"].iter().filter_map(|k| var(k)).chain(profile).chain(users).any(|x| l == x)
}

// The menu is drawn inside the card (no system popup: that one is light-themed and its modal loop
// stalls the animation timers). x/y are client pixels of the click.
fn menu_rect(s: &St, m: &MenuSt) -> (i32, i32, i32, i32) {
    let p = |v: i32| (v as f32 * s.scale).round() as i32;
    let (w, h) = (p(MENU_W), p(MENU_PAD) * 2 + menu_len() as i32 * p(MENU_ITEM_H));
    let l = m.x.min(p(W) - w - p(6)).max(p(6));
    let t = m.y.min(s.height.round() as i32 - h - p(6)).max(0);
    (l, t, l + w, t + h)
}

/// None = no menu open; Some(None) = click outside it; Some(Some(i)) = on item i.
fn menu_hit(x: i32, y: i32) -> Option<Option<usize>> {
    st(|s| {
        let m = s.menu.as_ref()?;
        let (l, t, r, b) = menu_rect(s, m);
        let p = |v: i32| (v as f32 * s.scale).round() as i32;
        Some((x >= l && x < r && y >= t && y < b).then(|| (((y - t - p(MENU_PAD)) / p(MENU_ITEM_H)).max(0) as usize).min(menu_len() - 1)))
    })
}

unsafe fn open_menu(h: HWND, row: usize, x: i32, y: i32) {
    st(|s| {
        if let Some(path) = s.results.get(row).cloned() {
            s.sel = row;
            s.menu = Some(MenuSt { x, y, hot: 0, path });
            s.th = target_height(s); // room for the menu even under a single result
        }
    });
    start_anim(h);
}

unsafe fn close_menu(h: HWND) {
    st(|s| {
        if s.menu.take().is_some() {
            s.th = target_height(s);
        }
    });
    start_anim(h);
    InvalidateRect(h, null(), 0);
}

unsafe fn run_menu(h: HWND, i: usize) {
    let Some(p) = st(|s| s.menu.as_ref().map(|m| m.path.clone())) else { return };
    close_menu(h);
    match i {
        0 => open(h, false),
        1 => {
            hide(h);
            ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide(&p).as_ptr(), null(), null(), SW_SHOWNORMAL);
        }
        2 => open(h, true),
        3 => start_toggle(&p),
        4 => begin_rename(h, &p),
        _ => remove(h, &p, i == 6),
    }
}

/// Rename happens in the input box itself: it shows the current name, Enter applies, Esc cancels.
unsafe fn begin_rename(h: HWND, p: &str) {
    if protected(p) {
        ask_box(h, winrust_common::t!("Это защищённое системное расположение.", "This is a protected system location.", ja: "これは保護されたシステムの場所です。", pt: "Este é um local protegido do sistema.", zh: "这是受保护的系统位置。", es: "Esta es una ubicación protegida del sistema.", de: "Dies ist ein geschützter Systemspeicherort.", fr: "Cet emplacement système est protégé.", tr: "Burası korumalı bir sistem konumu.", tw: "這是受保護的系統位置。"), MB_OK | MB_ICONWARNING);
        return;
    }
    KillTimer(h, T_DEBOUNCE);
    st(|s| {
        let name = p.rsplit('\\').next().unwrap_or(p);
        s.saved = std::mem::replace(&mut s.text, name.encode_utf16().collect());
        s.rename = Some(p.to_string());
        s.all = false;
        s.caret = true;
    });
    InvalidateRect(h, null(), 0);
}

unsafe fn end_rename(h: HWND, renamed_to: Option<String>) {
    st(|s| {
        if let (Some(old), Some(new)) = (s.rename.take(), renamed_to) {
            if let Some(r) = s.results.iter_mut().find(|r| **r == old) {
                *r = new;
            }
        }
        s.text = std::mem::take(&mut s.saved);
        s.all = false;
    });
    InvalidateRect(h, null(), 0);
}

unsafe fn finish_rename(h: HWND) {
    let Some(old) = st(|s| s.rename.clone()) else { return };
    let new = st(|s| String::from_utf16_lossy(&s.text)).trim().to_string();
    let (dir, cur) = old.rsplit_once('\\').unwrap_or(("", &old));
    if new.is_empty() || new.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
        ask_box(h, "A name cannot be empty or contain \\ / : * ? \" < > |", MB_OK | MB_ICONWARNING);
        return; // stay in rename mode so it can be fixed
    }
    let dst = format!("{dir}\\{new}");
    if new != cur {
        if let Err(e) = fs::rename(&old, &dst) {
            ask_box(h, &format!("Cannot rename:\n{e}"), MB_OK | MB_ICONERROR);
            return;
        }
    }
    end_rename(h, Some(dst));
}

fn recycle(p: &str) -> Result<(), String> {
    let from: Vec<u16> = p.encode_utf16().chain([0, 0]).collect(); // double-NUL list
    let mut op: SHFILEOPSTRUCTW = unsafe { zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    // no FOF_NOCONFIRMATION: when an item is too big for the bin Windows asks before deleting it for good
    op.fFlags = (FOF_ALLOWUNDO | FOF_SILENT | FOF_NOERRORUI) as u16;
    let rc = unsafe { SHFileOperationW(&mut op) };
    let aborted = op.fAnyOperationsAborted;
    if rc != 0 || aborted != 0 { Err(format!("Recycle Bin refused it (code {rc})")) } else { Ok(()) }
}

fn note(text: &str, flags: u32) {
    unsafe { MessageBoxW(null_mut(), wide(text).as_ptr(), wide("rs launcher").as_ptr(), flags | MB_TOPMOST | MB_SETFOREGROUND) };
}

/// Recycle Bin: reversible, no question asked. "Delete forever" opens the purge panel instead.
unsafe fn remove(h: HWND, p: &str, purge: bool) {
    if protected(p) {
        ask_box(h, winrust_common::t!("Это защищённое системное расположение.", "This is a protected system location.", ja: "これは保護されたシステムの場所です。", pt: "Este é um local protegido do sistema.", zh: "这是受保护的系统位置。", es: "Esta es una ubicación protegida del sistema.", de: "Dies ist ein geschützter Systemspeicherort.", fr: "Cet emplacement système est protégé.", tr: "Burası korumalı bir sistem konumu.", tw: "這是受保護的系統位置。"), MB_OK | MB_ICONWARNING);
        return;
    }
    if purge {
        return begin_purge(h, p);
    }
    hide(h);
    let p = p.to_string();
    std::thread::spawn(move || {
        if let Err(e) = recycle(&p) {
            note(&format!("Cannot delete:\n{e}"), MB_OK | MB_ICONERROR);
        }
    });
}

// ---------------------------------------------------------------- delete forever
//
// Drawn inside the card, in three stages, never touching anything before the user has seen the list:
//   Scanning  count the files, find the registry entries (read-only, on a thread)
//   Confirm   show all of it; Cancel is the default button
//   Working   delete the files; only if every one is gone: back up the registry entries to a .reg, then remove them
//   Done      what happened, with the backup file one click away

const WM_PURGE: u32 = WM_APP + 7; // lParam = Box<Purge> from a worker thread
const PANEL_H: i32 = 300;
const LIST_MAX: usize = 4;

enum Purge {
    Scanning(String),
    Confirm { path: String, files: u64, bytes: u64, hits: Vec<regsweep::Hit>, hot: usize }, // hot: 0 Cancel, 1 Delete
    Working(String),
    Done { path: String, title: String, lines: Vec<String>, ok: bool, backup: Option<String>, hot: usize }, // hot: 0 Close, 1 Show backup
}

fn post(h: isize, p: Purge) {
    unsafe { PostMessageW(h as HWND, WM_PURGE, 0, Box::into_raw(Box::new(p)) as isize) };
}

/// (files, bytes) under `p`; links are counted, never followed.
fn measure(p: &std::path::Path) -> (u64, u64) {
    use std::os::windows::fs::MetadataExt;
    let Ok(m) = fs::symlink_metadata(p) else { return (0, 0) };
    if m.file_attributes() & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != FILE_ATTRIBUTE_DIRECTORY {
        return (1, m.len());
    }
    fs::read_dir(p).map_or((0, 0), |rd| rd.flatten().map(|e| measure(&e.path())).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1)))
}

/// Deletes `p` bottom-up, carrying on past failures. Read-only files are unlocked first; junctions and
/// symlinks are removed as links (what they point to is never touched). Returns what could not be removed.
fn wipe(p: &std::path::Path, failed: &mut Vec<String>) {
    use std::os::windows::fs::MetadataExt;
    let Ok(m) = fs::symlink_metadata(p) else { return }; // already gone
    let attrs = m.file_attributes();
    let (dir, link) = (attrs & FILE_ATTRIBUTE_DIRECTORY != 0, attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0);
    let before = failed.len();
    if dir && !link {
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                wipe(&e.path(), failed);
            }
        }
        if failed.len() > before {
            return; // a child stayed, so the folder cannot go either; the child is already reported
        }
    }
    if !link && m.permissions().readonly() {
        let mut perm = m.permissions();
        perm.set_readonly(false);
        let _ = fs::set_permissions(p, perm);
    }
    if let Err(e) = if dir { fs::remove_dir(p) } else { fs::remove_file(p) } {
        failed.push(format!("{}  ({})", p.display(), e.kind()));
    }
}

fn size_text(b: u64) -> String {
    let (v, u) = match b {
        0..1024 => return format!("{b} B"),
        ..1_048_576 => (b as f64 / 1024.0, "KB"),
        ..1_073_741_824 => (b as f64 / 1_048_576.0, "MB"),
        _ => (b as f64 / 1_073_741_824.0, "GB"),
    };
    format!("{v:.1} {u}")
}

/// "3 файла", "3 files", "3 ファイル", "3 arquivos", "3 个文件": Russian needs three forms, the others one.
fn count_text(n: usize, ru: (&str, &str, &str), en: &str, ja: &str, pt: &str, zh: &str) -> String {
    match winrust_common::lang!() {
        winrust_common::Lang::Ru => format!("{n} {}", match (n % 10, n % 100) {
            (1, x) if x != 11 => ru.0,
            (2..=4, x) if !(12..=14).contains(&x) => ru.1,
            _ => ru.2,
        }),
        winrust_common::Lang::Es => format!("{n} {}", match (en, n == 1) {
            ("file", true) => "archivo",
            ("file", false) => "archivos",
            ("item", true) => "elemento",
            ("item", false) => "elementos",
            ("registry entry", true) => "entrada del registro",
            ("registry entry", false) => "entradas del registro",
            (_, true) => "resultado",
            _ => "resultados",
        }),
        winrust_common::Lang::De => format!("{n} {}", match (en, n == 1) {
            ("file", true) => "Datei",
            ("file", false) => "Dateien",
            ("item", true) => "Element",
            ("item", false) => "Elemente",
            ("registry entry", true) => "Registrierungseintrag",
            ("registry entry", false) => "Registrierungseinträge",
            (_, true) => "Ergebnis",
            _ => "Ergebnisse",
        }),
        winrust_common::Lang::Fr => format!("{n} {}", match (en, n == 1) {
            ("file", true) => "fichier",
            ("file", false) => "fichiers",
            ("item", true) => "élément",
            ("item", false) => "éléments",
            ("registry entry", true) => "entrée du registre",
            ("registry entry", false) => "entrées du registre",
            (_, true) => "résultat",
            _ => "résultats",
        }),
        winrust_common::Lang::Tr => format!("{n} {}", match (en, n == 1) {
            ("file", true) => "dosya",
            ("file", false) => "dosya",
            ("item", true) => "öğe",
            ("item", false) => "öğe",
            ("registry entry", true) => "kayıt defteri girdisi",
            ("registry entry", false) => "kayıt defteri girdisi",
            (_, true) => "sonuç",
            _ => "sonuç",
        }),
        winrust_common::Lang::ZhTw => format!("{n} {}", match (en, n == 1) {
            ("file", true) => "個檔案",
            ("file", false) => "個檔案",
            ("item", true) => "個項目",
            ("item", false) => "個項目",
            ("registry entry", true) => "個登錄檔項目",
            ("registry entry", false) => "個登錄檔項目",
            (_, true) => "筆結果",
            _ => "筆結果",
        }),
        winrust_common::Lang::Ko => format!("{n}{}", match en {
            "file" => "개 파일",
            "item" => "개 항목",
            "registry entry" => "개 레지스트리 항목",
            _ => "개 결과",
        }),
        winrust_common::Lang::Ja => format!("{n} {ja}"),
        winrust_common::Lang::Pt => format!("{n} {pt}"),
        winrust_common::Lang::Zh => format!("{n} {zh}"),
        winrust_common::Lang::En | winrust_common::Lang::Cs => format!("{n} {en}{}", if n == 1 { "" } else { "s" }),
    }
}

fn files_text(n: usize) -> String {
    count_text(n, ("файл", "файла", "файлов"), "file", "ファイル", "arquivo", "个文件")
}

fn items_text(n: usize) -> String {
    count_text(n, ("элемент", "элемента", "элементов"), "item", "項目", "item", "个项目")
}

fn entries_text(n: usize) -> String {
    count_text(n, ("запись", "записи", "записей"), "registry entry", "エントリ", "entrada", "个注册表项")
}

fn results_text(n: usize) -> String {
    count_text(n, ("результат", "результата", "результатов"), "result", "件", "resultado", "个结果")
}

/// %LOCALAPPDATA%\rs-search\registry-backups\2026-11-15 10-42-07  name.reg
fn backup_path(p: &str) -> std::path::PathBuf {
    let mut t = unsafe { zeroed() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    let t: windows_sys::Win32::Foundation::SYSTEMTIME = t;
    let name: String = p.rsplit('\\').next().unwrap_or("item").chars().map(|c| if c.is_alphanumeric() || " .-_".contains(c) { c } else { '_' }).take(60).collect();
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| std::env::temp_dir().display().to_string());
    std::path::Path::new(&base)
        .join(r"rs-search\registry-backups")
        .join(format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}  {name}.reg", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond))
}

unsafe fn set_purge(h: HWND, p: Option<Purge>) {
    st(|s| {
        s.menu = None;
        s.purge = p;
        s.th = target_height(s);
    });
    start_anim(h);
    InvalidateRect(h, null(), 0);
}

unsafe fn begin_purge(h: HWND, p: &str) {
    set_purge(h, Some(Purge::Scanning(p.into())));
    let (hw, path) = (h as isize, p.to_string());
    std::thread::spawn(move || {
        let (files, bytes) = measure(std::path::Path::new(&path));
        let hits = regsweep::scan(&path);
        post(hw, Purge::Confirm { path, files, bytes, hits, hot: 0 });
    });
}

unsafe fn run_purge(h: HWND) {
    let Some((path, hits)) = st(|s| match s.purge.take() {
        Some(Purge::Confirm { path, hits, .. }) => Some((path, hits)),
        other => {
            s.purge = other;
            None
        }
    }) else {
        return;
    };
    set_purge(h, Some(Purge::Working(path.clone())));
    let hw = h as isize;
    std::thread::spawn(move || {
        let (files, bytes) = measure(std::path::Path::new(&path));
        let mut failed = Vec::new();
        wipe(std::path::Path::new(&path), &mut failed);
        let done = |title: &str, lines: Vec<String>, ok: bool, backup: Option<String>| Purge::Done { path: path.clone(), title: title.into(), lines, ok, backup, hot: 0 };
        if !failed.is_empty() {
            let mut lines = vec![winrust_common::tf!("{} не удалось удалить (используется или нет доступа):", "{} could not be removed (in use or access denied):", ja: "{} を削除できませんでした（使用中またはアクセス拒否）:", pt: "{} não puderam ser removidos (em uso ou acesso negado):", zh: "{} 无法删除（正在使用或拒绝访问）：", es: "No se pudieron quitar {} (en uso o acceso denegado):", de: "Nicht entfernbar: {} (in Verwendung oder Zugriff verweigert):", fr: "{} n’a pas pu être supprimé (utilisé ou accès refusé) :", tr: "{} kaldırılamadı (kullanımda veya erişim reddedildi):", tw: "無法移除 {}（使用中或存取被拒）：", items_text(failed.len()))];
            lines.extend(failed.iter().take(3).cloned());
            if failed.len() > 3 {
                lines.push(winrust_common::tf!("… и ещё {}", "... and {} more", ja: "…ほか {} 件", pt: "... e mais {}", zh: "……另有 {} 项", es: "... y {} más", de: "… und {} weitere", fr: "… et {} de plus", tr: "... ve {} tane daha", tw: "……另有 {} 項", failed.len() - 3));
            }
            lines.push(winrust_common::t!("Реестр не тронут. Закройте использующую их программу и попробуйте снова.", "The registry was not touched. Close the program using them and try again.", ja: "レジストリは変更していません。使用中のプログラムを閉じて、もう一度お試しください。", pt: "O registro não foi alterado. Feche o programa que os usa e tente de novo.", zh: "未改动注册表。请关闭正在使用它们的程序后重试。", es: "No se tocó el registro. Cierra el programa que los usa y vuelve a intentarlo.", de: "Die Registrierung wurde nicht angetastet. Schließen Sie das Programm, das sie verwendet, und versuchen Sie es erneut.", fr: "Le registre n’a pas été modifié. Fermez le programme qui les utilise, puis réessayez.", tr: "Kayıt defterine dokunulmadı. Bunları kullanan programı kapatıp tekrar dene.", tw: "登錄檔未被更動。請關閉正在使用它們的程式後再試一次。").into());
            return post(hw, done(winrust_common::t!("Часть файлов осталась", "Some files are still there", ja: "一部のファイルが残っています", pt: "Alguns arquivos ainda estão lá", zh: "仍有部分文件未删除", es: "Algunos archivos siguen ahí", de: "Einige Dateien sind noch vorhanden", fr: "Certains fichiers sont toujours présents", tr: "Bazı dosyalar hâlâ duruyor", tw: "仍有部分檔案存在"), lines, false, None));
        }
        let mut lines = vec![winrust_common::tf!("{} удалено ({})", "{} removed ({})", ja: "{} 削除しました ({})", pt: "{} removidos ({})", zh: "已删除 {}（{}）", es: "Eliminación completa: {} ({})", de: "{} entfernt ({})", fr: "{} supprimé ({})", tr: "{} kaldırıldı ({})", tw: "已移除 {}（{}）", files_text(files as usize), size_text(bytes))];
        if hits.is_empty() {
            lines.push(winrust_common::t!("В реестре нет записей, указывающих на него.", "No registry entries pointed to it.", ja: "これを指すレジストリ エントリはありません。", pt: "Nenhuma entrada do registro apontava para ele.", zh: "没有指向它的注册表项。", es: "Ninguna entrada del registro apuntaba a él.", de: "Keine Registrierungseinträge verwiesen darauf.", fr: "Aucune entrée du registre ne pointait vers cet élément.", tr: "Buna işaret eden kayıt defteri girdisi yok.", tw: "沒有指向它的登錄項目。").into());
            return post(hw, done(winrust_common::t!("Удалено", "Deleted", ja: "削除しました", pt: "Excluído", zh: "已删除", es: "Eliminado", de: "Gelöscht", fr: "Supprimé", tr: "Silinme tarihi", tw: "已刪除"), lines, true, None));
        }
        let bak = backup_path(&path);
        if let Err(e) = regsweep::backup(&hits, &bak) {
            lines.push(winrust_common::tf!("Реестр не тронут: не удалось записать копию ({}).", "Registry left as is: the backup could not be written ({}).", ja: "レジストリはそのままです: バックアップを書き込めませんでした ({}).", pt: "Registro mantido: não foi possível gravar o backup ({}).", zh: "注册表未改动：备份写入失败（{}）。", es: "El registro se dejó como estaba: no se pudo escribir la copia de seguridad ({}).", de: "Registrierung unverändert: Die Sicherung konnte nicht geschrieben werden ({}).", fr: "Registre inchangé : impossible d’écrire la sauvegarde ({}).", tr: "Kayıt defteri olduğu gibi bırakıldı: yedek yazılamadı ({}).", tw: "登錄檔未更動：無法寫入備份（{}）。", e));
            return post(hw, done(winrust_common::t!("Удалено, реестр сохранён", "Deleted, registry kept", ja: "削除しました（レジストリは保持）", pt: "Excluído, registro mantido", zh: "已删除，注册表保留", es: "Eliminado; registro conservado", de: "Gelöscht, Registrierung beibehalten", fr: "Supprimé, registre conservé", tr: "Silindi, kayıt defteri korundu", tw: "已刪除，保留登錄檔"), lines, false, None));
        }
        let r = regsweep::delete(&hits);
        lines.push(winrust_common::tf!("Удалено: {}", "{} removed", ja: "{} 削除", pt: "{} removidas", zh: "已删除 {}", es: "Eliminación completa: {}", de: "{} entfernt", fr: "{} supprimé", tr: "{} kaldırıldı", tw: "已移除 {}", entries_text(r.removed)));
        if r.denied > 0 {
            lines.push(winrust_common::tf!("{} требуют прав администратора и оставлены как есть", "{} need administrator rights and were left in place", ja: "{} は管理者権限が必要なため残しました", pt: "{} exigem direitos de administrador e foram mantidas", zh: "{} 需要管理员权限，已保留", es: "{} necesitan permisos de administrador y se dejaron en su lugar", de: "Für {} sind Administratorrechte erforderlich, sie blieben unverändert", fr: "{} nécessitent des droits administrateur et n’ont pas été supprimés", tr: "{} için yönetici izni gerekiyor; oldukları yerde bırakıldılar", tw: "{} 需要系統管理員權限，已保留於原處", entries_text(r.denied)));
        }
        post(hw, done(winrust_common::t!("Удалено", "Deleted", ja: "削除しました", pt: "Excluído", zh: "已删除", es: "Eliminado", de: "Gelöscht", fr: "Supprimé", tr: "Silinme tarihi", tw: "已刪除"), lines, r.denied == 0, Some(bak.display().to_string())));
    });
}

/// Enter / click on the panel's button `i`.
unsafe fn purge_press(h: HWND, i: usize) {
    let action = st(|s| match &s.purge {
        Some(Purge::Confirm { .. }) => Some(if i == 1 { 1 } else { 0 }),
        Some(Purge::Done { backup, .. }) => Some(if i == 1 && backup.is_some() { 2 } else { 3 }),
        _ => None,
    });
    match action {
        Some(1) => run_purge(h),
        Some(2) => {
            let b = st(|s| match &s.purge {
                Some(Purge::Done { backup, .. }) => backup.clone(),
                _ => None,
            });
            if let Some(b) = b {
                hide(h);
                winrust_common::reveal(&b);
            }
        }
        Some(_) => close_purge(h),
        None => {}
    }
}

/// Closes the panel; a path that is gone also leaves the result list.
unsafe fn close_purge(h: HWND) {
    st(|s| {
        if let Some(Purge::Done { path, .. }) = &s.purge {
            if fs::symlink_metadata(path).is_err() {
                let p = path.clone();
                s.results.retain(|r| *r != p);
                s.sel = s.sel.min(s.results.len().saturating_sub(1));
                s.top = s.top.min(s.sel);
            }
        }
    });
    set_purge(h, None);
}

/// Button rectangles of the panel (client px): [left one, right one]; the right one may be absent.
fn purge_buttons(s: &St) -> Vec<(i32, i32, i32, i32)> {
    let p = |v: i32| (v as f32 * s.scale).round() as i32;
    let (w, bottom) = (p(W), p(INPUT_H + PAD + PANEL_H));
    let (bw, bh) = (p(150), p(36));
    let (t, b) = (bottom - p(20) - bh, bottom - p(20));
    let right = (w - p(22) - bw, t, w - p(22), b);
    let left = (right.0 - p(10) - p(110), t, right.0 - p(10), b);
    match &s.purge {
        Some(Purge::Confirm { .. }) => vec![left, right],
        Some(Purge::Done { backup: Some(_), .. }) => vec![left, right],
        Some(Purge::Done { .. }) => vec![(w - p(22) - p(110), t, w - p(22), b)],
        _ => vec![],
    }
}

fn purge_hit(x: i32, y: i32) -> Option<usize> {
    st(|s| purge_buttons(s).iter().position(|&(l, t, r, b)| x >= l && x < r && y >= t && y < b))
}

// ---------------------------------------------------------------- drawing

struct View {
    scale: f32,
    fonts: [isize; 5],
    text: Vec<u16>,
    rows: Vec<(String, String, isize, String)>, // title, subtitle, icon, glyph (instant rows)
    total: usize,
    sel_f: f32,
    caret: bool,
    all: bool,
    renaming: bool,
    menu: Option<(i32, i32, usize)>, // left, top, hot item
    menu_pinned: bool, // the menu's file is already in Start: item 3 reads "Remove from Start"
    purge: Option<PView>,
    run: bool,
}

/// What the purge panel shows, snapshotted for one paint.
struct PView {
    glyph: (&'static str, Rgb),
    title: (String, Rgb),
    path: String,
    lines: Vec<(String, Rgb, bool)>, // text, colour, small
    note: String,
    buttons: Vec<((i32, i32, i32, i32), &'static str, bool, bool)>, // rect, label, danger, hot
}

fn purge_view(s: &St) -> Option<PView> {
    let rects = purge_buttons(s);
    let btn = |labels: &[(&'static str, bool)], hot: usize| rects.iter().zip(labels).enumerate().map(|(i, (r, (l, d)))| (*r, *l, *d, i == hot)).collect::<Vec<_>>();
    Some(match s.purge.as_ref()? {
        Purge::Scanning(path) => PView {
            glyph: ("\u{E721}", c_dim()),
            title: (winrust_common::t!("Проверяю, что будет удалено…", "Checking what will be removed\u{2026}", ja: "削除される内容を確認しています…", pt: "Verificando o que será removido…", zh: "正在检查要删除的内容…", es: "Comprobando qué se eliminará\u{2026}", de: "Es wird geprüft, was entfernt wird …", fr: "Vérification des éléments à supprimer…", tr: "Nelerin kaldırılacağı kontrol ediliyor…", tw: "正在檢查將移除的項目…").into(), c_text()),
            path: path.clone(),
            lines: vec![(winrust_common::t!("Считаю файлы и ищу записи в реестре. Пока ничего не удалено.", "Counting files and searching the registry. Nothing is deleted yet.", ja: "ファイルを数え、レジストリを検索しています。まだ何も削除していません。", pt: "Contando arquivos e procurando no registro. Nada foi excluído ainda.", zh: "正在统计文件并搜索注册表，尚未删除任何内容。", es: "Contando archivos y buscando en el registro. Todavía no se elimina nada.", de: "Dateien werden gezählt und die Registrierung wird durchsucht. Noch wird nichts gelöscht.", fr: "Comptage des fichiers et recherche dans le registre. Rien n’a encore été supprimé.", tr: "Dosyalar sayılıyor, kayıt defteri aranıyor. Henüz hiçbir şey silinmedi.", tw: "正在統計檔案並搜尋登錄檔，尚未刪除任何項目。").into(), c_dim(), false)],
            note: String::new(),
            buttons: vec![],
        },
        Purge::Working(path) => PView {
            glyph: ("\u{E74D}", DANGER),
            title: (winrust_common::t!("Удаляю…", "Deleting\u{2026}", ja: "削除しています…", pt: "Excluindo…", zh: "正在删除…", es: "Eliminando\u{2026}", de: "Wird gelöscht …", fr: "Suppression…", tr: "Siliniyor…", tw: "正在刪除…").into(), c_text()),
            path: path.clone(),
            lines: vec![(winrust_common::t!("Esc скроет карточку; результат появится при следующем Alt+Space.", "Esc hides this card; the result waits for the next Alt+Space.", ja: "Esc でこのカードを閉じます。結果は次回の Alt+Space で表示されます。", pt: "Esc oculta este cartão; o resultado aparece no próximo Alt+Space.", zh: "按 Esc 隐藏此卡片，结果会在下次 Alt+Space 时显示。", es: "Esc oculta esta tarjeta; el resultado espera al próximo Alt+Espacio.", de: "Esc blendet diese Karte aus; das Ergebnis wartet bis zum nächsten Alt+Space.", fr: "Échap masque cette fenêtre ; le résultat s’affichera au prochain Alt+Espace.", tr: "Esc bu kartı gizler; sonucu sonraki Alt+Space açılışında görürsün.", tw: "按 Esc 隱藏此卡片；結果將在下次按下 Alt+Space 時顯示。").into(), c_dim(), false)],
            note: String::new(),
            buttons: vec![],
        },
        Purge::Confirm { path, files, bytes, hits, hot } => {
            let mut lines = vec![(format!("{}  \u{00B7}  {}", files_text(*files as usize), size_text(*bytes)), c_text(), false)];
            if hits.is_empty() {
                lines.push((winrust_common::t!("В реестре нет записей, указывающих на него.", "No registry entries point to it.", ja: "これを指すレジストリ エントリはありません。", pt: "Nenhuma entrada do registro aponta para ele.", zh: "没有指向它的注册表项。", es: "Ninguna entrada del registro apunta a él.", de: "Keine Registrierungseinträge verweisen darauf.", fr: "Aucune entrée du registre ne pointe vers cet élément.", tr: "Buna işaret eden kayıt defteri girdisi yok.", tw: "沒有指向它的登錄項目。").into(), c_dim(), false));
            } else {
                lines.push((winrust_common::tf!("{} указывают на него и будут удалены:", "{} point to it and will be removed:", ja: "{} がこれを指しており、削除されます:", pt: "{} apontam para ele e serão removidas:", zh: "{} 指向它，将被删除：", es: "{} apuntan a él y se eliminarán:", de: "{} verweisen darauf und werden entfernt:", fr: "{} éléments du registre y font référence et seront supprimés :", tr: "{} girdi buna işaret ediyor ve kaldırılacak:", tw: "{} 個項目指向它，將會被移除：", entries_text(hits.len())), c_dim(), false));
                lines.extend(hits.iter().take(LIST_MAX).map(|h| (h.describe(), c_faint(), true)));
                if hits.len() > LIST_MAX {
                    lines.push((winrust_common::tf!("+ ещё {}", "+ {} more", ja: "ほか {} 件", pt: "+ {} mais", zh: "另有 {} 项", es: "+ {} más", de: "+ {} weitere", fr: "+ {} de plus", tr: "+ {} tane daha", tw: "另有 {} 項", hits.len() - LIST_MAX), c_faint(), true));
                }
            }
            PView {
                glyph: ("\u{E74D}", DANGER),
                title: (winrust_common::t!("Удалить навсегда?", "Delete forever?", ja: "完全に削除しますか?", pt: "Excluir para sempre?", zh: "永久删除？", es: "¿Eliminar para siempre?", de: "Endgültig löschen?", fr: "Supprimer définitivement ?", tr: "Kalıcı olarak silinsin mi?", tw: "永久刪除？").into(), DANGER),
                path: path.clone(),
                lines,
                note: if hits.is_empty() {
                    winrust_common::t!("Файлы минуют корзину, восстановить их будет нельзя.", "Files skip the Recycle Bin and cannot be restored.", ja: "ファイルはごみ箱を経由せず、復元できません。", pt: "Os arquivos não vão para a Lixeira e não podem ser restaurados.", zh: "文件不会进入回收站，且无法恢复。", es: "Los archivos no pasan por la Papelera y no se pueden restaurar.", de: "Dateien umgehen den Papierkorb und können nicht wiederhergestellt werden.", fr: "Les fichiers ne passent pas par la Corbeille et ne peuvent pas être restaurés.", tr: "Dosyalar Geri Dönüşüm Kutusu'na uğramaz; geri getirilemez.", tw: "檔案將略過資源回收筒且無法還原。").into()
                } else {
                    winrust_common::t!("Файлы минуют корзину. Записи реестра сначала сохраняются в резервную копию .reg.", "Files skip the Recycle Bin. Registry entries are saved to a .reg backup first.", ja: "ファイルはごみ箱を経由しません。レジストリ エントリは先に .reg バックアップへ保存されます。", pt: "Os arquivos não vão para a Lixeira. As entradas do registro são salvas antes em um backup .reg.", zh: "文件不会进入回收站。注册表项会先保存为 .reg 备份。", es: "Los archivos no pasan por la Papelera. Antes, las entradas del registro se guardan en una copia .reg.", de: "Dateien umgehen den Papierkorb. Registrierungseinträge werden zuvor in einer .reg-Sicherung gespeichert.", fr: "Les fichiers ne passent pas par la Corbeille. Les entrées du registre sont d’abord enregistrées dans une sauvegarde .reg.", tr: "Dosyalar Geri Dönüşüm Kutusu'na uğramaz. Önce kayıt defteri girdileri .reg dosyasına yedeklenir.", tw: "檔案將略過資源回收筒。登錄項目會先儲存為 .reg 備份。").into()
                },
                buttons: btn(&[
                    (winrust_common::t!("Отмена", "Cancel", ja: "キャンセル", pt: "Cancelar", zh: "取消", es: "Cancelar", de: "Abbrechen", fr: "Annuler", tr: "İptal", tw: "取消"), false),
                    (winrust_common::t!("Удалить навсегда", "Delete forever", ja: "完全に削除", pt: "Excluir para sempre", zh: "永久删除", es: "Eliminar para siempre", de: "Endgültig löschen", fr: "Supprimer définitivement", tr: "Kalıcı sil", tw: "永久刪除"), true),
                ], *hot),
            }
        }
        Purge::Done { path, title, lines, ok, backup, hot } => PView {
            glyph: if *ok { ("\u{E73E}", c_accent()) } else { ("\u{E7BA}", DANGER) },
            title: (title.clone(), if *ok { c_text() } else { DANGER }),
            path: path.clone(),
            lines: lines.iter().enumerate().map(|(i, l)| (l.clone(), if i == 0 { c_text() } else { c_dim() }, false)).collect(),
            note: backup.as_ref().map_or(String::new(), |b| winrust_common::tf!("Копия (двойной щелчок — восстановить): {}", "Backup (double-click to restore): {}", ja: "バックアップ（ダブルクリックで復元）: {}", pt: "Backup (clique duplo para restaurar): {}", zh: "备份（双击可还原）：{}", es: "Copia de seguridad (doble clic para restaurar): {}", de: "Sicherung (Doppelklick zum Wiederherstellen): {}", fr: "Sauvegarde (double-cliquez pour restaurer) : {}", tr: "Yedek (geri yüklemek için çift tıkla): {}", tw: "備份（按兩下即可還原）：{}", b)),
            buttons: if backup.is_some() {
                btn(&[
                    (winrust_common::t!("Закрыть", "Close", ja: "閉じる", pt: "Fechar", zh: "关闭", es: "Cerrar", de: "Schließen", fr: "Fermer", tr: "Kapat", tw: "關閉"), false),
                    (winrust_common::t!("Показать копию", "Show backup", ja: "バックアップを表示", pt: "Mostrar backup", zh: "显示备份", es: "Mostrar copia", de: "Sicherung anzeigen", fr: "Afficher la sauvegarde", tr: "Yedeği göster", tw: "顯示備份"), false),
                ], *hot)
            } else {
                btn(&[(winrust_common::t!("Закрыть", "Close", ja: "閉じる", pt: "Fechar", zh: "关闭", es: "Cerrar", de: "Schließen", fr: "Fermer", tr: "Kapat", tw: "關閉"), false)], 0)
            },
        },
    })
}

unsafe fn draw_purge(dc: HDC, w: i32, v: &View, pv: &PView) {
    let s = v.scale;
    let p = |x: i32| (x as f32 * s).round() as i32;
    let top = p(INPUT_H + PAD);
    let mut g: *mut GpGraphics = null_mut();
    GdipCreateFromHDC(dc, &mut g);
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    for ((l, t, r, b), _, danger, hot) in &pv.buttons {
        let (rad, l, t, bw, bh) = (8.0 * s, *l as f32, *t as f32, (*r - *l) as f32, (*b - *t) as f32);
        if *danger {
            // the destructive button stays an outline until it is the chosen one
            round_rect(g, l, t, bw, bh, rad, DANGER);
            if !*hot {
                round_rect(g, l + 1.5 * s, t + 1.5 * s, bw - 3.0 * s, bh - 3.0 * s, rad - 1.5 * s, c_bg());
            }
        } else {
            round_rect(g, l, t, bw, bh, rad, if *hot { c_menu_hot() } else { c_menu_bg() });
        }
    }
    GdipDeleteGraphics(g);
    let left = p(58);
    text(dc, v.fonts[F_ICON], pv.glyph.1, RECT { left: p(22), top: top + p(12), right: p(52), bottom: top + p(40) }, pv.glyph.0, DT_SINGLELINE | DT_VCENTER);
    text(dc, v.fonts[F_NAME], pv.title.1, RECT { left, top: top + p(12), right: w - p(22), bottom: top + p(40) }, &pv.title.0, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    text(dc, v.fonts[F_PATH], c_dim(), RECT { left, top: top + p(40), right: w - p(22), bottom: top + p(60) }, &pv.path, DT_SINGLELINE | DT_PATH_ELLIPSIS);
    let mut y = top + p(74);
    for (line, c, small) in &pv.lines {
        let hgt = p(if *small { 18 } else { 22 });
        let (font, indent) = if *small { (v.fonts[F_HINT], p(12)) } else { (v.fonts[F_PATH], 0) };
        text(dc, font, *c, RECT { left: left + indent, top: y, right: w - p(22), bottom: y + hgt }, line, DT_SINGLELINE | DT_VCENTER | DT_PATH_ELLIPSIS);
        y += hgt;
    }
    let bottom = top + p(PANEL_H);
    if !pv.note.is_empty() {
        text(dc, v.fonts[F_HINT], c_faint(), RECT { left: p(22), top: bottom - p(20 + 36 + 30), right: w - p(22), bottom: bottom - p(20 + 36 + 8) }, &pv.note, DT_SINGLELINE | DT_VCENTER | DT_PATH_ELLIPSIS);
    }
    for ((l, t, r, b), label, danger, hot) in &pv.buttons {
        let c = if *danger && *hot { (20, 20, 24) } else if *danger { DANGER } else { c_text() };
        text(dc, v.fonts[F_PATH], c, RECT { left: *l, top: *t, right: *r, bottom: *b }, label, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    }
}


/// A Run-box entry ("cmd", "%appdata%", "control") as a real path the shell has an icon for: %VARIABLES% expanded and a
/// bare name looked up on PATH like Win+R does. Anything else comes back as it was.
unsafe fn icon_path(p: &str) -> String {
    use windows_sys::Win32::Storage::FileSystem::SearchPathW;
    let mut e = String::new();
    let mut rest = p;
    while let Some(a) = rest.find('%') {
        e.push_str(&rest[..a]);
        let after = &rest[a + 1..];
        match after.find('%').and_then(|b| std::env::var(&after[..b]).ok().map(|v| (b, v))) {
            Some((b, v)) => {
                e.push_str(&v);
                rest = &after[b + 1..];
            }
            None => {
                e.push('%');
                rest = after;
            }
        }
    }
    e.push_str(rest);
    if e.contains(['\\', '/', ':']) {
        return e;
    }
    let mut b = [0u16; 520];
    let n = SearchPathW(null(), wide(&e).as_ptr(), wide(".exe").as_ptr(), b.len() as u32, b.as_mut_ptr(), null_mut()) as usize;
    if n > 0 && n < b.len() { String::from_utf16_lossy(&b[..n]) } else { e }
}

// Icons load on a worker thread: SHGetFileInfoW can hang for minutes on a cloud-only file or an offline drive,
// and on the window thread that froze the card for good (#134). Rows show without an icon until it arrives.
const WM_ICONS: u32 = WM_APP + 9;
static ICONS_DONE: std::sync::Mutex<Vec<(String, isize)>> = std::sync::Mutex::new(Vec::new());

/// Where the IME should put its composition text and its candidate list: the spot the input row draws the caret at.
///
/// The card is a borderless popup without child controls, so there is nothing for the IME to anchor to on its own: without
/// an explicit position Windows falls back to (0, 0), which put the candidate list in the screen's top-left corner. Told once
/// is not enough either — the position has to be re-stated whenever the text, the window height or the input method changes
/// (a switch drops the old one), so `ime_follow` is called from all of those places, not only at the start of a composition.
unsafe fn place_ime(h: HWND) {
    use windows_sys::Win32::UI::Input::Ime::{CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT, COMPOSITIONFORM, ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow, ImmSetCompositionWindow};
    let (scale, font, text) = st(|s| (s.scale, s.fonts[F_INPUT], s.text.clone()));
    let p = |v: i32| (v as f32 * scale).round() as i32;
    let mut rc: RECT = zeroed();
    if GetClientRect(h, &mut rc) == 0 {
        return;
    }
    let dc = GetDC(h);
    let old = SelectObject(dc, font as _);
    let mut size: SIZE = zeroed();
    GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size);
    SelectObject(dc, old);
    ReleaseDC(h, dc);
    // the same spot draw() puts the caret: the end of the text, kept inside the input area
    let x = (p(58) + size.cx + p(2)).min(rc.right - p(24)).max(p(24));
    // the composition runs at the input row's baseline; the candidate list opens just under the whole input row, so neither
    // the card nor the typed text hides it (it used to start inside the input box, which read as "jumping to the top")
    let (top, bottom) = (p(INPUT_H) / 2 - p(12), p(INPUT_H) + p(6));
    let imc = ImmGetContext(h);
    if !imc.is_null() {
        let mut cf: COMPOSITIONFORM = zeroed();
        cf.dwStyle = CFS_POINT;
        cf.ptCurrentPos = POINT { x, y: top };
        ImmSetCompositionWindow(imc, &cf);
        let mut cand: CANDIDATEFORM = zeroed();
        cand.dwStyle = CFS_CANDIDATEPOS;
        cand.ptCurrentPos = POINT { x, y: bottom };
        ImmSetCandidateWindow(imc, &cand);
        ImmReleaseContext(h, imc);
    }
    // kept for the TSF fallback: `WM_IME_REQUEST` asks for these when no hIMC could be set directly (Microsoft Pinyin and
    // other TSF IMEs do that), and `WM_IME_SETCONTEXT` asks for the composition window
    st(|s| s.ime = Some((x, top, bottom)));
}

/// Restates the IME position after anything that can move the caret or hand the card to another input method.
unsafe fn ime_follow(h: HWND) {
    // only while the card is on screen and no dialog of ours has it: a hidden card has no caret to point at
    if IsWindowVisible(h) != 0 && st(|s| s.ta > 0.0) {
        place_ime(h);
    }
}

/// `WM_IME_REQUEST`: a TSF input method asks where its text and its list belong. `wParam` names the question, `lParam` the
/// struct to fill in; a non-zero result means "answered". TSF IMEs (Microsoft Pinyin among them) prefer this to `hIMC`, and
/// the card has no `hIMC` to give them when none is attached yet, so answering here is what keeps the list at the caret.
unsafe fn ime_request(h: HWND, wp: WPARAM, lp: LPARAM) -> LRESULT {
    use windows_sys::Win32::UI::Input::Ime::{CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT, COMPOSITIONFORM, IMR_CANDIDATEWINDOW, IMR_COMPOSITIONWINDOW};
    let _ = h;
    let Some((x, top, bottom)) = st(|s| s.ime) else { return 0 };
    if lp == 0 {
        return 0;
    }
    match wp as u32 {
        IMR_COMPOSITIONWINDOW => {
            let cf = lp as usize as *mut COMPOSITIONFORM;
            (*cf).dwStyle = CFS_POINT;
            (*cf).ptCurrentPos = POINT { x, y: top };
            1
        }
        IMR_CANDIDATEWINDOW => {
            let cand = lp as usize as *mut CANDIDATEFORM;
            (*cand).dwIndex = 0;
            (*cand).dwStyle = CFS_CANDIDATEPOS;
            (*cand).ptCurrentPos = POINT { x, y: bottom };
            1
        }
        _ => 0,
    }
}

unsafe fn ensure_icons(h: HWND) {
    st(|s| {
        if s.icons.len() > 300 {
            for (_, i) in s.icons.drain() {
                if i != 0 {
                    DestroyIcon(i as _);
                }
            }
        }
    });
    // a pending path is cached as 0 at once, so it is asked for only once even if its worker never returns
    let need: Vec<String> = st(|s| {
        let need: Vec<String> = s.results.iter().skip(s.top).take(MAX_ROWS).filter(|p| !s.icons.contains_key(*p) && quick::split(p).is_none()).cloned().collect();
        need.iter().for_each(|p| _ = s.icons.insert(p.clone(), 0));
        need
    });
    if need.is_empty() {
        return;
    }
    let hw = h as isize;
    std::thread::spawn(move || unsafe {
        use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        for p in need {
            let mut fi: SHFILEINFOW = zeroed();
            let path = wide(&icon_path(&p));
            SHGetFileInfoW(path.as_ptr(), 0, &mut fi, size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_LARGEICON);
            if fi.hIcon.is_null() {
                // no icon of its own (unregistered type, vanished file): the generic one for that extension
                SHGetFileInfoW(path.as_ptr(), 0x80, &mut fi, size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES);
            }
            ICONS_DONE.lock().unwrap().push((p, fi.hIcon as isize));
            PostMessageW(hw as HWND, WM_ICONS, 0, 0); // each icon shows as soon as it is ready
        }
    });
}

unsafe fn paint(h: HWND) {
    ensure_icons(h);
    let v = st(|s| View {
        scale: s.scale,
        fonts: s.fonts,
        text: s.text.clone(),
        rows: s.results.iter().enumerate().skip(s.top).take(MAX_ROWS).map(|(i, p)| {
            let (a, b) = if s.run { run_labels(p, s.run_src.get(i).copied()) } else { labels(p) };
            (a, b, s.icons.get(p).copied().unwrap_or(0), quick::split(p).map_or(String::new(), |q| q.2.to_string()))
        }).collect(),
        total: s.results.len(),
        sel_f: s.sel_f,
        caret: s.caret,
        all: s.all,
        renaming: s.rename.is_some(),
        menu: s.menu.as_ref().map(|m| {
            let (l, t, ..) = menu_rect(s, m);
            (l, t, m.hot)
        }),
        menu_pinned: s.menu.as_ref().is_some_and(|m| start_pinned(&m.path)),
        purge: purge_view(s),
        run: s.run,
    });
    let mut ps: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(h, &mut ps);
    let mut rc: RECT = zeroed();
    GetClientRect(h, &mut rc);
    let (w, hgt) = (rc.right.max(1), rc.bottom.max(1));
    let acrylic = st(|s| s.acrylic);
    let mem = CreateCompatibleDC(dc);
    let (bmp, bits) = if acrylic {
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -hgt;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        let mut ptr = null_mut();
        (CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut ptr, null_mut(), 0), ptr as *mut u32)
    } else {
        (CreateCompatibleBitmap(dc, w, hgt), null_mut())
    };
    let old = SelectObject(mem, bmp);
    draw(mem, w, hgt, &v);
    if acrylic && !bits.is_null() {
        GdiFlush();
        let bg_c = c_bg();
        let bg_dib = (bg_c.0 as u32) << 16 | (bg_c.1 as u32) << 8 | bg_c.2 as u32;
        let px = std::slice::from_raw_parts_mut(bits, (w * hgt) as usize);
        px.iter_mut().for_each(|p| *p = unmix_pixel(bg_dib, *p));
    }
    BitBlt(dc, 0, 0, w, hgt, mem, 0, 0, SRCCOPY);
    SelectObject(mem, old);
    DeleteObject(bmp);
    DeleteDC(mem);
    EndPaint(h, &ps);
}

unsafe fn fill(dc: HDC, l: i32, t: i32, r: i32, b: i32, c: Rgb) {
    let br = CreateSolidBrush(rgb(c));
    FillRect(dc, &RECT { left: l, top: t, right: r, bottom: b }, br);
    DeleteObject(br);
}

unsafe fn round_rect(g: *mut GpGraphics, x: f32, y: f32, w: f32, h: f32, r: f32, c: Rgb) {
    let r = if style().square() { 0.5 } else { r }; // a hair of a radius: zero-size arcs would drop the whole shape
    let mut path: *mut GpPath = null_mut();
    GdipCreatePath(FillModeAlternate, &mut path);
    let d = r * 2.0;
    GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
    GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
    GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
    GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
    GdipClosePathFigure(path);
    let mut b: *mut GpSolidFill = null_mut();
    GdipCreateSolidFill(argb(c), &mut b);
    GdipFillPath(g, b as *mut GpBrush, path);
    GdipDeleteBrush(b as *mut GpBrush);
    GdipDeletePath(path);
}

unsafe fn text(dc: HDC, font: isize, c: Rgb, mut r: RECT, s: &str, flags: u32) {
    let w: Vec<u16> = s.encode_utf16().collect();
    let old = SelectObject(dc, font as _);
    SetTextColor(dc, rgb(c));
    DrawTextW(dc, w.as_ptr(), w.len() as i32, &mut r, flags | DT_NOPREFIX);
    SelectObject(dc, old);
}

unsafe fn draw(dc: HDC, w: i32, hgt: i32, v: &View) {
    let s = v.scale;
    let p = |x: i32| (x as f32 * s).round() as i32;
    SetBkMode(dc, TRANSPARENT as i32);
    fill(dc, 0, 0, w, hgt, c_bg());

    let (rows_top, row_h) = (p(INPUT_H + PAD), ROW_H as f32 * s);
    let nrows = v.rows.len();

    // anti-aliased shapes first, then text on top
    let mut g: *mut GpGraphics = null_mut();
    GdipCreateFromHDC(dc, &mut g);
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    if nrows > 0 && v.purge.is_none() {
        let y = rows_top as f32 + v.sel_f * row_h;
        round_rect(g, p(PAD) as f32, y + 2.0 * s, (w - 2 * p(PAD)) as f32, row_h - 4.0 * s, 10.0 * s, c_sel());
        round_rect(g, p(PAD + 4) as f32, y + row_h / 2.0 - 10.0 * s, 3.0 * s, 20.0 * s, 1.5 * s, c_accent());
    }
    GdipDeleteGraphics(g);

    // input row
    let mid = p(INPUT_H) / 2;
    let (glyph, gc) = if v.run { ("\u{E756}", c_accent()) } else { ("\u{E721}", c_dim()) }; // Run mode: a prompt, not a magnifier
    text(dc, v.fonts[F_ICON], gc, RECT { left: p(22), top: mid - p(14), right: p(52), bottom: mid + p(14) }, glyph, DT_SINGLELINE | DT_VCENTER);
    let area = RECT { left: p(58), top: mid - p(18), right: w - p(24), bottom: mid + p(18) };
    let shown = String::from_utf16_lossy(&v.text);
    if v.text.is_empty() {
        let hint = if v.run { winrust_common::t!("Программа, папка, документ или сайт", "Type a program, folder, document or website", ja: "プログラム、フォルダー、ドキュメント、Web サイトを入力", pt: "Digite um programa, pasta, documento ou site", zh: "键入程序、文件夹、文档或网站", es: "Escribe un programa, carpeta, documento o sitio web", de: "Programm, Ordner, Dokument oder Website eingeben", fr: "Saisissez le nom d’un programme, dossier, document ou site web", tr: "Program, klasör, belge veya web sitesi yaz", tw: "輸入程式、資料夾、文件或網站", ko: "프로그램, 폴더, 문서 또는 웹사이트 입력") } else { winrust_common::t!("Файлы, приложения, команды  ·  mods — магазин модов", "Files, apps, commands  ·  mods opens the mod store", ja: "ファイル、アプリ、コマンド  ·  mods で MOD ストア", pt: "Arquivos, apps, comandos  ·  mods abre a loja de mods", zh: "文件、应用、命令  ·  输入 mods 打开模组商店", es: "Archivos, apps, comandos  ·  «mods» abre la tienda de mods", de: "Dateien, Apps, Befehle  ·  mods öffnet den Mod-Store", fr: "Fichiers, applications, commandes · « mods » ouvre la boutique de mods", tr: "Dosyalar, uygulamalar, komutlar · mod mağazası için mods yaz", tw: "檔案、應用程式、命令  ·  輸入 mods 開啟模組商店", ko: "파일, 앱, 명령어 · mods 입력 시 모드 스토어 열기") };
        text(dc, v.fonts[F_INPUT], c_faint(), area, hint, DT_SINGLELINE | DT_VCENTER);
    } else {
        let mut size: SIZE = zeroed();
        let old = SelectObject(dc, v.fonts[F_INPUT] as _);
        GetTextExtentPoint32W(dc, v.text.as_ptr(), v.text.len() as i32, &mut size);
        SelectObject(dc, old);
        let overflow = (size.cx - (area.right - area.left - p(4))).max(0); // keep the end (caret) in view
        let saved = SaveDC(dc);
        IntersectClipRect(dc, area.left, area.top, area.right, area.bottom);
        if v.all {
            fill(dc, area.left - overflow, mid - p(13), area.left - overflow + size.cx, mid + p(13), c_border());
        }
        text(dc, v.fonts[F_INPUT], c_text(), RECT { left: area.left - overflow, ..area }, &shown, DT_SINGLELINE | DT_VCENTER | DT_NOCLIP);
        if v.caret {
            fill(dc, area.left - overflow + size.cx + p(2), mid - p(13), area.left - overflow + size.cx + p(4), mid + p(13), c_accent());
        }
        RestoreDC(dc, saved);
    }
    if v.text.is_empty() && v.caret {
        fill(dc, p(58), mid - p(13), p(58) + p(2), mid + p(13), c_accent());
    }

    if !v.text.is_empty() || v.purge.is_some() || nrows > 0 {
        fill(dc, p(PAD + 6), p(INPUT_H) - 1, w - p(PAD + 6), p(INPUT_H), c_border()); // separator
    }
    if let Some(pv) = &v.purge {
        return draw_purge(dc, w, v, pv);
    }
    if nrows == 0 {
        if !v.text.is_empty() {
            text(dc, v.fonts[F_NAME], c_dim(), RECT { left: 0, top: rows_top, right: w, bottom: rows_top + row_h as i32 }, winrust_common::t!("Нет результатов", "No results", ja: "結果なし", pt: "Nada encontrado", zh: "无结果", es: "Sin resultados", de: "Keine Ergebnisse", fr: "Aucun résultat", tr: "Sonuç yok", tw: "無結果", ko: "검색 결과가 없습니다"), DT_SINGLELINE | DT_VCENTER | DT_CENTER);
        }
        return;
    }

    for (i, (name, sub, icon, glyph)) in v.rows.iter().enumerate() {
        let y0 = rows_top + (i as f32 * row_h) as i32;
        let isz = p(28);
        if !glyph.is_empty() {
            text(dc, v.fonts[F_ICON], c_accent(), RECT { left: p(PAD + 16), top: y0, right: p(PAD + 16) + isz, bottom: y0 + row_h as i32 }, glyph, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
        } else if *icon != 0 {
            DrawIconEx(dc, p(PAD + 16), y0 + (row_h as i32 - isz) / 2, *icon as _, isz, isz, 0, null_mut(), DI_NORMAL);
        }
        let (left, right) = (p(PAD + 16 + 28 + 14), w - p(PAD + 14));
        text(dc, v.fonts[F_NAME], c_text(), RECT { left, top: y0 + p(7), right, bottom: y0 + p(29) }, name, DT_SINGLELINE | DT_END_ELLIPSIS);
        text(dc, v.fonts[F_PATH], c_dim(), RECT { left, top: y0 + p(29), right, bottom: y0 + p(47) }, sub, DT_SINGLELINE | DT_END_ELLIPSIS);
    }
    let foot_y = rows_top + (nrows as f32 * row_h) as i32;
    let more = if v.total > nrows { format!("   \u{2022}   {}", results_text(v.total)) } else { String::new() };
    text(
        dc,
        v.fonts[F_HINT],
        c_faint(),
        RECT { left: p(PAD + 16), top: foot_y + p(4), right: w - p(PAD + 14), bottom: foot_y + p(FOOT_H) },
        &if v.run {
            winrust_common::t!("{21B5} выполнить     Ctrl+Shift+{21B5} от администратора     Tab дополнить     Esc закрыть", "\u{21B5} run     Ctrl+Shift+\u{21B5} as administrator     Tab complete     Esc close", ja: "{21B5} 実行     Ctrl+Shift+{21B5} 管理者として実行     Tab 補完     Esc 閉じる", pt: "{21B5} executar     Ctrl+Shift+{21B5} como administrador     Tab completar     Esc fechar", zh: "↵ 运行     Ctrl+Shift+↵ 以管理员身份运行     Tab 补全     Esc 关闭", es: "\u{21B5} ejecutar     Ctrl+Shift+\u{21B5} como administrador     Tab completar     Esc cerrar", de: "↵ ausführen     Strg+Umschalt+↵ als Administrator     Tab vervollständigen     Esc schließen", fr: "↵ exécuter     Ctrl+Shift+↵ en tant qu’administrateur     Tab compléter     Esc fermer", tr: "↵ çalıştır     Ctrl+Shift+↵ yönetici olarak     Tab tamamla     Esc kapat", tw: "↵ 執行     Ctrl+Shift+↵ 以系統管理員身分執行     Tab 自動完成     Esc 關閉").to_string()
        } else if v.renaming {
            winrust_common::t!("Новое имя     ↵ переименовать     Esc отмена", "Type the new name     \u{21B5} rename     Esc cancel", ja: "新しい名前     ↵ 名前の変更     Esc キャンセル", pt: "Novo nome     ↵ renomear     Esc cancelar", zh: "新名称     ↵ 重命名     Esc 取消", es: "Escribe el nombre nuevo     \u{21B5} cambiar nombre     Esc cancelar", de: "Neuen Namen eingeben     ↵ umbenennen     Esc abbrechen", fr: "Saisissez le nouveau nom     ↵ renommer     Esc annuler", tr: "Yeni adı yaz     ↵ yeniden adlandır     Esc iptal", tw: "輸入新名稱     ↵ 重新命名     Esc 取消").to_string()
        } else {
            winrust_common::tf!("\u{2191}\u{2193} выбор     \u{21B5} открыть     Ctrl+\u{21B5} папка     ПКМ меню     Esc закрыть{}", "\u{2191}\u{2193} select     \u{21B5} open     Ctrl+\u{21B5} folder     Right-click menu     Esc close{}", ja: "\u{2191}\u{2193} 選択     \u{21B5} 開く     Ctrl+\u{21B5} フォルダー     右クリック メニュー     Esc 閉じる{}", pt: "\u{2191}\u{2193} selecionar     \u{21B5} abrir     Ctrl+\u{21B5} pasta     Menu do botão direito     Esc fechar{}", zh: "\u{2191}\u{2193} 选择     \u{21B5} 打开     Ctrl+\u{21B5} 文件夹     右键菜单     Esc 关闭{}", es: "\u{2191}\u{2193} seleccionar     \u{21B5} abrir     Ctrl+\u{21B5} carpeta     Clic derecho: menú     Esc cerrar{}", de: "↑↓ auswählen     ↵ öffnen     Strg+↵ Ordner     Rechtsklick Menü     Esc schließen{}", fr: "↑↓ sélectionner     ↵ ouvrir     Ctrl+↵ dossier     menu clic droit     Esc fermer{}", tr: "↑↓ seç     ↵ aç     Ctrl+↵ klasör     Sağ tık menüsü     Esc kapat{}", tw: "\u{2191}\u{2193} 選擇     \u{21B5} 開啟     Ctrl+\u{21B5} 資料夾     右鍵選單     Esc 關閉{}", more)
        },
        DT_SINGLELINE | DT_VCENTER,
    );

    if let Some((l, t, hot)) = v.menu {
        let (mw, pad, ih) = (p(MENU_W), p(MENU_PAD), p(MENU_ITEM_H));
        let mh = pad * 2 + menu_len() as i32 * ih;
        let mut g: *mut GpGraphics = null_mut();
        GdipCreateFromHDC(dc, &mut g);
        GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
        round_rect(g, l as f32, t as f32, mw as f32, mh as f32, 10.0 * s, c_border());
        round_rect(g, (l + 1) as f32, (t + 1) as f32, (mw - 2) as f32, (mh - 2) as f32, 9.0 * s, c_menu_bg());
        round_rect(g, (l + pad) as f32, (t + pad + hot as i32 * ih) as f32, (mw - 2 * pad) as f32, ih as f32, 7.0 * s, c_menu_hot());
        GdipDeleteGraphics(g);
        for (i, label) in menu_labels().iter().enumerate() {
            let label = if i == 3 && v.menu_pinned { winrust_common::t!("Убрать из Пуска", "Remove from Start", ja: "スタートから削除", pt: "Remover do Iniciar", zh: "从开始菜单移除", es: "Quitar de Inicio", de: "Aus Start entfernen", fr: "Retirer de Démarrer", tr: "Başlat'tan kaldır", tw: "從開始功能表移除") } else { label };
            let y0 = t + pad + i as i32 * ih;
            let c = if i == menu_len() - 1 { DANGER } else { c_text() };
            text(dc, v.fonts[F_PATH], c, RECT { left: l + pad + p(12), top: y0, right: l + mw - pad, bottom: y0 + ih }, label, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        }
    }
}

fn kill_search_host() {
    winrust_common::proc::pids("SearchHost.exe").into_iter().for_each(winrust_common::proc::kill);
}

/// Ends SearchHost the moment it opens a window (a WinEvent, no polling: a process snapshot costs ~9 ms, every 2 s that was
/// the launcher's whole idle CPU). A full look every 30 s catches one that never makes a window.
fn search_host_guard() {
    use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
    unsafe extern "system" fn created(_: HWINEVENTHOOK, _: u32, w: HWND, id: i32, child: i32, _: u32, _: u32) {
        thread_local! { static LAST: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; } // one app opens many windows in a row
        let mut pid = 0u32;
        if id != 0 || child != 0 || unsafe { GetWindowThreadProcessId(w, &mut pid) } == 0 || pid == 0 || LAST.replace(pid) == pid {
            return;
        }
        if winrust_common::proc::exe_name(pid).is_some_and(|n| n.eq_ignore_ascii_case("SearchHost.exe")) {
            winrust_common::proc::kill(pid);
        }
    }
    kill_search_host();
    unsafe {
        // EVENT_OBJECT_CREATE, out of context (delivered in this thread's GetMessageW), not for our own windows
        SetWinEventHook(0x8000, 0x8000, null_mut(), Some(created), 0, 0, 0x0002);
        SetTimer(null_mut(), 0, 30_000, None);
        let mut m: MSG = zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            if m.message == WM_TIMER {
                kill_search_host();
            }
        }
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--check") {
        std::process::exit(mods_rt::check_cli(&std::env::args().nth(2).unwrap_or_default()));
    }
    if std::env::args().nth(1).as_deref() == Some("--autostart") {
        let exe = std::env::current_exe().unwrap();
        let ok = std::process::Command::new("reg")
            .args(winrust_common::reg::user_args(&["add", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "rs-launcher", "/t", "REG_SZ", "/d", &format!("\"{}\"", exe.display()), "/f"]))
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        std::process::exit(if ok { 0 } else { 1 });
    }
    unsafe {
        SetProcessDPIAware();
        let dc = GetDC(null_mut());
        let scale = GetDeviceCaps(dc, LOGPIXELSX as i32) as f32 / 96.0;
        ReleaseDC(null_mut(), dc);

        let (mut token, mut input): (usize, GdiplusStartupInput) = (0, zeroed());
        input.GdiplusVersion = 1;
        GdiplusStartup(&mut token, &input, null_mut());

        let hi = GetModuleHandleW(null());
        let cls = wide("rs_launcher");
        RegisterClassW(&WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hi,
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: cls.as_ptr(),
        });
        let vcls = wide("rs_launcher_veil");
        RegisterClassW(&WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(veil_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hi,
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: vcls.as_ptr(),
        });
        let veil = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            vcls.as_ptr(),
            null(),
            WS_POPUP,
            0,
            0,
            10,
            10,
            null_mut(),
            null_mut(),
            hi,
            null(),
        );
        let main = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, cls.as_ptr(), wide("rs launcher").as_ptr(), WS_POPUP, 0, 0, 10, 10, null_mut(), null_mut(), hi, null());
        if main.is_null() {
            let msg = wide(&format!("cannot create window (error {})", GetLastError()));
            MessageBoxW(null_mut(), msg.as_ptr(), wide("rs launcher").as_ptr(), MB_ICONERROR);
            return;
        }

        st(|s| {
            s.scale = scale;
            s.main_hw = main as isize;
            s.veil = veil as isize;
        });
        apply_style(main);

        if RegisterHotKey(main, 1, MOD_ALT | MOD_NOREPEAT, VK_SPACE as u32) == 0 {
            MessageBoxW(null_mut(), wide(winrust_common::t!("Alt+Space занят (запускатель уже работает?)", "Alt+Space is taken (is the launcher already running?)", ja: "Alt+Space は使用中です（ランチャーが既に実行中では？）", pt: "Alt+Space está em uso (o iniciador já está em execução?)", zh: "Alt+Space 已被占用（启动器是否已在运行？）", es: "Alt+Espacio ya está en uso (¿el buscador ya está abierto?)", de: "Alt+Space ist belegt (läuft der Launcher bereits?)", fr: "Alt+Espace est déjà utilisé (le lanceur est-il déjà en cours d’exécution ?)", tr: "Alt+Space kullanımda (başlatıcı zaten açık olabilir mi?)", tw: "Alt+Space 已被佔用（啟動器是否已在執行中？）")).as_ptr(), wide("rs launcher").as_ptr(), MB_ICONERROR);
            return;
        }
        load_mods(main);
        run_startups(&st(|s| s.mods.clone()));
        // SearchHost is started by svchost as a packaged app, which ignores the IFEO block the installer sets: end it whenever it appears.
        // Only when the installer's block is present (an uninstalled / unblocked setup must get its search back).
        let blocked = winrust_common::reg::exists(r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\SearchHost.exe", Some("Debugger"));
        if blocked {
            std::thread::spawn(|| search_host_guard());
        }
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;

    #[test]
    fn wipe_unlocks_read_only_and_never_follows_junctions() {
        let base = std::env::temp_dir().join("rs-wipe-test-7c1d");
        let _ = fs::remove_dir_all(&base);
        let (doomed, outside) = (base.join("doomed"), base.join("outside"));
        fs::create_dir_all(doomed.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let ro = doomed.join("sub").join("ro.txt");
        fs::write(&ro, "x").unwrap();
        let mut perm = fs::metadata(&ro).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&ro, perm).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        let link = doomed.join("link");
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&outside).creation_flags(0x0800_0000).output().unwrap().status.success());

        assert_eq!(measure(&doomed), (2, 1), "ro.txt + the junction itself, target not counted");
        let mut failed = Vec::new();
        wipe(&doomed, &mut failed);
        assert!(failed.is_empty(), "{failed:?}");
        assert!(!doomed.exists());
        assert!(outside.join("keep.txt").exists(), "junction target must survive");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn sizes() {
        assert_eq!(size_text(512), "512 B");
        assert_eq!(size_text(1536), "1.5 KB");
        assert_eq!(size_text(5 * 1_048_576), "5.0 MB");
    }
}
