// topbar: replaces the Windows taskbar with a panel on the chosen screen edge,
// drawn in the Windows 11 taskbar palette: Start, pinned apps and open windows in the center; tray apps, language, wifi,
// volume, battery and date/time on the right. `--restore` brings the normal taskbar back (used by uninstall).
#![windows_subsystem = "windows"]
#![allow(unsafe_op_in_unsafe_fn)]
use std::{
    cell::{Cell, RefCell},
    mem::{size_of, zeroed},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::Command,
    ptr::{null, null_mut},
    thread,
    sync::Mutex,
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed},
};
#[macro_use]
extern crate winrust_common;
use winrust_common as i18n;
use winrust_common::style::{Style, card, on_accent, pal, rgb, style, ui_face};
mod clip;
mod rec;
mod widgets; // the mods' widgets on the bar
mod hist;
mod fly;
mod file_manager;
mod quick;
mod tray;
mod status;
mod run;
mod shot;
mod lang;
mod settings;
mod second; // a bar on every other monitor
mod notif; // notifications under the calendar
mod rem; // reminders of the calendar
mod island; // the Dynamic Island: a collapsible pill / notch at the top of the screen
mod start_full; // opt-in instant fullscreen Launchpad Start menu over GPU DWM Acrylic
mod glaze; // native GlazeWM v3 workspace & tiling strip (replaces Zebar with 0 external deps)
mod thumbs;
mod preview_material;
mod wmi;
use {tray::*, status::*, run::*, shot::*, lang::*, settings::*};
use windows::{
    Win32::{
        Media::Audio::{Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender},
        System::Com::{CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile, STGM},
        UI::Shell::{IShellLinkW, ShellLink},
    },
    core::{Interface, PCWSTR},
};
use windows_sys::Win32::{
    Foundation::*,
    Globalization::{GetDateFormatW, GetLocaleInfoW, GetTimeFormatW},
    Graphics::{
        Dwm::{DwmExtendFrameIntoClientArea, DwmGetWindowAttribute, DwmSetWindowAttribute},
        Gdi::*,
        GdiPlus::{
            FillModeAlternate, GdipAddPathArc, GdipClosePathFigure, GdipCreateFromHDC, GdipCreatePath, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath, GdipFillPath, GdipSetPixelOffsetMode,
            GdipSetSmoothingMode, GdiplusStartup, GdiplusStartupInput, GpBrush, GpGraphics, GpPath, GpSolidFill, PixelOffsetModeHalf, SmoothingModeAntiAlias,
            GdipCreatePen1, GdipDeletePen, GdipDrawArc, GdipDrawLine, GdipDrawPath, GdipFillEllipse, GdipSetPenEndCap, GdipSetPenStartCap, GpPen, LineCapRound, UnitPixel,
        },
    },
    NetworkManagement::WiFi::*,
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
        Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
        SystemInformation::{GetLocalTime, GetTickCount64},
        Threading::{OpenProcess, QueryFullProcessImageNameW, TerminateProcess},
    },
    UI::{Controls::MARGINS, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};

/// A corner radius in logical px, 0 in the square styles.
fn rr(v: i32) -> i32 {
    if style().square() { 0 } else { sc(v) }
}
/// The bar sits at the top of the screen (by position setting or tiling theme).
fn at_top() -> bool {
    !vert() && (i18n::style::side() == i18n::style::Side::Top || style() == Style::Tiling)
}
/// The bar stands on the left or right edge of the screen (its "width" is bar_h(), it spans the screen height).
fn vert() -> bool {
    matches!(i18n::style::side(), i18n::style::Side::Left | i18n::style::Side::Right)
}
/// The floating dock (a pill in the middle of the bottom edge).
fn dock() -> bool {
    style() == Style::Dock && i18n::style::side() == i18n::style::Side::Bottom
}
/// Screen x of a side bar's current left edge, slid away by the show/hide animation.
unsafe fn bar_x() -> i32 {
    if i18n::style::side() == i18n::style::Side::Left { -bar_off() } else { GetSystemMetrics(SM_CXSCREEN) - bar_h() + bar_off() }
}
/// Top-left of the bar window now.
unsafe fn bar_pos() -> (i32, i32) {
    if vert() { (bar_x(), 0) } else { (bar_x_w().0, bar_y()) }
}
/// Screen x of a popup of width `w` next to a side bar.
unsafe fn side_x(w: i32) -> i32 {
    if i18n::style::side() == i18n::style::Side::Left { bar_h() + sc(8) } else { GetSystemMetrics(SM_CXSCREEN) - bar_h() - sc(8) - w }
}
/// Length of the bar's long axis: the screen height for a side bar, the width otherwise.
unsafe fn axis_len() -> i32 {
    GetSystemMetrics(if vert() { SM_CYSCREEN } else { SM_CXSCREEN })
}
/// True only for the floating dock pill; standard taskbar is flush, full-width, and square like native Windows 11.
pub(crate) fn rounded_bar() -> bool {
    dock()
}
/// Gap between the floating bar and the screen edge.
pub(crate) fn dock_gap() -> i32 {
    if dock() { sc(8) } else if !vert() && rounded_bar() { sc(4) } else { 0 }
}
/// Screen x and width of the bar: floating rounded inset on modern styles, dock pill in Dock, full width when square.
unsafe fn bar_x_w() -> (i32, i32) {
    let cx = GetSystemMetrics(SM_CXSCREEN);
    if dock() {
        let w = (cx * 3 / 5).max(sc(720)).min(cx);
        ((cx - w) / 2, w)
    } else if rounded_bar() {
        let inset = sc(6);
        (inset, (cx - 2 * inset).max(1))
    } else {
        (0, cx)
    }
}
/// Screen y of the bar's current top edge, slid away by the show/hide animation.
unsafe fn bar_y() -> i32 {
    if at_top() { dock_gap() - bar_off() } else { bar_top() + bar_off() }
}
/// Screen y of a popup of height `h` next to the bar: above it, or below it when the bar is at the top.
unsafe fn pop_y(h: i32) -> i32 {
    if vert() { GetSystemMetrics(SM_CYSCREEN) - sc(8) - h } else if at_top() { bar_top() + bar_h() + sc(8) } else { bar_top() - sc(8) - h }
}
/// Height in px a popup next to the bar can take without leaving the screen (8 px kept free at both ends).
unsafe fn pop_room() -> i32 {
    let sh = GetSystemMetrics(SM_CYSCREEN);
    if vert() { sh - sc(16) } else if at_top() { sh - bar_top() - bar_h() - sc(16) } else { bar_top() - sc(16) }
}
const GOOD: u32 = winrust_common::style::GOOD;
const BAD: u32 = winrust_common::style::BAD;
const WARN: u32 = winrust_common::style::WARN;
const CALLBACK: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3; // not exported under the enabled features
const NO_WINDOW: u32 = 0x0800_0000;
const BAR_H: i32 = 48; // Windows 11's taskbar is 48 px at 100%; a button is the icon plus 8 px of air on each side
// hit-test results. Buttons (Start, pins, windows) are >= 0 in left-to-right order; tray apps are TAPP + index.
const NONE: i32 = -1;
const SEARCH: i32 = -10;
const TASKVIEW: i32 = -14; // Task View button (virtual desktops), right of search (#83)
const CLOCK: i32 = -4;
const LANG: i32 = -6;
const WIFI_I: i32 = -7;
const VOL_I: i32 = -8;
const BAT_I: i32 = -9;
const TAPP: i32 = -1000;
const SHOWDESK: i32 = -13; // the thin strip right of the clock: show desktop (#87)
const GEAR: i32 = -12; // the gear at the left end: the bar's settings window
const GEAR_X: (i32, i32) = (6, 36); // its left edge and width, before scaling (sc() is applied where used)
const POW_R: i32 = -15; // Restart button next to the clock (#173)
const POW_S: i32 = -16; // Shut down button
const KEYB: i32 = -17; // touch keyboard button, in the same pill (#195)
// The right group: the language label, then one pill with the wifi, the volume and (on a laptop) the battery with its
// percentage. layout() adds these up and paint() draws them at the same offsets, so the group is as wide as it draws.
const SYS_LANG: i32 = 42; // the language label's slot
const SYS_WIFI: i32 = 32; // the wifi icon's slot
const SYS_VOL: i32 = 22; // the volume glyph
const SYS_BAT_W: i32 = 22; // the battery itself
const SYS_BAT_PCT: i32 = 40; // the percentage next to it
const SYS_BAT: i32 = SYS_BAT_W + 8 + SYS_BAT_PCT; // 70: the battery and the percentage
const SYS_END: i32 = 2; // air after the last icon, inside the pill
const CLOCK_PAD: i32 = 10; // air on each side of the clock block
const CLOCK_MIN: i32 = 72; // a short date ("1/1/2026") must not make the block hug its edges
const SYS_GRP: i32 = -11; // hover key of the one pill around wifi + volume + battery (they open the same panel)
const WIN_START: u32 = WM_APP + 10; // posted by the keyboard hook: Win key pressed alone
const ALT_TAB: u32 = WM_APP + 11; // posted by the keyboard hook: Alt+Tab (wp 1 = Shift held: backwards)
const ALT_UP: u32 = WM_APP + 12; // posted by the keyboard hook: Alt released while switching (wp 1 = Esc: cancel)
static SWITCHING: AtomicBool = AtomicBool::new(false); // Alt+Tab switcher open (the hook thread reads it)
static FULLSCREEN: AtomicBool = AtomicBool::new(false);
static DESK_HIDE: AtomicBool = AtomicBool::new(false); // the desktop in front and the pointer away from the bar for 2 s
static WIN_ALONE: AtomicBool = AtomicBool::new(false);
static BAR: AtomicIsize = AtomicIsize::new(0); // the bar window, for the hook thread
const WIN_NUM: u32 = WM_APP + 15; // posted by the keyboard hook: Win+1..9 (wp 0..8) = the n-th button of the bar
const WIN_X: u32 = WM_APP + 17; // posted by the keyboard hook: Win+X = our power-user menu (start_menu)
const TOAST: u32 = WM_APP + 20; // posted by notif::poll: new notifications wait in notif::FRESH
const NEXT_LANG: u32 = WM_APP + 16; // posted by the keyboard hook: Win+Space with no explorer (wp 1 = Shift held: previous layout)
const LANG_TIMER: usize = 10; // 9 is the charging animation
const LANG_READY: u32 = WM_APP + 21; // a lang worker has a new label
pub(crate) const GLAZE_REDRAW: u32 = WM_APP + 22;
const STATUS_REFRESH: u32 = WM_APP + 23;
pub(crate) const WIFI_READY: u32 = WM_APP + 24;
const TILE_WINDOWS: u32 = WM_APP + 19; // posted by the keyboard hook: Ctrl+Alt+T
const VOLKEY: u32 = WM_APP + 14; // posted by the keyboard hook: a volume key (wp 0 up, 1 down, 2 mute)
const WIN_V: u32 = WM_APP + 18; // posted by the keyboard hook: Win+V with no explorer (our clipboard history, #171)
const SNIP: u32 = WM_APP + 13; // posted by the keyboard hook: PrtSc / Win+Shift+S with no explorer to handle them
static EXPLORER_UP: AtomicBool = AtomicBool::new(true); // explorer's taskbar exists (it handles PrtSc itself then); refreshed by the bar
static SHELL_EXPLORER: AtomicBool = AtomicBool::new(true); // Explorer is the shell, even without a taskbar of its own

/// Windows' own Win+Space switcher lives in Explorer (#400: seen as the shell with no taskbar but ours).
fn system_switcher() -> bool {
    EXPLORER_UP.load(Relaxed) || SHELL_EXPLORER.load(Relaxed)
}

struct Pin {
    lnk: Vec<u16>,
    target: String, // lower-case exe path, "" if unknown
    args: String,   // what the shortcut passes to it (browser profile), "" if none
    aumid: String,  // lower-case AppUserModelID the shortcut carries (a browser profile's own, #132), "" if none
    icon: HICON,
    file_manager: bool,
}
struct Btn {
    pin: Option<usize>,
    wins: Vec<HWND>,
    icon: HICON, // the window's icon for unpinned buttons, looked up on refresh, not every animation frame
    mon: isize, // the other monitor whose bar alone shows it; 0 = primary
    title: String,
}

/// One notification-area icon, as an app registered it through Shell_NotifyIcon (we own the "Shell_TrayWnd" they talk to).
struct TIcon {
    hwnd: HWND, // the app's callback window
    uid: u32,
    guid: [u8; 16], // zero unless the app identifies the icon by GUID
    icon: HICON,    // our own copy
    cb: u32,        // uCallbackMessage
    ver: u32,       // NIM_SETVERSION value; >= 4 means the NOTIFYICON_VERSION_4 message format
    hidden: bool,
    tip: String,
    key: String, // owner exe file name, lower-case: what the "keep on the bar" choice is stored under
}
const WM_COPYDATA: u32 = 0x4A;
#[repr(C)]
struct Cds {
    dw: usize,
    cb: u32,
    p: *const u8,
}
static USAGE: Mutex<Option<HashMap<String, u32>>> = Mutex::new(None); // launches per shortcut name, lower-case

fn appdata_file(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join(name)
}

/// The bar's small settings: a number in a file of its own, 0 = the default. Read once, the paint code asks for them all the time.
#[derive(Clone, Copy)]
pub(crate) enum Opt { NoSearch, NoTaskView, NoGear, StartFirst, Keyboard, BigAltTab, HideDelay, SearchPill, FontPct, NoToasts, CpuWidget, MemWidget, NoStore, NoAltHover, ClickPreview, OwnMonitor, PrtScRegion, NoKill, NeverCombine, PreviewGlass, AppIconPx, Island, IslandNotch, IslandSlim, IslandHideToasts, RecFollow, RecFollowSpeed, Acrylic, FullStart, NoGlazeWm, GlazeMinimal, NoDate, NoBatPct, BatteryEco, HideWslApps, DedupeApps }
pub(crate) const OPTS: [(Opt, &str); 36] = [
    (Opt::NoSearch, "topbar-no-search.txt"),
    (Opt::NoTaskView, "topbar-no-taskview.txt"),
    (Opt::NoGear, "topbar-no-gear.txt"),
    (Opt::StartFirst, "topbar-start-first.txt"),
    (Opt::Keyboard, "topbar-keyboard.txt"),
    (Opt::BigAltTab, "topbar-big-alttab.txt"),
    (Opt::HideDelay, "topbar-hide-delay.txt"),
    (Opt::SearchPill, "topbar-search-pill.txt"),
    (Opt::FontPct, "topbar-font-percent.txt"),
    (Opt::NoToasts, "topbar-no-toasts.txt"),
    (Opt::CpuWidget, "topbar-widget-cpu.txt"),
    (Opt::MemWidget, "topbar-widget-memory.txt"),
    (Opt::NoStore, "topbar-no-store.txt"),
    (Opt::NoAltHover, "topbar-no-alttab-hover.txt"),
    (Opt::ClickPreview, "topbar-click-preview.txt"),
    (Opt::OwnMonitor, "topbar-own-monitor.txt"),
    (Opt::PrtScRegion, "topbar-prtsc-region.txt"),
    (Opt::NoKill, "topbar-no-kill.txt"),
    (Opt::NeverCombine, "topbar-never-combine.txt"),
    (Opt::PreviewGlass, "topbar-preview-glass.txt"),
    (Opt::AppIconPx, "topbar-app-icon-px.txt"), // 0: follow the Icons size; else the app icons' size in logical px
    (Opt::Island, "topbar-island.txt"), // the Dynamic Island at the top of the screen
    (Opt::IslandNotch, "topbar-island-notch.txt"), // 1: hangs from the top edge like a notch instead of floating
    (Opt::IslandSlim, "topbar-island-slim.txt"), // 1: folds into a thin line when nothing is going on
    (Opt::IslandHideToasts, "topbar-island-hide-toasts.txt"), // 1: hide duplicate standard Windows toast popups when Island is on
    (Opt::RecFollow, "topbar-rec-follow.txt"), // 1: smooth-pan the Win+Shift+R recording region when the cursor leaves it
    (Opt::RecFollowSpeed, "topbar-rec-follow-speed.txt"), // 0 smooth, 1 medium, 2 fast
    (Opt::Acrylic, "topbar-acrylic.txt"), // 1: enable native Windows 11 DWM Acrylic blur on top of the bar & Dynamic Island
    (Opt::FullStart, "topbar-full-start.txt"), // 1: instant fullscreen Launchpad Start menu over DWM Acrylic
    (Opt::NoGlazeWm, "topbar-no-glazewm.txt"), // 1: disable automatic GlazeWM v3 IPC workspace strip
    (Opt::GlazeMinimal, "topbar-glaze-minimal.txt"), // 1: hide taskbar window buttons while GlazeWM is connected (Zebar/Waybar mode)
    (Opt::NoDate, "topbar-no-date.txt"), // 1: compact single-line clock without date
    (Opt::NoBatPct, "topbar-no-bat-pct.txt"), // 1: show only battery icon without percentage text
    (Opt::BatteryEco, "topbar-battery-eco.txt"), // 1: drop DWM Acrylic while on battery
    (Opt::HideWslApps, "topbar-hide-wsl.txt"), // 1: hide WSL (Ubuntu...) apps in Launchpad
    (Opt::DedupeApps, "topbar-dedupe-apps.txt"), // 1: hide duplicate-name shortcuts in Launchpad
];
static OPT_VALS: std::sync::OnceLock<[std::sync::atomic::AtomicU32; OPTS.len()]> = std::sync::OnceLock::new();

fn opt_vals() -> &'static [std::sync::atomic::AtomicU32; OPTS.len()] {
    OPT_VALS.get_or_init(|| OPTS.map(|(_, f)| std::fs::read_to_string(appdata_file(f)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0).into()))
}

pub(crate) fn opt(o: Opt) -> u32 {
    opt_vals()[o as usize].load(Relaxed)
}

pub(crate) fn uncombine() -> bool {
    opt(Opt::NeverCombine) != 0
}

fn show_labels() -> bool {
    uncombine() && !vert()
}

unsafe fn win_title(w: HWND) -> String {
    let mut b = [0u16; 256];
    let n = GetWindowTextW(w, b.as_mut_ptr(), 256).max(0) as usize;
    let t = String::from_utf16_lossy(&b[..n]);
    if !t.trim().is_empty() {
        return t;
    }
    let exe = exe_of(w);
    std::path::Path::new(&exe).file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string()
}

pub(crate) fn set_opt(o: Opt, v: u32) {
    opt_vals()[o as usize].store(v, Relaxed);
    let f = appdata_file(OPTS[o as usize].1);
    let _ = if v == 0 { std::fs::remove_file(f) } else { std::fs::write(f, v.to_string()) };
}

fn uses(name: &str) -> u32 {
    USAGE
        .lock()
        .unwrap()
        .get_or_insert_with(|| std::fs::read_to_string(appdata_file("topbar-usage.txt")).unwrap_or_default().lines().filter_map(|l| l.rsplit_once('\t')).filter_map(|(k, n)| Some((k.to_string(), n.parse().ok()?))).collect())
        .get(name)
        .copied()
        .unwrap_or(0)
}
/// Counts one launch of the shortcut at `path` (by file name, so the same app pinned and in Start counts together).
fn bump(path: &str) {
    bump_name(&std::path::Path::new(path).file_stem().unwrap_or_default().to_string_lossy());
}
/// Counts one launch of the app called `name` (Start search ranks by it).
fn bump_name(name: &str) {
    let name = name.to_lowercase();
    uses(&name); // loads the file first
    let mut g = USAGE.lock().unwrap();
    let m = g.as_mut().unwrap();
    *m.entry(name).or_insert(0) += 1;
    let _ = std::fs::write(appdata_file("topbar-usage.txt"), m.iter().map(|(k, n)| format!("{k}\t{n}\n")).collect::<String>());
}
fn lnk_uses(lnk: &std::path::Path) -> u32 {
    uses(&lnk.file_stem().unwrap_or_default().to_string_lossy().to_lowercase())
}

thread_local! {
    static HOST: Cell<HWND> = const { Cell::new(null_mut()) };
    static SKIP: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) }; // windows their app took off the taskbar (ITaskbarList::DeleteTab)
    static TIPWND: Cell<HWND> = const { Cell::new(null_mut()) };
    static SWWND: Cell<HWND> = const { Cell::new(null_mut()) }; // the Alt+Tab switcher
    static SW: RefCell<(Vec<HWND>, usize)> = const { RefCell::new((Vec::new(), 0)) }; // its windows (z-order) and selection
    static TIP: RefCell<String> = const { RefCell::new(String::new()) };
    static PINS: RefCell<Vec<Pin>> = const { RefCell::new(Vec::new()) };
    static BTNS: RefCell<Vec<Btn>> = const { RefCell::new(Vec::new()) }; // [0] is always Start (pin None, no wins)
    static BUTTON_ORDER: RefCell<Vec<DragButton>> = const { RefCell::new(Vec::new()) };
    static TAPPS: RefCell<Vec<TIcon>> = const { RefCell::new(Vec::new()) };
    static SHOWN: RefCell<Option<Vec<String>>> = const { RefCell::new(None) }; // tray icons kept on the bar (by exe); None = none: every tray icon lives in the chevron flyout
    static TRAYFLY: Cell<HWND> = const { Cell::new(null_mut()) };
    static TRAY_MENU_OWNER: Cell<u32> = const { Cell::new(0) };
    static TF_ANIM: Cell<(u64, i32, i32)> = const { Cell::new((0, 0, 0)) }; // tray flyout: when it opened, its final x, y
    static FHOT: Cell<i32> = const { Cell::new(-1) };
    static HOT: Cell<i32> = const { Cell::new(NONE) };
    static ORDER: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) }; // unpinned windows in the order their buttons were added
    static HV: RefCell<HashMap<i32, (f32, u64)>> = RefCell::new(HashMap::new()); // hover fade per element: (0..1, last update ms)
    static BUSY: Cell<bool> = const { Cell::new(false) }; // a fade is still running: the painter asks for another frame
    static BAR_P: Cell<f32> = const { Cell::new(0.0) }; // bar slide: 0 = off screen, 1 = in place
    static BAR_T: Cell<u64> = const { Cell::new(0) };
    static DESK_T: Cell<u64> = const { Cell::new(0) }; // last moment the bar had a reason to stay on the desktop
    static SCALE: Cell<f32> = const { Cell::new(1.0) };
    static FS_WND: Cell<isize> = const { Cell::new(0) }; // the window last seen fullscreen (fullscreen_now)
    static FS_OFF: Cell<u64> = const { Cell::new(0) }; // when a fullscreen window was last missing, ms (0 = it is there)
    static OLD_STATE: Cell<usize> = const { Cell::new(ABS_ALWAYSONTOP as usize) };
    static BAT: Cell<(i32, bool)> = const { Cell::new((-1, false)) }; // (percent or -1 = no battery, on AC)
    static VOL: Cell<(i32, bool)> = const { Cell::new((-1, false)) }; // (percent or -1 = unknown, muted)
    static WIFI: Cell<i32> = const { Cell::new(-1) }; // signal quality 0..100, -1 = not on wifi
    static INET: Cell<bool> = const { Cell::new(true) }; // Windows sees a way to the internet (any adapter)
    static TICK: Cell<u32> = const { Cell::new(0) };
    static EP: RefCell<Option<IAudioEndpointVolume>> = const { RefCell::new(None) };
    static TB_MSG: Cell<u32> = const { Cell::new(0) }; // "TaskbarCreated"
    static SH_MSG: Cell<u32> = const { Cell::new(0) }; // "SHELLHOOK": window events for the shell (we are the shell hook window without explorer)
    static EXP_TRAY: Cell<HWND> = const { Cell::new(null_mut()) }; // explorer's taskbar we registered with
    static FLASH: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) }; // windows asking for attention (FlashWindowEx) until activated (#129)
    static APP_FG: Cell<HWND> = const { Cell::new(null_mut()) }; // last foreground window that is not ours: the language button acts on it
    static LANG_TRY: Cell<(u32, usize, usize)> = const { Cell::new((0, 0, 0)) }; // (thread, layout before, layout asked for) of the last switch, checked by timer 7
    static BAR_WORK: Cell<(i32, i32, i32, i32)> = const { Cell::new((-1, -1, -1, -1)) }; // last work area reserved by place()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn sc(v: i32) -> i32 {
    (v as f32 * SCALE.get()) as i32
}
/// Taskbar symbols use the chosen size; slots and hit targets stay unchanged.
fn icon_sc(v: i32) -> i32 {
    sc((v as f32 * i18n::style::icon_size() as f32 / 100.0).round() as i32).max(1)
}
pub(crate) fn compact_bar() -> bool {
    i18n::style::bar_size() == 3
}
fn bar_h() -> i32 {
    let d = [-6, 0, 8, -20][i18n::style::bar_size() as usize % 4]; // small / normal / large / compact (28 px)
    if vert() { sc(60 + d) } else { sc(BAR_H + d) }
}
fn sys_bat_w() -> i32 {
    if opt(Opt::NoBatPct) != 0 { SYS_BAT_W + 6 } else { SYS_BAT }
}
/// The width of the right group: exactly what paint() draws at those offsets. A wider slot was a hole between the
/// volume icon and the clock (and a click on empty space opened the battery panel).
fn sys_w() -> i32 {
    sc(SYS_LANG + SYS_WIFI + SYS_VOL + SYS_END + if BAT.get().0 >= 0 { sys_bat_w() } else { 0 })
}
/// Width and height of `s` in the font `f` of `dc`.
unsafe fn text_size(dc: HDC, f: HFONT, s: &str) -> (i32, i32) {
    SelectObject(dc, f);
    let w = wide(s);
    let mut sz: SIZE = zeroed();
    GetTextExtentPoint32W(dc, w.as_ptr(), w.len() as i32 - 1, &mut sz);
    (sz.cx, sz.cy)
}
/// The clock cell: the wider of the time and the date in the bar's own fonts (the ones it paints them with), with the
/// same air on both sides, so a narrow clock ("9:05") and a wide date sit the same in it.
fn clock_w() -> i32 {
    unsafe {
        let [f_mono, f_mono_sm] = mono_fonts();
        let dc = CreateCompatibleDC(null_mut());
        let (tm, dt) = clock_texts();
        let w = clock_cell_w(text_size(dc, f_mono, &tm).0, text_size(dc, f_mono_sm, &dt).0);
        DeleteDC(dc);
        w
    }
}
/// The cell of the clock: the wider of its two lines (or both side-by-side in 28 px compact mode, or time only when NoDate is on) plus air on both sides.
fn clock_cell_w(tw: i32, dw: i32) -> i32 {
    if opt(Opt::NoDate) != 0 {
        return (tw + 2 * sc(CLOCK_PAD)).max(sc(48));
    }
    let inner = if compact_bar() { tw + sc(6) + dw } else { tw.max(dw) };
    (inner + 2 * sc(CLOCK_PAD)).max(sc(CLOCK_MIN))
}
/// Screen y of the bar's top edge when it is in place (bottom of the primary monitor, or its top in the tiling style).
unsafe fn bar_top() -> i32 {
    if at_top() { dock_gap() } else { GetSystemMetrics(SM_CYSCREEN) - bar_h() - dock_gap() }
}

// ---------- taskbar / appbar ----------

const FCELL: i32 = 38;

/// (columns, window width, window height) for the current number of icons.
fn fly_size() -> (usize, i32, i32) {
    let n = over_idx().len().max(1);
    let cols = n.min(6);
    (cols, sc(FCELL) * cols as i32 + sc(16), sc(FCELL) * n.div_ceil(cols) as i32 + sc(16) + sc(26))
}

/// Screen position of the tray overflow for its current size.
unsafe fn fly_pos(fw: i32, fh: i32) -> (i32, i32) {
    let scr = GetSystemMetrics(SM_CXSCREEN);
    let (bx, bw) = bar_x_w();
    let cx = bx + layout(if vert() { axis_len() } else { bw }).apps.0 + sc(12); // above the chevron
    if vert() {
        (side_x(fw), (cx - fh / 2).min(GetSystemMetrics(SM_CYSCREEN) - fh - sc(8)).max(sc(8)))
    } else {
        ((cx - fw / 2).min(scr - fw - sc(8)).max(sc(8)), pop_y(fh))
    }
}

/// After an icon moves between the bar and the overflow: redraw both, and resize the open flyout.
unsafe fn fly_refresh() {
    let bar = BAR.load(Relaxed) as HWND;
    InvalidateRect(bar, null(), 0);
    let w = TRAYFLY.get();
    if IsWindowVisible(w) == 0 {
        return;
    }
    let (_, fw, fh) = fly_size();
    let (x, y) = fly_pos(fw, fh);
    TF_ANIM.set((TF_ANIM.get().0, x, y));
    SetWindowRgn(w, CreateRoundRectRgn(0, 0, fw + 1, fh + 1, rr(12), rr(12)), 1);
    SetWindowPos(w, null_mut(), x, y, fw, fh, SWP_NOZORDER | SWP_NOACTIVATE);
    InvalidateRect(w, null(), 0);
}

unsafe fn fly_toggle() {
    let w = TRAYFLY.get();
    if IsWindowVisible(w) != 0 {
        hide_tray_flyout(w);
        return;
    }
    TRAY_MENU_OWNER.set(0);
    let (_, fw, fh) = fly_size();
    FHOT.set(-1);
    let (x, y) = fly_pos(fw, fh);
    TF_ANIM.set((now_ms(), x, y));
    SetWindowRgn(w, CreateRoundRectRgn(0, 0, fw + 1, fh + 1, rr(12), rr(12)), 1);
    SetLayeredWindowAttributes(w, 0, 0, LWA_ALPHA); // tf_step fades it in
    SetWindowPos(w, HWND_TOPMOST, x, y + tf_slide(0.0), fw, fh, SWP_SHOWWINDOW);
    InvalidateRect(BAR.load(Relaxed) as HWND, null(), 0); // the bar's chevron turns with it
    SetTimer(w, 1, 15, None);
    SetForegroundWindow(w); // Escape dismisses the panel while it has focus
}

unsafe fn hide_tray_flyout(window: HWND) {
    TRAY_MENU_OWNER.set(0);
    KillTimer(window, 1);
    ShowWindow(window, SW_HIDE);
    let bar = BAR.load(Relaxed) as HWND;
    if !bar.is_null() {
        InvalidateRect(bar, null(), 0); // the bar's chevron turns with it
    }
}

unsafe fn tray_foreground_changed(window: HWND, pid: u32) {
    let flyout = TRAYFLY.get();
    if !window.is_null() && window != flyout && IsWindowVisible(flyout) != 0
        && (pid == 0 || pid != TRAY_MENU_OWNER.get()) {
        hide_tray_flyout(flyout);
    }
}

/// Right-click on the chevron: checked list of which tray icons stay on the bar (touchpad-friendly: two-finger tap).
unsafe fn choose_shown() {
    let shown = SHOWN.with_borrow(|s| s.clone()).unwrap_or_default();
    let all: Vec<(String, String)> = TAPPS.with_borrow(|t| {
        t.iter().filter(|x| !x.hidden).map(|x| (x.key.clone(), x.tip.lines().next().unwrap_or("").trim().to_string())).collect()
    });
    let items = all.iter().map(|(key, tip)| fly::MItem::new(if tip.is_empty() { key.clone() } else { tip.clone() }).on(shown.contains(key))).collect();
    let head = (
        null_mut(),
        "\u{E7F4}",
        t!("Значки на панели", "Icons on the bar", ja: "バー上のアイコン", pt: "Ícones na barra", zh: "任务栏上的图标", es: "Iconos en la barra", fr: "Icônes de la barre").to_string(),
        t!("Нажмите, чтобы показать или убрать", "Click to show or hide", ja: "クリックで表示 / 非表示", pt: "Clique para mostrar ou ocultar", zh: "点击显示或隐藏", es: "Haz clic para mostrar u ocultar", de: "Klicken zum Ein- oder Ausblenden", fr: "Cliquez pour afficher ou masquer", tr: "Göstermek veya gizlemek için tıkla", tw: "按一下以顯示或隱藏").to_string(),
    );
    let bar = BAR.load(Relaxed) as HWND;
    fly::menu(tip_cx(&bar_layout(bar), TAPP), Some(head), items, move |i| {
        if let Some((key, _)) = all.get(i) {
            toggle_shown(key);
            unsafe { fly_refresh() };
        }
    });
}

/// How far the tray flyout still is from its place at opening progress `e` (0..1): it rises toward the bar's far side.
unsafe fn tf_slide(e: f32) -> i32 {
    let d = ((1.0 - e) * sc(14) as f32) as i32;
    if at_top() { -d } else { d }
}

/// Opening progress 0..1 of the tray flyout, eased, and of its icon `n` (each one starts 25 ms after the previous).
unsafe fn tf_progress(n: i32) -> f32 {
    let age = now_ms().saturating_sub(TF_ANIM.get().0) as f32;
    ease(((age - 25.0 * n as f32) / 200.0).clamp(0.0, 1.0))
}

unsafe extern "system" fn fly_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let cell_at = |lp: LPARAM| -> i32 {
        let (x, y) = ((lp & 0xffff) as i16 as i32 - sc(8), ((lp >> 16) & 0xffff) as i16 as i32 - sc(8));
        let (cols, _, _) = fly_size();
        let n = over_idx().len() as i32;
        if x < 0 || y < 0 || x >= sc(FCELL) * cols as i32 {
            return -1;
        }
        let i = (y / sc(FCELL)) * cols as i32 + x / sc(FCELL);
        if i < n { i } else { -1 }
    };
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let wdc = BeginPaint(hwnd, &mut ps);
            let mut r: RECT = zeroed();
            GetClientRect(hwnd, &mut r);
            // drawn off screen first: painting every animation frame straight to the window flickered (#199)
            let (dc, bmp) = (CreateCompatibleDC(wdc), CreateCompatibleBitmap(wdc, r.right, r.bottom));
            let screen_bmp = SelectObject(dc, bmp);
            fill(dc, r, pal().line, sc(12));
            fill(dc, RECT { left: 1, top: 1, right: r.right - 1, bottom: r.bottom - 1 }, pal().bg, sc(12));
            let (cols, _, _) = fly_size();
            let f = tip_font();
            let of = SelectObject(dc, f);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, pal().dim);
            let mut tip = String::new();
            let over = over_idx();
            TAPPS.with_borrow(|t| {
                for (n, ti) in over.iter().map(|&i| &t[i]).enumerate() {
                    let (x, y) = (sc(8) + (n % cols) as i32 * sc(FCELL), sc(8) + (n / cols) as i32 * sc(FCELL));
                    if FHOT.get() == n as i32 {
                        fill(dc, RECT { left: x, top: y, right: x + sc(FCELL), bottom: y + sc(FCELL) }, pal().hover, sc(6));
                        tip = ti.tip.clone();
                    }
                    if !ti.icon.is_null() {
                        // 16 logical px, the small-icon size apps make theirs for: any other size gets resampled and blurs
                        let r = tray::overflow_icon_bounds(n, cols);
                        let size = r.right - r.left;
                        DrawIconEx(dc, r.left, r.top, ti.icon, size, size, 0, null_mut(), DI_NORMAL);
                    }
                }
            });
            if tip.is_empty() {
                tip = if over.is_empty() {
                    t!("Больше значков нет", "No more icons", ja: "これ以上アイコンはありません", pt: "Não há mais ícones", zh: "没有更多图标", es: "No hay más iconos", de: "Keine weiteren Symbole", fr: "Plus d’icônes", tr: "Başka simge yok", tw: "沒有更多圖示").into()
                } else {
                    t!("Средняя кнопка или Ctrl+клик: на панель", "Middle click or Ctrl+click: move to the bar", ja: "中クリックまたは Ctrl+クリック: バーに移動", pt: "Clique do meio ou Ctrl+clique: mover para a barra", zh: "中键或 Ctrl+单击：移到任务栏", es: "Clic central o Ctrl+clic: mover a la barra", fr: "Clic du milieu ou Ctrl+clic : déplacer vers la barre").into()
                };
            }
            let mut tr = RECT { left: sc(10), top: r.bottom - sc(26), right: r.right - sc(10), bottom: r.bottom - sc(4) };
            DrawTextW(dc, wide(&tip).as_ptr(), -1, &mut tr, DT_LEFT | DT_NOPREFIX | DT_SINGLELINE | DT_END_ELLIPSIS | DT_VCENTER);
            SelectObject(dc, of);
            DeleteObject(f);
            BitBlt(wdc, 0, 0, r.right, r.bottom, dc, 0, 0, SRCCOPY);
            SelectObject(dc, screen_bmp);
            DeleteObject(bmp);
            DeleteDC(dc);
            EndPaint(hwnd, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        WM_MOUSEMOVE => {
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            TrackMouseEvent(&mut tme);
            if FHOT.replace(cell_at(lp)) != cell_at(lp) {
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_MOUSELEAVE => {
            FHOT.set(-1);
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let i = cell_at(lp);
            let ti = over_idx().get(i.max(0) as usize).and_then(|&k| TAPPS.with_borrow(|t| t.get(k).map(|x| ((x.hwnd, x.uid, x.cb, x.ver), x.key.clone()))));
            if let (true, Some((t, key))) = (i >= 0, ti) {
                // middle-click, or Ctrl+left for touchpads without a middle button
                let move_to_bar = msg == WM_MBUTTONDOWN || (msg == WM_LBUTTONDOWN && GetAsyncKeyState(VK_CONTROL as i32) < 0);
                if move_to_bar {
                    toggle_shown(&key);
                    fly_refresh();
                } else {
                    let mut pid = 0;
                    GetWindowThreadProcessId(t.0, &mut pid);
                    // The app may bring up its own menu as soon as it receives the click.
                    TRAY_MENU_OWNER.set(pid);
                    tray_click(t, msg == WM_LBUTTONDOWN);
                }
            }
            0
        }
        WM_KEYDOWN if wp == VK_ESCAPE as usize => {
            hide_tray_flyout(hwnd);
            0
        }
        WM_TIMER => {
            let (_, x, y) = TF_ANIM.get();
            let e = tf_progress(0);
            SetLayeredWindowAttributes(hwnd, 0, (255.0 * e) as u8, LWA_ALPHA);
            SetWindowPos(hwnd, null_mut(), x, y + tf_slide(e), 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            InvalidateRect(hwnd, null(), 0);
            if e >= 1.0 {
                KillTimer(hwnd, 1);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tray_flyout_tests {
    #[test]
    fn overflow_stays_open_for_icon_clicks_and_the_apps_menu() {
        use super::*;

        unsafe {
            let create = || CreateWindowExW(WS_EX_NOACTIVATE, wide("STATIC").as_ptr(), null(),
                WS_POPUP | WS_VISIBLE, -28000, -26000, 96, 96, null_mut(), null_mut(), GetModuleHandleW(null()), null());
            let flyout = create();
            let owner = create();
            assert!(!flyout.is_null() && !owner.is_null());
            TRAYFLY.set(flyout);
            const CALLBACK: u32 = WM_APP + 16;
            TAPPS.set(vec![TIcon { hwnd: owner, uid: 7, guid: [0; 16], icon: null_mut(), cb: CALLBACK,
                ver: 0, hidden: false, tip: String::new(), key: "tray-test".into() }]);
            let at = (sc(18) << 16 | sc(18)) as LPARAM;
            for (click, release) in [(WM_LBUTTONDOWN, WM_LBUTTONUP), (WM_RBUTTONDOWN, WM_RBUTTONUP)] {
                fly_proc(flyout, click, 0, at);
                assert_ne!(IsWindowVisible(flyout), 0);
                let mut message = MSG::default();
                assert_ne!(PeekMessageW(&mut message, owner, CALLBACK, CALLBACK, PM_REMOVE), 0);
                assert_eq!(message.lParam as u32, click);
                assert_ne!(PeekMessageW(&mut message, owner, CALLBACK, CALLBACK, PM_REMOVE), 0);
                assert_eq!(message.lParam as u32, release);
            }
            let mut pid = 0;
            GetWindowThreadProcessId(owner, &mut pid);
            tray_foreground_changed(owner, pid);
            assert_ne!(IsWindowVisible(flyout), 0);
            tray_foreground_changed(owner, 0); // a foreground change outside the app's menu
            assert_eq!(IsWindowVisible(flyout), 0);
            ShowWindow(flyout, SW_SHOWNA);
            fly_proc(flyout, WM_KEYDOWN, VK_ESCAPE as usize, 0);
            assert_eq!(IsWindowVisible(flyout), 0);
            TAPPS.set(Vec::new());
            TRAYFLY.set(null_mut());
            DestroyWindow(owner);
            DestroyWindow(flyout);
        }
    }
}

// ---------- tray tooltip: a small popup under the icon after the mouse rests on it ----------

unsafe fn tip_font() -> HFONT {
    CreateFontW(-sc(12), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(ui_face()).as_ptr())
}

unsafe extern "system" fn tip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg != WM_PAINT {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let mut ps: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    fill(dc, r, pal().line, sc(8));
    fill(dc, RECT { left: 1, top: 1, right: r.right - 1, bottom: r.bottom - 1 }, pal().bg, sc(8));
    let f = tip_font();
    let of = SelectObject(dc, f);
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, pal().text);
    let mut tr = RECT { left: sc(8), top: sc(5), right: r.right - sc(8), bottom: r.bottom - sc(5) };
    TIP.with_borrow(|s| DrawTextW(dc, wide(s).as_ptr(), -1, &mut tr, DT_LEFT | DT_NOPREFIX | DT_WORDBREAK));
    SelectObject(dc, of);
    DeleteObject(f);
    EndPaint(hwnd, &ps);
    0
}

/// Tooltip text of a bar element ("" = none).
unsafe fn tip_text(h: i32) -> String {
    match h {
        SEARCH => "Search".into(),
        TASKVIEW => t!("Представление задач", "Task View", ja: "タスク ビュー", pt: "Visão de Tarefas", es: "Vista de tareas", de: "Aufgabenansicht", fr: "Affichage des tâches", tr: "Görev Görünümü", tw: "工作檢視", ko: "작업 보기").into(),
        POW_R => t!("Перезагрузка", "Restart", ja: "再起動", pt: "Reiniciar", zh: "重启", es: "Reiniciar", de: "Neu starten", fr: "Redémarrer", tr: "Yeniden başlat", tw: "重新啟動").into(),
        POW_S => t!("Завершение работы", "Shut down", ja: "シャットダウン", pt: "Desligar", zh: "关机", es: "Apagar", de: "Herunterfahren", fr: "Arrêter", tr: "Bilgisayarı kapat", tw: "關機").into(),
        KEYB => t!("Сенсорная клавиатура", "Touch keyboard", ja: "タッチ キーボード", pt: "Teclado virtual", zh: "触摸键盘", es: "Teclado táctil", de: "Touchtastatur", fr: "Clavier tactile", tr: "Dokunmatik klavye", tw: "觸控式鍵盤", ko: "터치 키보드").into(),
        0 => "Start".into(),
        TAPP => "Hidden icons".into(),
        GEAR => t!("Настройки панели", "Bar settings", ja: "バーの設定", pt: "Configurações da barra", zh: "任务栏设置", es: "Configuración de la barra", de: "Leisteneinstellungen", fr: "Paramètres de la barre", tr: "Çubuk ayarları", tw: "工作列設定", ko: "작업 표시줄 설정").into(),
        SHOWDESK => t!("Показать рабочий стол", "Show desktop", ja: "デスクトップを表示", pt: "Mostrar a área de trabalho", zh: "显示桌面", es: "Mostrar escritorio", de: "Desktop anzeigen", fr: "Afficher le bureau", tr: "Masaüstünü göster", tw: "顯示桌面").into(),
        CLOCK => {
            let mut t: SYSTEMTIME = zeroed();
            GetLocalTime(&mut t);
            let mut b = [0u16; 80];
            let n = GetDateFormatW(0x0400, 2, &t, null(), b.as_mut_ptr(), 80).max(1) as usize - 1; // DATE_LONGDATE
            String::from_utf16_lossy(&b[..n])
        }
        LANG => tf!("Язык ввода: {}", "Input language: {}", ja: "入力言語: {}", pt: "Idioma de entrada: {}", zh: "输入语言：{}", es: "Idioma de entrada: {}", de: "Eingabesprache: {}", fr: "Langue de saisie : {}", tr: "Giriş dili: {}", tw: "輸入語言：{}", layout_names(layouts().1).0),
        WIFI_I => match net() {
            Link::Wifi(q) => tf!("Wi‑Fi · сигнал {q}%", "Wi‑Fi · signal {q}%", ja: "Wi‑Fi · 信号 {q}%", pt: "Wi‑Fi · sinal {q}%", zh: "Wi‑Fi · 信号 {q}%", es: "Wi‑Fi · señal {q}%", de: "Wi‑Fi · Signal {q} %", fr: "Wi‑Fi · signal {q} %", tr: "Wi-Fi · sinyal %{q}", tw: "Wi‑Fi · 訊號 {q}%"),
            Link::NoInternet(_) => t!("Wi‑Fi подключён, но интернета нет", "Wi‑Fi connected, no internet", ja: "Wi‑Fi 接続済み、インターネットなし", pt: "Wi‑Fi conectado, sem internet", zh: "Wi‑Fi 已连接，无 Internet", es: "Wi‑Fi conectado, sin internet", de: "Wi‑Fi verbunden, kein Internet", fr: "Wi‑Fi connecté, sans accès à Internet", tr: "Wi-Fi bağlı, internet yok", tw: "Wi‑Fi 已連線，沒有網際網路").into(),
            Link::Cable => t!("Интернет по кабелю", "Internet over a cable", ja: "有線のインターネット", pt: "Internet por cabo", zh: "有线网络", es: "Internet por cable", de: "Internet über Kabel", fr: "Internet par câble", tr: "Kablolu internet", tw: "有線網路").into(),
            Link::Offline => t!("Нет подключения к сети", "Not connected", ja: "未接続", pt: "Não conectado", zh: "未连接", es: "No conectado", de: "Nicht verbunden", fr: "Non connecté", tr: "Bağlı değil", tw: "未連線").into(),
        },
        VOL_I => vol_tip(),
        BAT_I => match BAT.get() {
            (p, ac) if p >= 0 => format!("Battery {p}%{}", if ac { " · plugged in" } else { "" }),
            _ => String::new(),
        },
        t if t > TAPP && t < TAPP + 100 => bar_idx().get((t - TAPP - 1) as usize).and_then(|&i| TAPPS.with_borrow(|t| t.get(i).map(|i| i.tip.clone()))).unwrap_or_default(),
        i if i >= 1 => {
            let (wins, pin) = BTNS.with_borrow(|b| b.get(i as usize).map(|b| (b.wins.clone(), b.pin))).unwrap_or_default();
            let title = |w: HWND| {
                let mut b = [0u16; 256];
                let n = GetWindowTextW(w, b.as_mut_ptr(), 256).max(0) as usize;
                String::from_utf16_lossy(&b[..n])
            };
            match wins.first() {
                Some(&w) if wins.len() > 1 => format!("{}  (+{})", title(w), wins.len() - 1),
                Some(&w) => title(w),
                None => PINS.with_borrow(|pins| pin.and_then(|i| pins.get(i)).map(|p| {
                    if p.file_manager { file_manager::NAME.into() } else {
                        std::path::Path::new(&wstr_of(&p.lnk)).file_stem().unwrap_or_default().to_string_lossy().into()
                    }
                }).unwrap_or_default()),
            }
        }
        _ => String::new(),
    }
}

fn vol_tip() -> String {
    match VOL.get() {
        (v, false) if v >= 0 => format!("Volume {v}%"),
        (_, true) => "Muted".into(),
        _ => "Volume".into(),
    }
}

/// Shows `s` in a small rounded popup above the bar, centered on screen x `cx`.
unsafe fn show_tip(s: String, cx: i32) {
    let tw = TIPWND.get();
    if s.is_empty() || tw.is_null() {
        return;
    }
    let (dc, f) = (GetDC(tw), tip_font());
    let of = SelectObject(dc, f);
    let mut r = RECT { left: 0, top: 0, right: sc(280), bottom: 0 };
    DrawTextW(dc, wide(&s).as_ptr(), -1, &mut r, DT_CALCRECT | DT_NOPREFIX | DT_WORDBREAK);
    SelectObject(dc, of);
    DeleteObject(f);
    ReleaseDC(tw, dc);
    let (w, h) = (r.right + sc(16), r.bottom + sc(10));
    TIP.set(s);
    SetWindowRgn(tw, CreateRoundRectRgn(0, 0, w + 1, h + 1, rr(8), rr(8)), 1);
    if vert() {
        let y = (cx - h / 2).min(GetSystemMetrics(SM_CYSCREEN) - h - sc(4)).max(sc(4));
        SetWindowPos(tw, HWND_TOPMOST, side_x(w), y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        InvalidateRect(tw, null(), 1);
        return;
    }
    let x = (cx - w / 2).min(GetSystemMetrics(SM_CXSCREEN) - w - sc(4)).max(sc(4));
    SetWindowPos(tw, HWND_TOPMOST, x, if at_top() { bar_h() - bar_off() + sc(6) } else { bar_top() + bar_off() - h - sc(6) }, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    InvalidateRect(tw, null(), 1);
}

// ---------- Alt+Tab switcher: a grid of the open windows with live previews, most recently used first (#92) ----------

const SW_CLIP_TIMER: usize = 9;

thread_local! {
    static SW_MON: Cell<RECT> = const { Cell::new(RECT { left: 0, top: 0, right: 0, bottom: 0 }) }; // the monitor it is shown on
    static SW_CARDS: RefCell<(Vec<RECT>, Vec<Option<thumbs::Thumbnail>>)> = const { RefCell::new((Vec::new(), Vec::new())) }; // card rects, DWM previews
    static SW_HOVER: Cell<Option<usize>> = const { Cell::new(None) };
    static SW_CLOSE_PRESS: Cell<Option<HWND>> = const { Cell::new(None) };
    // where the pointer was when the cards were laid out: a window appearing under a still pointer gets a WM_MOUSEMOVE,
    // which must not pick the card under it (#183, #116); None once the pointer really moved
    static SW_PT: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    // a game's cursor clip when the switcher opened, and its window: put back on close when we return to it
    static SW_CLIP: Cell<Option<(RECT, HWND)>> = const { Cell::new(None) };
}

/// The pointer is still about where the switcher found it: a hand resting on the mouse while typing Alt+Tab nudges it a
/// few px, and that must not take the pick away from the keyboard (#389). Only a real move hands it to the pointer.
fn nudged(at: (i32, i32), now: (i32, i32), slack: i32) -> bool {
    (at.0 - now.0).abs() <= slack && (at.1 - now.1).abs() <= slack
}

unsafe fn cursor() -> (i32, i32) {
    let mut p: POINT = zeroed();
    GetCursorPos(&mut p);
    (p.x, p.y)
}

/// A clip smaller than the whole virtual desktop: a game (or another app) has confined the pointer.
unsafe fn clipped(c: &RECT) -> bool {
    c.left > GetSystemMetrics(SM_XVIRTUALSCREEN)
        || c.top > GetSystemMetrics(SM_YVIRTUALSCREEN)
        || c.right < GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN)
        || c.bottom < GetSystemMetrics(SM_YVIRTUALSCREEN) + GetSystemMetrics(SM_CYVIRTUALSCREEN)
}

unsafe fn alt_tab(back: bool) {
    let sw = SWWND.get();
    if IsWindowVisible(sw) == 0 {
        let mut v: Vec<HWND> = Vec::new();
        EnumWindows(Some(collect), &mut v as *mut _ as LPARAM); // z-order: the active window first, then the one before it
        // per monitor: only the windows on the active window's monitor (when there is another one to switch to), shown on that monitor
        let mut mon = RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) };
        if i18n::style::alttab_per_monitor() && !v.is_empty() {
            let of = |w: HWND| MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST);
            let m0 = of(v[0]);
            let mut mi: MONITORINFO = zeroed();
            mi.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(m0, &mut mi) != 0 {
                let same: Vec<HWND> = v.iter().copied().filter(|&w| of(w) == m0).collect();
                if same.len() > 1 {
                    v = same;
                    mon = mi.rcMonitor;
                }
            }
        }
        let n = v.len();
        if n == 0 {
            return SWITCHING.store(false, Relaxed);
        }
        SW.set((v, if n == 1 { 0 } else if back { n - 1 } else { 1 }));
        SW_MON.set(mon);
        // a game in mouse-look clips the pointer to a pixel at its center and re-clips it while it keeps the focus, so the
        // pointer snaps back the moment it leaves the cards. Take the focus (as the system switcher does) so the game lets
        // the pointer go anywhere, and release the clip too in case it keeps it without the focus.
        let mut c: RECT = zeroed();
        let fg = GetForegroundWindow();
        SW_CLIP.set(None);
        if GetClipCursor(&mut c) != 0 && clipped(&c) {
            SW_CLIP.set(Some((c, fg)));
            ClipCursor(null());
            SetTimer(sw, SW_CLIP_TIMER, 10, None);
        }
        sw_layout(sw);
        if SW_CLIP.get().is_some() {
            let ex = GetWindowLongW(sw, GWL_EXSTYLE) as u32;
            SetWindowLongW(sw, GWL_EXSTYLE, (ex & !WS_EX_NOACTIVATE) as i32);
            force_fg(sw);
        }
    } else {
        SW.with_borrow_mut(|(v, i)| *i = if back { (*i + v.len() - 1) % v.len() } else { (*i + 1) % v.len() });
    }
    InvalidateRect(sw, null(), 0);
}

/// Sizes the switcher for its windows (centered on its monitor) and puts the live previews on the cards.
unsafe fn sw_layout(sw: HWND) {
    SW_HOVER.set(None);
    SW_PT.set(Some(cursor()));
    let mon = SW_MON.get();
    let (scr, sch) = (mon.right - mon.left, mon.bottom - mon.top);
    let pad = sc(thumbs::GAP) + sc(4);
    let wins = SW.with_borrow(|(v, _)| v.clone());
    let k = if opt(Opt::BigAltTab) != 0 { 5 } else { 3 }; // halves: bigger than the hover previews (#190)
    let (mut rects, tw, th) = thumbs::grid(wins.len(), scr * 9 / 10 - 2 * pad, sch * 8 / 10 - 2 * pad, sc(thumbs::CARD_W * k / 2), sc(thumbs::CARD_H * k / 2), sc(thumbs::GAP));
    rects.iter_mut().for_each(|r| *r = RECT { left: r.left + pad, top: r.top + pad, right: r.right + pad, bottom: r.bottom + pad });
    let (w, h) = (tw + 2 * pad, th + 2 * pad);
    SW_CARDS.with_borrow_mut(|(_, ids)| thumbs::unregister(sw, ids));
    SetWindowRgn(sw, CreateRoundRectRgn(0, 0, w + 1, h + 1, rr(18), rr(18)), 1);
    SetWindowPos(sw, HWND_TOPMOST, mon.left + (scr - w) / 2, mon.top + (sch - h) / 2, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    let ids = thumbs::register(sw, &wins, &rects);
    SW_CARDS.set((rects, ids));
}

/// Request a normal close without activating the target. The app may cancel, so wait for its window to go away.
unsafe fn alt_close(index: usize) {
    let w = SW.with_borrow(|(v, _)| v.get(index).copied());
    if let Some(w) = w {
        PostMessageW(w, WM_CLOSE, 0, 0);
    }
}

unsafe fn sw_remove_window(w: HWND) {
    let empty = SW.with_borrow_mut(|(v, i)| {
        let index = v.iter().position(|&candidate| candidate == w)?;
        v.remove(index);
        *i = (*i - usize::from(index < *i)).min(v.len().saturating_sub(1));
        Some(v.is_empty())
    });
    if empty == Some(true) {
        alt_done(true);
        SWITCHING.store(false, Relaxed);
    } else if empty == Some(false) {
        sw_layout(SWWND.get());
        InvalidateRect(SWWND.get(), null(), 0);
    }
}

/// Alt released: switch to the selected window (restored if minimized). Esc: just close.
unsafe fn alt_done(cancel: bool) {
    ShowWindow(SWWND.get(), SW_HIDE);
    KillTimer(SWWND.get(), SW_CLIP_TIMER);
    SW_HOVER.set(None);
    SW_CLOSE_PRESS.set(None);
    SW_CARDS.with_borrow_mut(|(r, ids)| {
        thumbs::unregister(SWWND.get(), ids);
        r.clear();
    });
    let (v, i) = SW.take();
    let target = v.get(i).copied().filter(|&w| !cancel && IsWindowVisible(w) != 0);
    if let Some(w) = target {
        if w as isize != FS_WND.get() {
            FS_LEFT.set(now_ms()); // the user left the fullscreen window: no settling wait (#269)
        }
        bring(w);
    }
    // we took the focus and made the switcher activatable because a game was clipping the pointer: put the style back,
    // return the focus to that game on Esc, and give it its mouse-look clip back when we stay on / return to it
    if let Some((c, fg)) = SW_CLIP.take() {
        let sw = SWWND.get();
        let ex = GetWindowLongW(sw, GWL_EXSTYLE) as u32;
        SetWindowLongW(sw, GWL_EXSTYLE, (ex | WS_EX_NOACTIVATE) as i32);
        let return_to_game = cancel && IsWindowVisible(fg) != 0;
        if return_to_game {
            force_fg(fg);
        }
        if return_to_game || target == Some(fg) {
            ClipCursor(&c);
        }
    }
}

unsafe extern "system" fn sw_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp & 0xffff) as i16 as i32, (lp >> 16) as i16 as i32);
    let at = || SW_CARDS.with_borrow(|(r, _)| thumbs::card_at(r, x, y));
    let close_at = |k| SW_CARDS.with_borrow(|(r, _)| {
        let c = thumbs::close_rect(&r[k]);
        x >= c.left && x < c.right && y >= c.top && y < c.bottom
    });
    let close_shown = |k| SW_HOVER.get() == Some(k) || SW.with_borrow(|(_, i)| *i == k);
    match msg {
        WM_PAINT => SW.with_borrow(|(v, sel)| SW_CARDS.with_borrow(|(r, ids)| thumbs::paint(hwnd, v, r, ids, Some(*sel), SW_HOVER.get()))),
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
        WM_MOUSEMOVE => {
            if SW_PT.get().is_some_and(|p| nudged(p, cursor(), sc(10))) {
                return 0;
            }
            SW_PT.set(None);
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            TrackMouseEvent(&mut tme);
            let hit = at();
            let hover_changed = SW_HOVER.replace(hit) != hit;
            // Even when hovering does not pick a window, show which card can be closed.
            let selection_changed = opt(Opt::NoAltHover) == 0 && hit.is_some_and(|k|
                SW.with_borrow_mut(|(_, i)| std::mem::replace(i, k)) != k);
            if hover_changed || selection_changed {
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_MOUSELEAVE => {
            if SW_HOVER.take().is_some() { InvalidateRect(hwnd, null(), 0); }
        }
        WM_LBUTTONDOWN => {
            let hit = at().filter(|&k| close_at(k) && close_shown(k));
            SW_CLOSE_PRESS.set(hit.and_then(|k| SW.with_borrow(|(v, _)| v.get(k).copied())));
        }
        WM_LBUTTONUP => {
            let pressed = SW_CLOSE_PRESS.take();
            let Some(k) = at() else { return 0 };
            if let Some(w) = pressed {
                if close_at(k) && SW.with_borrow(|(v, _)| v.get(k) == Some(&w)) {
                    alt_close(k);
                }
            } else {
                SW.with_borrow_mut(|(_, i)| *i = k);
                SWITCHING.store(false, Relaxed);
                if GetAsyncKeyState(VK_MENU as i32) < 0 {
                    keys(&[0xE8]); // Alt is still down: its release must not open the menu bar of the app we switch to
                }
                alt_done(false);
            }
        }
        WM_MBUTTONUP => { if let Some(k) = at() { alt_close(k); } }
        WM_MOUSEWHEEL => alt_tab((wp >> 16) as i16 > 0),
        WM_TIMER if wp == SW_CLIP_TIMER => { ClipCursor(null()); }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

unsafe fn hide_tip(bar: HWND) {
    KillTimer(bar, 2);
    ShowWindow(TIPWND.get(), SW_HIDE);
}

unsafe fn set_state(hwnd: HWND, state: usize) {
    let mut ab: APPBARDATA = zeroed();
    ab.cbSize = size_of::<APPBARDATA>() as u32;
    ab.hWnd = hwnd;
    ab.lParam = state as isize;
    SHAppBarMessage(ABM_SETSTATE, &mut ab);
}

/// Hides the real taskbar and sets it to auto-hide so Windows gives its work-area strip back.
unsafe fn hide_taskbar() {
    set_state(tray()[0], ABS_AUTOHIDE as usize);
    for t in ours_to_hide() {
        ShowWindow(t, SW_HIDE);
    }
}

/// Explorer's taskbars the bar replaces: the other monitors' ones only while it has a bar of its own there.
unsafe fn ours_to_hide() -> Vec<HWND> {
    let mut t = tray();
    t.truncate(if second::enabled() { usize::MAX } else { 1 });
    t.retain(|t| !t.is_null());
    t
}

fn taskbar_state_file() -> PathBuf {
    appdata_file("topbar-taskbar-state.txt")
}

/// The taskbar mode (always on top / auto-hide bits) the user had before the bar hid it. It lives in a file so that
/// `--restore` (reshell's watchdog after a crash) puts back the user's own mode, not the Windows default.
fn saved_taskbar_state() -> Option<usize> {
    std::fs::read_to_string(taskbar_state_file()).ok()?.trim().parse().ok()
}

fn forget_taskbar_state() {
    let _ = std::fs::remove_file(taskbar_state_file());
}

/// At start: the mode to give back later. A file left by a crashed run wins (explorer's current mode is then our own
/// auto-hide); otherwise the current mode is the user's and is written down. Without explorer's taskbar: the default.
unsafe fn remember_taskbar_state() -> usize {
    if let Some(s) = saved_taskbar_state() {
        return s;
    }
    let tb = tray()[0];
    if tb.is_null() {
        return ABS_ALWAYSONTOP as usize;
    }
    let mut ab: APPBARDATA = zeroed();
    ab.cbSize = size_of::<APPBARDATA>() as u32;
    ab.hWnd = tb;
    let s = SHAppBarMessage(ABM_GETSTATE, &mut ab);
    let _ = std::fs::write(taskbar_state_file(), s.to_string());
    s
}

unsafe fn show_taskbar(state: usize) {
    let tb = tray()[0];
    if tb.is_null() {
        // No explorer taskbar (rs-shell): start explorer to bring back the native taskbar (#302).
        let _ = winrust_common::proc::start_shell_explorer();
        return;
    }
    set_state(tb, state);
    for t in tray().into_iter().filter(|t| !t.is_null()) {
        ShowWindow(t, SW_SHOWNA);
    }
}

// explorer re-shows its taskbar on hover / restart; hide it again
unsafe fn hide_taskbar_if_shown() {
    if ours_to_hide().into_iter().any(|t| IsWindowVisible(t) != 0) {
        hide_taskbar();
    }
}

/// Reserves a strip on the bar's screen edge so maximized windows stay clear of it.
unsafe fn place(hwnd: HWND) {
    apply_opacity(hwnd);
    let (cx, cy) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    let mut ab: APPBARDATA = zeroed();
    ab.cbSize = size_of::<APPBARDATA>() as u32;
    ab.hWnd = hwnd;
    // the reserved strip: the bar itself plus the dock's gap under it
    // the dock reserves nothing: maximized windows take the whole screen and the dock slides away over them
    let strip = if dock() || i18n::style::autohide() { 0 } else { bar_h() + dock_gap() };
    if vert() {
        let left = i18n::style::side() == i18n::style::Side::Left;
        ab.uEdge = if left { ABE_LEFT } else { ABE_RIGHT };
        ab.rc = if left { RECT { left: 0, top: 0, right: strip, bottom: cy } } else { RECT { left: cx - strip, top: 0, right: cx, bottom: cy } };
        SHAppBarMessage(ABM_QUERYPOS, &mut ab);
        if left { ab.rc.left = sane_edge(ab.rc.left, cx) } else { ab.rc.right = cx - sane_edge(cx - ab.rc.right, cx) }
        if left { ab.rc.right = ab.rc.left + strip } else { ab.rc.left = ab.rc.right - strip }
    } else if at_top() {
        ab.uEdge = ABE_TOP;
        ab.rc = RECT { left: 0, top: 0, right: cx, bottom: strip };
        SHAppBarMessage(ABM_QUERYPOS, &mut ab);
        ab.rc.top = sane_edge(ab.rc.top, cy);
        ab.rc.bottom = ab.rc.top + strip;
    } else {
        ab.uEdge = ABE_BOTTOM;
        ab.rc = RECT { left: 0, top: cy - strip, right: cx, bottom: cy };
        SHAppBarMessage(ABM_QUERYPOS, &mut ab);
        ab.rc.bottom = cy - sane_edge(cy - ab.rc.bottom, cy);
        ab.rc.top = ab.rc.bottom - strip;
    }
    SHAppBarMessage(ABM_SETPOS, &mut ab);
    // No explorer (rs-shell / rust-explorer): nobody handles appbars, so set the work area ourselves. Without it maximized
    // windows slide under the bar and, covering the whole monitor, count as "fullscreen" and hide the bar.
    // Also with Explorer: it does not always honour the appbar when its own taskbar is hidden (#89).
    let work = if vert() { if ab.uEdge == ABE_LEFT { RECT { left: ab.rc.right, top: 0, right: cx, bottom: cy } } else { RECT { left: 0, top: 0, right: ab.rc.left, bottom: cy } } } else if at_top() { RECT { left: 0, top: ab.rc.bottom, right: cx, bottom: cy } } else { RECT { left: 0, top: 0, right: cx, bottom: ab.rc.top } };
    BAR_WORK.set((work.left, work.top, work.right, work.bottom));
    set_work_area(work);
    let (x, w) = bar_x_w();
    // Hardware DWM rounded corners on Windows 11 for all modern styles; square styles stay flat-edged.
    let corner: i32 = if rounded_bar() { 2 } else { 1 }; // DWMWA_WINDOW_CORNER_PREFERENCE: round / do-not-round
    let dwm = DwmSetWindowAttribute(hwnd, 33, &corner as *const i32 as _, 4) == 0;
    SetWindowRgn(hwnd, if dock() && !dwm { CreateRoundRectRgn(0, 0, w + 1, bar_h() + 1, bar_h(), bar_h()) } else { null_mut() }, 1);
    if vert() {
        SetWindowPos(hwnd, HWND_TOPMOST, bar_x(), 0, bar_h(), cy, SWP_NOACTIVATE | SWP_NOZORDER);
    } else {
        // SWP_NOZORDER: the bar is topmost from its creation on. Raising it again here (this runs on every display change, which
        // a game switching into fullscreen causes) put it over the game and knocked that out of fullscreen, in a loop.
        SetWindowPos(hwnd, HWND_TOPMOST, x, bar_y(), w, bar_h(), SWP_NOACTIVATE | SWP_NOZORDER);
    }
    InvalidateRect(hwnd, null(), 0);
    second::sync();
}

/// How far from its screen edge the bar may sit after ABM_QUERYPOS (room left for other appbars). Explorer sometimes answers
/// with a far-off edge (a stale or huge appbar entry), and the work area then shrank to half the screen (#106): past a
/// quarter of the screen, or off it, the bar goes back to the edge.
fn sane_edge(offset: i32, size: i32) -> i32 {
    if (0..=size / 4).contains(&offset) { offset } else { 0 }
}

unsafe fn set_work_area(mut want: RECT) {
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(MonitorFromRect(&want, MONITOR_DEFAULTTONEAREST), &mut mi);
    let cur = mi.rcWork;
    if (cur.left, cur.top, cur.right, cur.bottom) != (want.left, want.top, want.right, want.bottom) {
        // SPIF_SENDCHANGE waits for every top-level window (took ~3 s, #94): set quietly and post the notice instead
        SystemParametersInfoW(SPI_SETWORKAREA, 0, &mut want as *mut _ as *mut _, 0);
        PostMessageW(HWND_BROADCAST, WM_SETTINGCHANGE, SPI_SETWORKAREA as usize, 0);
        EnumWindows(Some(fit_maximized), &want as *const RECT as isize);
    }
}

/// Explorer and display changes can reset the work area after the bar has already claimed its edge.
unsafe fn work_area_drifted() -> bool {
    let want = BAR_WORK.get();
    if want.0 < 0 { return false; }
    let mut current: RECT = zeroed();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut current as *mut _ as *mut _, 0) != 0
        && (current.left, current.top, current.right, current.bottom) != want
}

/// Explorer can insist on its own work area and answer every correction with another change: maximized windows then
/// resized without end (#312). Three corrections a minute, then Explorer's answer stays until the minute is over.
fn drift_gate((start, n): (u64, u32), now: u64) -> ((u64, u32), bool) {
    if n == 0 || now.saturating_sub(start) > 60_000 { ((now, 1), true) } else { ((start, n.min(3) + 1), n < 3) }
}

unsafe fn may_fix_drift() -> bool {
    thread_local! { static GATE: Cell<(u64, u32)> = const { Cell::new((0, 0)) }; }
    let (next, ok) = drift_gate(GATE.get(), now_ms());
    GATE.set(next);
    ok
}

/// A window that was already maximized keeps its old height when the work area shrinks: trim it (size only, no restore).
unsafe extern "system" fn fit_maximized(h: HWND, lp: isize) -> i32 {
    let want = &*(lp as *const RECT);
    // the work area belongs to one monitor: a window maximized on another one would be cut to a sliver
    if IsWindowVisible(h) == 0 || IsZoomed(h) == 0 || MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) != MonitorFromRect(want, MONITOR_DEFAULTTONEAREST) {
        return 1;
    }
    let mut r: RECT = zeroed();
    GetWindowRect(h, &mut r);
    let f =GetSystemMetrics(SM_CXFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER); // a maximized window overhangs by its border
    let n = RECT { left: r.left.max(want.left - f), top: r.top.max(want.top - f), right: r.right.min(want.right + f), bottom: r.bottom.min(want.bottom + f) };
    if (n.left, n.top, n.right, n.bottom) != (r.left, r.top, r.right, r.bottom) && n.right > n.left && n.bottom > n.top {
        SetWindowPos(h, null_mut(), n.left, n.top, n.right - n.left, n.bottom - n.top, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    fit_normal(h);
    1
}

/// Shrink `n` (a restore rectangle) into `work`, keeping it as large as still fits. Returns true if it changed.
fn clamp_rect(n: &mut RECT, work: RECT) -> bool {
    let maxw = work.right - work.left;
    let maxh = work.bottom - work.top;
    let nw = (n.right - n.left).min(maxw);
    let nh = (n.bottom - n.top).min(maxh);
    let x = n.left.max(work.left).min(work.right - nw);
    let y = n.top.max(work.top).min(work.bottom - nh);
    if (n.left, n.top, n.right, n.bottom) == (x, y, x + nw, y + nh) {
        return false;
    }
    *n = RECT { left: x, top: y, right: x + nw, bottom: y + nh };
    true
}

/// `rcNormalPosition` is in workspace coordinates: shifted by what bars take on the top and left.
fn workspace(work: RECT, monitor: RECT) -> RECT {
    let (dx, dy) = (work.left - monitor.left, work.top - monitor.top);
    RECT { left: work.left - dx, top: work.top - dy, right: work.right - dx, bottom: work.bottom - dy }
}

/// A window maximized while the work area was the whole monitor keeps that size as its restore rectangle, so
/// restoring it later leaves it past the screen edge and under the bar (#268). Clamp a maximized window's normal
/// placement into its monitor's work area; the next restore then lands inside it. Only maximized windows: a
/// borderless fullscreen game or a window spanning monitors is not zoomed and is left alone.
unsafe fn fit_normal(w: HWND) {
    if IsWindowVisible(w) == 0 || IsIconic(w) != 0 || IsZoomed(w) == 0 || IsHungAppWindow(w) != 0 {
        return;
    }
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST), &mut mi) == 0 {
        return;
    }
    let mut wp: WINDOWPLACEMENT = zeroed();
    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
    if GetWindowPlacement(w, &mut wp) == 0 {
        return;
    }
    if clamp_rect(&mut wp.rcNormalPosition, workspace(mi.rcWork, mi.rcMonitor)) {
        wp.showCmd = 8; // SW_SHOWNA: SW_SHOWMAXIMIZED would steal the focus
        wp.flags |= 4; // WPF_ASYNCWINDOWPLACEMENT: a busy app must not stall the bar
        let _ = SetWindowPlacement(w, &wp);
    }
}

/// A window restored from maximized keeps the maximized frame (the monitor plus its invisible resize border), which
/// leaves it past the screen edge and under the bar (#268); being restored, fit_normal no longer sees it. Shrink exactly
/// that shape to the work area: larger than the monitor on both axes but by no more than the border. A window spanning
/// monitors or one genuinely larger is much bigger and left alone.
unsafe fn fit_restored(w: HWND) {
    let framed = GetWindowLongW(w, GWL_STYLE) as u32 & (WS_CAPTION | WS_THICKFRAME) == WS_CAPTION | WS_THICKFRAME;
    if !framed || IsWindowVisible(w) == 0 || IsIconic(w) != 0 || IsZoomed(w) != 0 || IsHungAppWindow(w) != 0 {
        return;
    }
    let mut r: RECT = zeroed();
    if GetWindowRect(w, &mut r) == 0 {
        return;
    }
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST), &mut mi) == 0 {
        return;
    }
    let (ww, wh) = (r.right - r.left, r.bottom - r.top);
    let (mw, mh) = (mi.rcMonitor.right - mi.rcMonitor.left, mi.rcMonitor.bottom - mi.rcMonitor.top);
    if ww < mw + 8 || wh < mh + 8 || ww > mw + 32 || wh > mh + 32 {
        return;
    }
    let work = mi.rcWork;
    SetWindowPos(w, null_mut(), work.left, work.top, work.right - work.left, work.bottom - work.top, SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
}

// ---------- data: windows, pins, tray apps, volume, wifi, battery ----------

thread_local! {
    static EXE_CACHE: RefCell<HashMap<usize, (u32, String)>> = RefCell::new(HashMap::new()); // hwnd -> (pid, exe): refresh runs twice a second
}

unsafe fn exe_of(h: HWND) -> String {
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, &mut pid);
    if let Some(e) = EXE_CACHE.with_borrow(|c| c.get(&(h as usize)).filter(|(p, e)| *p == pid && !e.is_empty()).map(|(_, e)| e.clone())) {
        return e;
    }
    let p = OpenProcess(0x1000, 0, pid); // PROCESS_QUERY_LIMITED_INFORMATION
    if p.is_null() {
        return String::new();
    }
    let (mut b, mut n) = ([0u16; 520], 520u32);
    let ok = QueryFullProcessImageNameW(p, 0, b.as_mut_ptr(), &mut n);
    CloseHandle(p);
    let exe = if ok == 0 { String::new() } else { String::from_utf16_lossy(&b[..n as usize]).to_lowercase() };
    EXE_CACHE.with_borrow_mut(|c| {
        if c.len() > 512 {
            c.clear(); // closed windows never leave on their own
        }
        c.insert(h as usize, (pid, exe.clone()));
    });
    exe
}

unsafe extern "system" fn collect(h: HWND, lp: LPARAM) -> i32 {
    let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
    let mut cloaked = 0u32; // UWP windows that are suspended / on another desktop are visible but cloaked
    DwmGetWindowAttribute(h, 14, &mut cloaked as *mut _ as *mut _, 4);
    let mut cls = [0u16; 32];
    let n = GetClassNameW(h, cls.as_mut_ptr(), 32) as usize;
    let ours = String::from_utf16_lossy(&cls[..n]) == "topbar";
    let skipped = SKIP.with_borrow(|s| s.contains(&h));
    if IsWindowVisible(h) != 0 && GetWindow(h, GW_OWNER).is_null() && cloaked == 0 && !ours && GetWindowTextLengthW(h) > 0 && app_style(ex) && !skipped {
        (*(lp as *mut Vec<HWND>)).push(h);
    }
    1
}

/// Extended styles of a window that gets a button: not a tool window unless it asks for one (WS_EX_APPWINDOW), and never a
/// tool window that cannot be activated: that is an overlay (a full-screen layer of a tray app), even with WS_EX_APPWINDOW.
/// Such apps also call ITaskbarList::DeleteTab (SKIP), but one that did it before the bar started and does not repeat it on
/// TaskbarCreated is only caught here.
fn app_style(ex: u32) -> bool {
    let overlay = ex & WS_EX_TOOLWINDOW != 0 && ex & 0x0800_0000 != 0; // WS_EX_NOACTIVATE
    (ex & WS_EX_TOOLWINDOW == 0 || ex & WS_EX_APPWINDOW != 0) && !overlay
}

/// "%windir%\explorer.exe" -> "C:\Windows\explorer.exe" (unknown variables stay as they are).
/// A Run-box command ("cmd", "%appdata%", "control") as a real path the shell can draw an icon for: environment
/// variables expanded, a bare name looked up on PATH like Win+R does. Anything else comes back as it was.
unsafe fn resolve_cmd(s: &str) -> String {
    use windows_sys::Win32::Storage::FileSystem::SearchPathW;
    let e = expand_env(s);
    if e.contains(['\\', '/', ':']) {
        return e;
    }
    let mut b = [0u16; 520];
    let n = SearchPathW(null(), wide(&e).as_ptr(), wide(".exe").as_ptr(), b.len() as u32, b.as_mut_ptr(), null_mut()) as usize;
    if n > 0 && n < b.len() { String::from_utf16_lossy(&b[..n]) } else { e }
}

fn expand_env(s: &str) -> String {
    let parts: Vec<&str> = s.split('%').collect();
    let mut out = String::new();
    for (i, p) in parts.iter().enumerate() {
        match std::env::var(p) {
            // odd pieces sit between two '%': a variable name
            Ok(v) if i % 2 == 1 && i + 1 < parts.len() => out.push_str(&v),
            _ if i % 2 == 1 && i + 1 < parts.len() => out.push_str(&format!("%{p}%")),
            _ if i % 2 == 1 => out.push_str(&format!("%{p}")), // a lone '%' with nothing to close it
            _ => out.push_str(p),
        }
    }
    out
}

/// Target exe of a shortcut (lower-case), "" if it has none (e.g. Store apps).
unsafe fn lnk_target(lnk: &[u16]) -> String {
    (|| -> Option<String> {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        sl.cast::<IPersistFile>().ok()?.Load(PCWSTR(lnk.as_ptr()), STGM(0)).ok()?;
        let mut b = [0u16; 520];
        sl.GetPath(&mut b, null_mut(), 0).ok()?;
        let path = String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0)?]);
        if !path.is_empty() {
            return Some(path.to_lowercase());
        }
        // shell links without a file target (the File Explorer pin) usually take their icon from the app's exe:
        // "%windir%\explorer.exe,0" -> match the app's windows by that exe
        let mut idx = 0;
        sl.GetIconLocation(&mut b, &mut idx).ok()?;
        let icon = String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0)?]);
        let icon = expand_env(&icon).to_lowercase();
        icon.ends_with(".exe").then_some(icon)
    })()
    .unwrap_or_default()
}

/// Like `lnk_icon`, but takes an explicit pixel size (safe from background threads) and only resolves `lnk_target`
/// via COM if `item_icon` returns null.
unsafe fn lnk_icon_at(lnk: &[u16], px: i32) -> HICON {
    let ic = item_icon(&resolve_cmd(&wstr_of(lnk)), px);
    if !ic.is_null() {
        return ic;
    }
    let target = lnk_target(lnk);
    let mut icon: HICON = null_mut();
    if !target.is_empty() {
        ExtractIconExW(wide(&target).as_ptr(), 0, null_mut(), &mut icon, 1);
    }
    if icon.is_null() {
        let mut sfi: SHFILEINFOW = zeroed();
        SHGetFileInfoW(lnk.as_ptr(), 0, &mut sfi, size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_SMALLICON);
        icon = sfi.hIcon;
    }
    icon
}

/// The target's own icon: SHGetFileInfo on the .lnk adds the shortcut arrow, so that is only the fallback.
unsafe fn lnk_icon(lnk: &[u16], target: &str) -> HICON {
    let ic = msix_exe_icon(target);
    if !ic.is_null() {
        return ic;
    }
    let ic = item_icon(&resolve_cmd(&wstr_of(lnk)), icon_px());
    if !ic.is_null() {
        return ic;
    }
    let mut icon: HICON = null_mut();
    if !target.is_empty() {
        ExtractIconExW(wide(target).as_ptr(), 0, null_mut(), &mut icon, 1);
    }
    if icon.is_null() {
        let mut sfi: SHFILEINFOW = zeroed();
        SHGetFileInfoW(lnk.as_ptr(), 0, &mut sfi, size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_SMALLICON);
        icon = sfi.hIcon;
    }
    icon
}

/// Icon of a Store (MSIX) app's exe, from its app id: the exe itself (WhatsApp.Root.exe) may embed none and the shell then
/// gives a blank one. Null if `exe` is not inside a package folder or no app id matches.
unsafe fn msix_exe_icon(exe: &str) -> HICON {
    let Some((family, _)) = msix_family(exe) else { return null_mut() };
    let prefix = format!("{family}!");
    let Some(id) = fly::apps_folder().into_iter().map(|a| a.1).find(|id| id.to_lowercase().starts_with(&prefix)) else { return null_mut() };
    item_icon(&format!(r"shell:AppsFolder\{id}"), icon_px())
}

/// Size app icons are drawn at. Icons are loaded at exactly this size:
/// a 32 px icon stretched by DrawIconEx comes out jagged.
fn icon_px() -> i32 {
    match opt(Opt::AppIconPx) {
        // follows the bar size the way Explorer's does: 16 / 24 / 32 px (and 16 px for 28 px compact)
        0 => icon_sc([16, 24, 32, 16][i18n::style::bar_size() as usize % 4]),
        px => sc(app_icon_px(px)),
    }
}

/// The app-icon sizes the settings offer, logical px; anything else in the file reads as the nearest one.
pub(crate) const APP_ICON_SIZES: [u32; 5] = [16, 20, 24, 28, 32];
fn app_icon_px(v: u32) -> i32 {
    APP_ICON_SIZES.iter().copied().min_by_key(|&s| s.abs_diff(v)).unwrap_or(24) as i32
}

/// The largest icon a labeled button ("never combine") draws: 20 px unless the user chose an app icon size.
fn labeled_icon_cap() -> i32 {
    if opt(Opt::AppIconPx) == 0 { sc(20) } else { icon_px() }
}

/// Icon of a file, shortcut (its target's icon, no arrow) or shell item ("shell:AppsFolder\<app id>") rendered by the
/// shell at exactly `px` pixels, the way Explorer gets its icons. Null if the shell has none.
unsafe fn item_icon(path: &str, px: i32) -> HICON {
    use windows::Win32::{
        Foundation::SIZE,
        UI::Shell::{IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY},
    };
    let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide(path).as_ptr()), None) else { return null_mut() };
    let Ok(f) = item.cast::<IShellItemImageFactory>() else { return null_mut() };
    let Ok(bmp) = f.GetImage(SIZE { cx: px, cy: px }, SIIGBF_ICONONLY) else { return null_mut() };
    let color = bmp.0 as HBITMAP;
    let mask = CreateBitmap(px, px, 1, 1, null()); // ignored: the 32-bit colour bitmap carries the alpha
    let mut ii = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
    let ic = CreateIconIndirect(&mut ii);
    DeleteObject(mask);
    DeleteObject(color);
    ic
}

thread_local! {
    static EXE_ICONS: RefCell<HashMap<String, HICON>> = RefCell::new(HashMap::new()); // crisp icons of running apps, by exe
}

/// Recreate cached app icons after the size changes so they remain crisp.
unsafe fn reload_icons() {
    PINS.with_borrow_mut(|pins| {
        for pin in pins.iter_mut() {
            let icon = lnk_icon(&pin.lnk, &pin.target);
            if !pin.icon.is_null() { DestroyIcon(pin.icon); }
            pin.icon = icon;
        }
    });
    EXE_ICONS.with_borrow_mut(|icons| {
        for icon in icons.values() {
            if !icon.is_null() { DestroyIcon(*icon); }
        }
        icons.clear();
    });
    fly::clear_icons();
    refresh_buttons();
}

/// Icon of a running window for its bar button: its exe's icon at the exact size (cached), else what the window reports.
/// Apps run by a generic host (Store apps in ApplicationFrameHost, Java games in javaw, scripts in python...) would all
/// get the host's icon: those keep the window's own icon.
unsafe fn win_icon(w: HWND) -> HICON {
    let exe = exe_of(w);
    let own = |w| {
        let i = icon_of(w);
        if i.is_null() { LoadIconW(null_mut(), IDI_APPLICATION) } else { i } // never a blank button (#91)
    };
    if exe.is_empty() || is_host(&exe) {
        // a Store app lives in ApplicationFrameHost: the shell draws the icon of the app id of the frame's CoreWindow
        if exe.ends_with("applicationframehost.exe") {
            let ic = store_icon(w);
            if !ic.is_null() {
                return ic;
            }
        }
        return own(w);
    }
    let ic = EXE_ICONS.with_borrow_mut(|m| *m.entry(exe.clone()).or_insert_with(|| {
        let ic = msix_exe_icon(&exe);
        if ic.is_null() { item_icon(&exe, icon_px()) } else { ic }
    }));
    if ic.is_null() { own(w) } else { ic }
}

fn is_host(exe: &str) -> bool {
    const HOSTS: [&str; 8] = ["applicationframehost.exe", "javaw.exe", "java.exe", "pythonw.exe", "python.exe", "mmc.exe", "rundll32.exe", "dllhost.exe"];
    HOSTS.iter().any(|h| exe.rsplit('\\').next() == Some(*h))
}

/// Icon of the Store app behind an ApplicationFrameHost window (cached by app id), null if it cannot be found.
unsafe fn store_icon(frame: HWND) -> HICON {
    use windows_sys::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
    let core = FindWindowExW(frame, null_mut(), wide("Windows.UI.Core.CoreWindow").as_ptr(), null());
    if core.is_null() {
        return null_mut();
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(core, &mut pid);
    let p = OpenProcess(windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if p.is_null() {
        return null_mut();
    }
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    let ok = GetApplicationUserModelId(p, &mut len, buf.as_mut_ptr()) == 0;
    CloseHandle(p);
    if !ok {
        return null_mut();
    }
    let id = format!(r"shell:AppsFolder\{}", wstr_of(&buf));
    EXE_ICONS.with_borrow_mut(|m| *m.entry(id.clone()).or_insert_with(|| item_icon(&id, icon_px())))
}

/// "c:\program files\windowsapps\claude_5.1.0.0_x64__pzs8\app\claude.exe" -> ("claude_pzs8", "app\claude.exe"):
/// the package family (name + publisher id, the same across versions) and the path inside the package folder.
fn msix_family(target: &str) -> Option<(String, String)> {
    let l = target.to_lowercase();
    let (_, tail) = l.split_once(r"\windowsapps\")?;
    let (folder, rest) = tail.split_once('\\')?;
    let parts: Vec<&str> = folder.split('_').collect(); // name_version_arch_resourceid_publisherid
    (parts.len() == 5).then(|| (format!("{}_{}", parts[0], parts[4]), rest.to_string()))
}

/// A pin of a Store (MSIX) app points into its versioned package folder, which is gone after every app update
/// ("Windows cannot find ...\Claude_5.11492.5.0_x64__...\claude.exe"). Re-points the .lnk to the installed version.
/// Returns the new target (lower-case), None if the target exists or is not in a package.
unsafe fn fix_msix_pin(lnk: &[u16], target: &str) -> Option<String> {
    use windows_sys::Win32::Storage::Packaging::Appx::{GetPackagePathByFullName, GetPackagesByPackageFamily};
    if target.is_empty() || std::path::Path::new(target).exists() {
        return None;
    }
    let (family, rest) = msix_family(target)?;
    let fam = wide(&family);
    let (mut count, mut len) = (0u32, 0u32);
    GetPackagesByPackageFamily(fam.as_ptr(), &mut count, null_mut(), &mut len, null_mut()); // sizes only
    if count == 0 {
        return None; // the app was uninstalled
    }
    let (mut names, mut buf) = (vec![null_mut::<u16>(); count as usize], vec![0u16; len as usize]);
    if GetPackagesByPackageFamily(fam.as_ptr(), &mut count, names.as_mut_ptr(), &mut len, buf.as_mut_ptr()) != 0 {
        return None;
    }
    let mut path = [0u16; 520];
    let mut plen = path.len() as u32;
    if GetPackagePathByFullName(names[0], &mut plen, path.as_mut_ptr()) != 0 {
        return None;
    }
    let new = std::path::Path::new(&wstr_of(&path)).join(&rest);
    if !new.exists() {
        return None;
    }
    let new = new.to_string_lossy().to_lowercase();
    let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
    let pf = sl.cast::<IPersistFile>().ok()?;
    pf.Load(PCWSTR(lnk.as_ptr()), STGM(0)).ok()?;
    sl.SetPath(PCWSTR(wide(&new).as_ptr())).ok()?;
    pf.Save(PCWSTR(lnk.as_ptr()), true).ok()?;
    Some(new)
}

fn pin_order_file() -> PathBuf {
    appdata_file("topbar-pin-order.txt")
}

/// The pins' current order, as the .lnk file names, one per line.
unsafe fn save_pin_order() {
    let text: String = PINS.with_borrow(|p| p.iter().map(|x| format!("{}
", std::path::Path::new(&wstr_of(&x.lnk)).file_name().unwrap_or_default().to_string_lossy())).collect());
    let _ = std::fs::write(pin_order_file(), text);
}

/// What makes two pins the same app: the target exe and its arguments, or the app id of a Store app (no file target).
/// ("", "") when neither is known.
unsafe fn pin_key(lnk: &[u16]) -> (String, String) {
    let target = lnk_target(lnk);
    if !target.is_empty() {
        return (target, lnk_args(lnk).to_lowercase());
    }
    let id = lnk_aumid(lnk).to_lowercase();
    (if id.is_empty() { id } else { format!("aumid:{id}") }, String::new())
}

/// The AppUserModelID a shortcut carries (Store and web app pins), "" if none.
unsafe fn lnk_aumid(lnk: &[u16]) -> String {
    use windows::{core::GUID, Win32::{Foundation::PROPERTYKEY, System::Com::{CoTaskMemFree, StructuredStorage::PropVariantToStringAlloc}, UI::Shell::PropertiesSystem::IPropertyStore}};
    (|| -> Option<String> {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        sl.cast::<IPersistFile>().ok()?.Load(PCWSTR(lnk.as_ptr()), STGM(0)).ok()?;
        let ps: IPropertyStore = sl.cast().ok()?;
        let key = PROPERTYKEY { fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3), pid: 5 }; // PKEY_AppUserModel_ID
        let v = ps.GetValue(&key).ok()?;
        let p = PropVariantToStringAlloc(&v).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    })()
    .unwrap_or_default()
}

/// The AppUserModelID a window carries (Store apps, installed web apps), "" if none.
unsafe fn win_aumid(h: HWND) -> String {
    use windows::{core::GUID, Win32::{Foundation::{HWND as WHWND, PROPERTYKEY}, System::Com::{CoTaskMemFree, StructuredStorage::PropVariantToStringAlloc}, UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow}}};
    (|| -> Option<String> {
        let ps: IPropertyStore = SHGetPropertyStoreForWindow(WHWND(h)).ok()?;
        let key = PROPERTYKEY { fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3), pid: 5 }; // PKEY_AppUserModel_ID
        let p = PropVariantToStringAlloc(&ps.GetValue(&key).ok()?).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    })()
    .unwrap_or_default()
    .to_lowercase()
}

/// Taskbar pins the user removed from our bar: Windows still lists them in `FavoritesResolve`, they must not come back.
fn unpinned_file() -> PathBuf {
    appdata_file(r"topbar-taskband\unpinned.txt")
}

fn key_line(k: &(String, String)) -> String {
    format!("{}|{}", k.0, k.1)
}

/// Windows keeps every taskbar pin, in order, as serialized shortcuts in `Taskband\FavoritesResolve` (also those with no
/// .lnk in the TaskBar folder: Steam, Chrome app shortcuts, #93). Each one is written out as a .lnk of our own, named by
/// target and arguments so the name stays the same between runs. Returns (key = target + args, file) in the taskbar's order.
unsafe fn taskband_links() -> Vec<((String, String), PathBuf)> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW};
    let mut n = 0u32;
    let (key, val) = (wide(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Taskband"), wide("FavoritesResolve"));
    if RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), val.as_ptr(), RRF_RT_REG_BINARY, null_mut(), null_mut(), &mut n) != 0 || n == 0 {
        return vec![];
    }
    let mut blob = vec![0u8; n as usize];
    if RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), val.as_ptr(), RRF_RT_REG_BINARY, null_mut(), blob.as_mut_ptr().cast(), &mut n) != 0 {
        return vec![];
    }
    // every entry starts with the ShellLink header (size 0x4C + the shell link CLSID)
    const HEAD: [u8; 20] = [0x4C, 0, 0, 0, 0x01, 0x14, 0x02, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46];
    let starts: Vec<usize> = (0..blob.len().saturating_sub(HEAD.len())).filter(|&i| blob[i..i + HEAD.len()] == HEAD).collect();
    let dir = appdata_file("topbar-taskband");
    let _ = std::fs::create_dir_all(&dir);
    // copies from an earlier run: a pin removed in Windows since must not linger
    std::fs::read_dir(&dir).into_iter().flatten().flatten().filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk"))).for_each(|e| {
        let _ = std::fs::remove_file(e.path());
    });
    let tmp = dir.join("tmp.lnk");
    let gone: Vec<String> = std::fs::read_to_string(unpinned_file()).unwrap_or_default().lines().map(str::to_string).collect();
    let mut out = vec![];
    for (k, &a) in starts.iter().enumerate() {
        let b = starts.get(k + 1).copied().unwrap_or(blob.len());
        if std::fs::write(&tmp, &blob[a..b]).is_err() {
            continue;
        }
        let key = pin_key(&wide(&tmp.to_string_lossy()));
        if key.0.is_empty() || gone.contains(&key_line(&key)) {
            continue;
        }
        // most entries point at a .lnk (the pin's own in the TaskBar folder, or one in ImplicitAppShortcuts for a browser
        // profile): that file is the pin; one whose file is gone (File Explorer replaced by rust-explorer) is no pin at all.
        // The unpinned list holds the resolved key (unpin() reads it from that same file), so it is checked after resolving.
        if key.0.ends_with(".lnk") {
            let real = PathBuf::from(&key.0);
            // Windows still lists this pin but its file is gone (deleted by hand or a cleaner): bring back our last copy
            if !real.is_file() {
                if let Some(bk) = real.file_name().map(|n| appdata_file(r"topbar-taskband\backup").join(n)).filter(|b| b.is_file()) {
                    let _ = std::fs::copy(bk, &real);
                }
            }
            let rk = pin_key(&wide(&real.to_string_lossy()));
            if real.is_file() && !rk.0.is_empty() && !gone.contains(&key_line(&rk)) {
                out.push((rk, real));
            }
            continue;
        }
        // a readable, stable file name: the exe's name (or the app id's) plus a hash of the whole key
        let base = key.0.strip_prefix("aumid:").unwrap_or_else(|| std::path::Path::new(&key.0).file_stem().and_then(|s| s.to_str()).unwrap_or(""));
        let stem: String = base.chars().map(|c| if c.is_alphanumeric() || "._-".contains(c) { c } else { '_' }).take(40).collect();
        let h = key_line(&key).bytes().fold(5381u32, |h, c| h.wrapping_mul(33) ^ c as u32);
        let file = dir.join(format!("{stem}-{h:08x}.lnk"));
        if std::fs::copy(&tmp, &file).is_ok() {
            out.push((key, file));
        }
    }
    let _ = std::fs::remove_file(tmp);
    out
}

/// Pinned apps (the .lnk files Windows keeps for the taskbar) with their icons and target exe.
unsafe fn load_pins() {
    let Some(appdata) = std::env::var_os("APPDATA") else { return };
    let replacement = i18n::replacement_file_manager();
    file_manager::INSTALLED.set(replacement.clone());
    PINS.with_borrow_mut(|pins| pins.drain(..).for_each(|p| { DestroyIcon(p.icon); }));
    let dir = PathBuf::from(appdata).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar");
    let mut files: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk"))).collect();
    files.sort();
    // keep a copy of every pin shortcut, for taskband_links() to restore from (copies of pins removed in Windows are harmless: only a pin Windows still lists is restored)
    let bk = appdata_file(r"topbar-taskband\backup");
    let _ = std::fs::create_dir_all(&bk);
    for f in &files {
        if let Some(n) = f.file_name() {
            let _ = std::fs::copy(f, bk.join(n));
        }
    }
    files.sort_by_key(|f| std::cmp::Reverse(lnk_uses(f))); // most used first (stable: ties stay alphabetical)
    // the Windows taskbar's own order (#90) and the pins that have no file in the folder (#93)
    let fav = taskband_links();
    let key_of = |f: &PathBuf| pin_key(&wide(&f.to_string_lossy()));
    let mut keys: Vec<_> = files.iter().map(key_of).collect();
    for (k, f) in &fav {
        if !keys.contains(k) {
            keys.push(k.clone());
            files.push(f.clone());
        }
    }
    let at: HashMap<PathBuf, usize> = files.iter().cloned().zip(&keys).map(|(f, k)| (f, fav.iter().position(|(fk, _)| fk == k).unwrap_or(usize::MAX))).collect();
    files.sort_by_key(|f| at[f]); // stable: pins the taskbar does not list keep the most-used order, after the listed ones
    // an order the user set (Move left / right) wins; pins not in it keep the order above, after the listed ones
    let order: Vec<String> = std::fs::read_to_string(pin_order_file()).unwrap_or_default().lines().map(|l| l.to_lowercase()).collect();
    files.sort_by_key(|f| order.iter().position(|n| *n == f.file_name().unwrap_or_default().to_string_lossy().to_lowercase()).unwrap_or(usize::MAX));
    let suppressed = std::fs::read_to_string(unpinned_file()).unwrap_or_default().lines().any(|s| s == file_manager::UNPINNED);
    PINS.set(load_pin_files(files, replacement.as_deref(), suppressed));
    // topbar-taskband\pins.log: one line per pin, problems marked, so a blank icon or a dead pin shows up without looking at the bar
    let log: String = PINS.with_borrow(|p| p.iter().map(|x| format!("{}{} | {} {}\n", if x.icon.is_null() { "NO-ICON " } else { "" }, if !x.target.is_empty() && !std::path::Path::new(&x.target).exists() { "MISSING-TARGET" } else { "ok" }, x.target, x.args)).collect());
    let _ = std::fs::write(appdata_file(r"topbar-taskband\pins.log"), log);
    // once: a File Explorer pin for a new install, unless the user's original pin already fills that slot
    let marker = appdata_file("topbar-explorer-pin.txt");
    if let Some(rx) = i18n::file_manager().filter(|_| !marker.exists()) {
        if !suppressed && !PINS.with_borrow(|pins| pins.iter().any(|p| p.file_manager)) {
            pin_exe(&rx.to_string_lossy(), "");
        }
        let _ = std::fs::write(marker, "1");
    }
}

unsafe fn load_pin_files(files: Vec<PathBuf>, replacement: Option<&std::path::Path>, mut manager_seen: bool) -> Vec<Pin> {
    let mut pins = Vec::new();
    for f in files {
        let lnk = wide(&f.to_string_lossy());
        let target = lnk_target(&lnk);
        let args = lnk_args(&lnk);
        let aumid = lnk_aumid(&lnk).to_lowercase();
        if let Some(rx) = replacement.filter(|rx| file_manager::is_alias(Some(&lnk), &target, &args, &aumid, rx)) {
            if !manager_seen {
                let target = rx.to_string_lossy().into_owned();
                let icon = lnk_icon(&wide(&target), &target);
                pins.push(Pin { lnk, target: target.to_lowercase(), args, aumid, icon, file_manager: true });
                manager_seen = true;
            }
        } else {
            let target = fix_msix_pin(&lnk, &target).unwrap_or(target);
            let icon = lnk_icon(&lnk, &target);
            pins.push(Pin { lnk, target, args, aumid, icon, file_manager: false });
        }
    }
    pins
}

/// The exe the File Explorer pin stands for (lower-case): its icon location, "%windir%\explorer.exe".
fn file_explorer_exe() -> String {
    expand_env(r"%windir%\explorer.exe").to_lowercase()
}

/// Keep the original pin matching for standalone installs that do not replace the Windows shell.
fn as_pinned_exe(exe: &str, explorer: &str, explorer_pinned: bool) -> String {
    if explorer_pinned && exe.ends_with(r"\rust-explorer\rust-explorer.exe") { explorer.to_string() } else { exe.to_string() }
}

/// `...\app-1.0.9001\discord.exe` without the version folder: Squirrel apps (Discord, Slack...) move on every update.
fn unversioned(exe: &str) -> String {
    exe.split('\\').filter(|p| !p.strip_prefix("app-").is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit()))).collect::<Vec<_>>().join(r"\")
}

/// A window of `exe` (with AppUserModelID `id`) belongs to a pin of another exe (#198): the same AppUserModelID, a pin of
/// Squirrel's launcher (`Update.exe --processStart App.exe`) or of an older version folder. All lower-case but `args`.
fn pin_of_other_exe(target: &str, args: &str, aumid: &str, exe: &str, id: &str) -> bool {
    if !aumid.is_empty() && aumid == id {
        return true;
    }
    let args = args.to_lowercase();
    if let (Some(dir), Some(at)) = (target.strip_suffix(r"\update.exe"), args.find("--processstart")) {
        let name = args[at + "--processstart".len()..].trim_start_matches(['=', ' ', '"']).split(['"', ' ']).next().unwrap_or("");
        return !name.is_empty() && exe.strip_prefix(dir).is_some_and(|r| r.starts_with('\\') && r.rsplit('\\').next() == Some(name));
    }
    !exe.is_empty() && unversioned(target) == unversioned(exe)
}

thread_local! {
    static PRIMARY_N: Cell<usize> = const { Cell::new(usize::MAX) };
}

pub(crate) fn refresh_buttons() {
    if file_manager::replacement() != i18n::replacement_file_manager() {
        unsafe { load_pins(); }
    }
    let mut wins: Vec<HWND> = Vec::new();
    unsafe { EnumWindows(Some(collect), &mut wins as *mut _ as LPARAM) };
    BTNS.set(build_buttons(wins));
}

fn build_buttons(wins: Vec<HWND>) -> Vec<Btn> {
    let split = uncombine();
    let ordered = if split {
        ORDER.with_borrow_mut(|o| {
            o.retain(|w| wins.contains(w));
            for &w in &wins {
                if !o.contains(&w) {
                    o.push(w);
                }
            }
            o.clone()
        })
    } else {
        wins
    };
    let mut btns = vec![Btn { pin: None, wins: vec![], icon: null_mut(), mon: 0, title: String::new() }];
    PINS.with_borrow(|pins| btns.extend((0..pins.len()).map(|i| Btn { pin: Some(i), wins: vec![], icon: null_mut(), mon: 0, title: String::new() })));
    let active = file_manager::replacement().is_some();
    let manager = PINS.with_borrow(|p| p.iter().position(|p| p.file_manager));
    let mut loose: Vec<HWND> = Vec::new();
    let mut anchors: Vec<(DragButton, DragButton)> = Vec::new();
    let explorer = file_explorer_exe();
    let explorer_pinned = !active && PINS.with_borrow(|p| p.iter().any(|p| p.target == explorer));
    for w in ordered {
        let exe = unsafe { exe_of(w) };
        if active && unsafe { file_manager::window(w, &exe) } {
            if let Some(i) = manager { btns[1 + i].wins.push(w); } else { loose.push(w); }
            continue;
        }
        let exe = as_pinned_exe(&exe, &explorer, explorer_pinned);
        // pins of one exe (two browser profiles, #132) tell their windows apart by AppUserModelID; a pin or window without one
        // takes any window of its exe
        let pin = PINS.with_borrow(|p| {
            let mine: Vec<usize> = (0..p.len()).filter(|&i| !p[i].file_manager && !p[i].target.is_empty() && p[i].target == exe).collect();
            let id = unsafe { win_meta(w).0 };
            if mine.is_empty() {
                return (0..p.len()).find(|&i| !p[i].file_manager && pin_of_other_exe(&p[i].target, &p[i].args, &p[i].aumid, &exe, &id));
            }
            mine.iter().copied().find(|&i| !id.is_empty() && p[i].aumid == id).or_else(|| mine.iter().copied().find(|&i| id.is_empty() || p[i].aumid.is_empty()))
        });
        match pin {
            Some(i) if !split || btns[1 + i].wins.is_empty() => {
                btns[1 + i].wins.push(w);
                if split {
                    btns[1 + i].title = unsafe { win_title(w) };
                }
            }
            Some(i) => {
                let meta_icon = unsafe { win_meta(w).1 };
                let pin_icon = PINS.with_borrow(|p| p.get(i).map_or(null_mut(), |x| x.icon));
                let icon = if meta_icon.is_null() { pin_icon } else { meta_icon };
                btns.push(Btn { pin: None, wins: vec![w], icon, mon: 0, title: unsafe { win_title(w) } });
                PINS.with_borrow(|p| {
                    if let Some(p) = p.get(i) {
                        anchors.push((DragButton::Window(w as isize), DragButton::Pin(p.lnk.clone())));
                    }
                });
            }
            None => loose.push(w),
        }
    }
    if split {
        for w in loose {
            btns.push(Btn { pin: None, wins: vec![w], icon: unsafe { win_meta(w).1 }, mon: 0, title: unsafe { win_title(w) } });
        }
    } else {
        // EnumWindows lists by z-order, so clicking a window would jump its button to the front: keep the order they first appeared in
        let mut keys: Vec<String> = vec![String::new(); btns.len()]; // keys[i] belongs to btns[i]; "" matches nothing
        ORDER.with_borrow_mut(|o| {
            o.retain(|w| loose.contains(w));
            o.extend(loose.iter().filter(|w| !o.contains(w)).copied().collect::<Vec<_>>());
            for &w in o.iter() {
                // windows of one app share a button (a click then offers the list); generic hosts (Store apps, java...) stay apart (#90)
                // the window's own AppUserModelID is part of the key: a web app installed from Brave runs as brave.exe too (#118, #117)
                let exe = unsafe { exe_of(w) };
                let key = if active && unsafe { file_manager::window(w, &exe) } { file_manager::UNPINNED.to_string() }
                    else { format!("{exe}|{}", unsafe { win_meta(w).0 }) };
                let same = (!exe.is_empty() && !is_host(&exe)).then(|| keys.iter().position(|k| *k == key)).flatten();
                match same {
                    Some(i) => btns[i].wins.push(w),
                    None => {
                        btns.push(Btn { pin: None, wins: vec![w], icon: unsafe { win_meta(w).1 }, mon: 0, title: String::new() });
                        keys.push(key);
                    }
                }
            }
        });
    }
    let keys: Vec<DragButton> = btns.iter().skip(1).filter_map(key_for_button).collect();
    BUTTON_ORDER.with_borrow_mut(|order| {
        order.retain(|key| keys.contains(key));
        for key in &keys {
            if !order.contains(key) {
                if let Some((_, anchor)) = anchors.iter().find(|(k, _)| k == key) {
                    if let Some(pos) = order.iter().position(|x| x == anchor) {
                        let mut ins = pos + 1;
                        while order.get(ins).is_some_and(|k| anchors.iter().any(|(ak, aa)| ak == k && aa == anchor)) {
                            ins += 1;
                        }
                        order.insert(ins, key.clone());
                        continue;
                    }
                }
                order.push(key.clone());
            }
        }
        btns[1..].sort_by_key(|b| key_for_button(b).and_then(|key| order.iter().position(|x| *x == key)).unwrap_or(usize::MAX));
    });
    let mut primary = btns.len();
    if opt(Opt::OwnMonitor) != 0 && second::enabled() {
        let of = |w: HWND| unsafe { MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST) } as isize;
        let main = unsafe { MonitorFromWindow(BAR.load(Relaxed) as HWND, MONITOR_DEFAULTTOPRIMARY) } as isize;
        (btns, primary) = by_monitor(btns, main, of);
    }
    PRIMARY_N.set(primary);
    btns
}

/// One entry per button and monitor, so every index-based click, menu and preview sees only that bar's windows (#350).
/// The primary bar's entries come first (their number is returned); Start and pins stay on it even without windows.
fn by_monitor(btns: Vec<Btn>, main: isize, of: impl Fn(HWND) -> isize) -> (Vec<Btn>, usize) {
    let mut others: Vec<isize> = btns.iter().flat_map(|b| &b.wins).map(|&w| of(w)).filter(|&m| m != main).collect();
    others.sort();
    others.dedup();
    let (mut out, mut primary) = (Vec::new(), 0);
    for m in std::iter::once(main).chain(others) {
        for (i, b) in btns.iter().enumerate() {
            let wins: Vec<HWND> = b.wins.iter().copied().filter(|&w| of(w) == m).collect();
            // secondary bars draw Start and idle pins from the primary entries
            if !wins.is_empty() || (m == main && (i == 0 || b.pin.is_some())) {
                out.push(Btn { pin: b.pin, wins, icon: b.icon, mon: if m == main { 0 } else { m }, title: b.title.clone() });
            }
        }
        if m == main {
            primary = out.len();
        }
    }
    (out, primary)
}

/// How many of BTNS the primary bar shows.
fn primary_n() -> usize {
    PRIMARY_N.get().min(BTNS.with_borrow(|b| b.len()))
}

thread_local! {
    // hwnd -> (pid, when read, AppUserModelID, icon): the AUMID is a COM call and a host app's icon up to two 40 ms
    // WM_GETICON round trips, too much for every refresh; re-read after META_TTL (apps set both shortly after start)
    static META: RefCell<HashMap<usize, (u32, u64, String, HICON)>> = RefCell::new(HashMap::new());
}
const META_TTL: u64 = 4000;

unsafe fn win_meta(w: HWND) -> (String, HICON) {
    let mut pid = 0u32;
    GetWindowThreadProcessId(w, &mut pid);
    let now = now_ms();
    if let Some(v) = META.with_borrow(|m| m.get(&(w as usize)).filter(|e| e.0 == pid && now.saturating_sub(e.1) < META_TTL).map(|e| (e.2.clone(), e.3))) {
        return v;
    }
    let v = (win_aumid(w), win_icon(w));
    META.with_borrow_mut(|m| {
        if m.len() > 512 {
            m.clear(); // closed windows never leave on their own
        }
        m.insert(w as usize, (pid, now, v.0.clone(), v.1));
    });
    v
}

/// A minimized window that Windows left as a caption stub on the desktop (it sits at the bottom left with its restore /
/// maximize / close buttons) goes off screen, as explorer's taskbar would have done. Restoring it is unaffected.
unsafe fn hide_stub(w: HWND) {
    let mut r: RECT = zeroed();
    if IsHungAppWindow(w) == 0 && IsIconic(w) != 0 && GetWindowRect(w, &mut r) != 0 && r.left > -30000 {
        SetWindowPos(w, null_mut(), -32000, -32000, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
}

fn refresh() {
    refresh_windows();
    refresh_status();
}

/// The buttons: on window events (win_event) and every few seconds as a safety net.
fn refresh_windows() {
    refresh_buttons();
    BTNS.with_borrow(|b| b.iter().flat_map(|b| &b.wins).for_each(|&w| unsafe { hide_stub(w); fit_normal(w); fit_restored(w) }));
}

/// Everything polled once a second: battery, volume, wifi, explorer, dead tray icons.
fn refresh_status() {
    let n = TICK.get();
    TICK.set(n + 1);
    rem::check(); // a reminder that fell due pops up
    unsafe {
        let mut p: SYSTEM_POWER_STATUS = zeroed();
        let ok = GetSystemPowerStatus(&mut p) != 0 && p.BatteryFlag & 128 == 0 && p.BatteryLifePercent <= 100;
        let was_eco = on_battery_eco();
        BAT.set(if ok { (p.BatteryLifePercent as i32, p.ACLineStatus == 1) } else { (-1, false) });
        if was_eco != on_battery_eco() && BAR.load(Relaxed) != 0 {
            relook(false);
            island::update();
        }
        read_volume();
        let up = !find_other("Shell_TrayWnd").is_null();
        // asked again only for a new shell window: it walks the process list
        thread_local!(static SHELL: Cell<usize> = const { Cell::new(usize::MAX) });
        let shell = GetShellWindow() as usize;
        if SHELL.replace(shell) != shell {
            SHELL_EXPLORER.store(winrust_common::settings::explorer_shell(), Relaxed);
        }
        if EXPLORER_UP.swap(up, Relaxed) && !up {
            place(BAR.load(Relaxed) as HWND); // Explorer (started for Settings) is gone and took the reserved strip with it
            // icons that apps put into Explorer's (hidden) tray went with it: ask every app to register again, now with us.
            // The empty-tray check below misses this when some icons already reached the bar.
            announce();
        }
        if !up && n % 4 == 1 && opt(Opt::NoToasts) == 0 {
            notif::poll(); // Dynamic Island uses event-driven WAL watcher (0% idle CPU); WinRT poll only without Explorer
        }
        // no icons yet (apps started before us, or explorer restarted): ask them to register again. Every 4 s for the first
        // minute, then once a minute: a PC with no tray apps at all should not wake every window in the session forever
        let ask = if n < 60 { n % 4 == 2 } else { n % 60 == 2 };
        if ask && TAPPS.with_borrow(|t| t.is_empty()) {
            announce();
        }
        if n % 3 == 0 {
            read_wifi();
        }
    }
    unsafe {
        // icons of apps that died without NIM_DELETE
        TAPPS.with_borrow_mut(|t| {
            t.retain(|x| {
                let alive = IsWindow(x.hwnd) != 0;
                if !alive {
                    DestroyIcon(x.icon);
                }
                alive
            })
        });
        // explorer re-raises its own Shell_TrayWnd now and then; ours must stay in front so apps keep finding it first
        SetWindowPos(HOST.get(), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

// ---------- layout / hit-testing ----------

// ---------- Restart and Shut down on the bar (#173): one pill between the system group and the clock ----------

fn power_off_marker() -> PathBuf {
    appdata_file("topbar-no-power.txt")
}

/// The buttons of the pill; none when switched off in the bar's settings (#208), and the pill takes no room then.
fn power_keys() -> &'static [i32] {
    match (opt(Opt::Keyboard) != 0, power_shown()) {
        (true, true) => &[KEYB, POW_R, POW_S],
        (true, false) => &[KEYB],
        (false, true) => &[POW_R, POW_S],
        (false, false) => &[],
    }
}

pub(crate) fn power_shown() -> bool {
    !power_off_marker().exists()
}

pub(crate) fn set_power_shown(on: bool) {
    let _ = if on { std::fs::remove_file(power_off_marker()) } else { std::fs::write(power_off_marker(), "1") };
}

/// Restart or shut down after a confirmation, so a stray click does not end the session.
unsafe fn power_click(key: i32) {
    let (q, arg) = if key == POW_R {
        (t!("Перезагрузить компьютер?", "Restart the computer?", ja: "コンピューターを再起動しますか?", pt: "Reiniciar o computador?", zh: "要重启计算机吗？", es: "¿Reiniciar el equipo?", de: "Computer neu starten?", fr: "Redémarrer l’ordinateur ?", tr: "Bilgisayar yeniden başlatılsın mı?", tw: "要重新啟動電腦嗎？"), "/r")
    } else {
        (t!("Выключить компьютер?", "Shut down the computer?", ja: "コンピューターをシャットダウンしますか?", pt: "Desligar o computador?", zh: "要关闭计算机吗？", es: "¿Apagar el equipo?", de: "Computer herunterfahren?", fr: "Arrêter l’ordinateur ?", tr: "Bilgisayar kapatılsın mı?", tw: "要關閉電腦嗎？"), "/s")
    };
    if MessageBoxW(BAR.load(Relaxed) as HWND, wide(q).as_ptr(), wide("WinRust").as_ptr(), MB_YESNO | MB_ICONQUESTION | MB_TOPMOST | MB_SETFOREGROUND) == IDYES {
        let _ = Command::new("shutdown.exe").args([arg, "/t", "0"]).creation_flags(NO_WINDOW).spawn();
    }
}

/// Right click on Restart (#270): Windows' own startup options hold Safe Mode (three kinds) and "disable driver signature
/// enforcement" for one boot, so nothing in the boot configuration has to be changed and put back.
pub(crate) unsafe fn restart_menu(x: i32) {
    let items = vec![
        fly::MItem::new(t!("Особые варианты загрузки", "Advanced startup", ja: "起動オプション", pt: "Inicialização avançada", zh: "高级启动", es: "Inicio avanzado", de: "Erweiterter Start", fr: "Démarrage avancé", tr: "Gelişmiş başlangıç", tw: "進階啟動")),
        fly::MItem::new(t!("Настройки UEFI (BIOS)", "UEFI (BIOS) settings", ja: "UEFI (BIOS) 設定", pt: "Configurações UEFI (BIOS)", zh: "UEFI (BIOS) 设置", es: "Configuración de UEFI (BIOS)", de: "UEFI-/BIOS-Einstellungen", fr: "Paramètres UEFI (BIOS)", tr: "UEFI (BIOS) ayarları", tw: "UEFI (BIOS) 設定")),
    ];
    let sub = t!("Безопасный режим, отключение проверки драйверов", "Safe Mode, driver signature off", ja: "セーフ モード、ドライバー署名の無効化", pt: "Modo de segurança, assinatura de drivers", zh: "安全模式、禁用驱动签名", es: "Modo seguro, sin firma de controladores", de: "Abgesicherter Modus, Treibersignatur aus", fr: "Mode sans échec, signature des pilotes désactivée", tr: "Güvenli Mod, sürücü imzası kapalı", tw: "安全模式，停用驅動程式簽章");
    fly::menu(x, Some((null_mut(), "\u{E777}", t!("Перезагрузить в…", "Restart to…", ja: "再起動先…", pt: "Reiniciar em…", zh: "重启到…", es: "Reiniciar en…", de: "Neu starten in …", fr: "Redémarrer vers…", tr: "Şununla yeniden başlat…", tw: "重新啟動至…").to_string(), sub.to_string())), items, |i| {
        let args: &[&str] = if i == 0 { &["/r", "/o", "/t", "0"] } else { &["/r", "/fw", "/t", "0"] };
        let ok = Command::new("shutdown.exe").args(args).creation_flags(NO_WINDOW).status().is_ok_and(|s| s.success());
        if !ok {
            let t = t!("Windows отказала в такой перезагрузке (нужны UEFI и права администратора)", "Windows refused this restart (it needs UEFI and administrator rights)", ja: "この再起動は拒否されました (UEFI と管理者権限が必要です)", pt: "O Windows recusou (precisa de UEFI e direitos de administrador)", zh: "Windows 拒绝了此重启（需要 UEFI 和管理员权限）", es: "Windows rechazó este reinicio (necesita UEFI y permisos de administrador)", de: "Windows hat diesen Neustart verweigert (UEFI und Administratorrechte sind nötig)", fr: "Windows a refusé ce redémarrage (UEFI et des droits d’administrateur sont nécessaires)", tr: "Windows yeniden başlatmayı reddetti (UEFI ve yönetici izni gerekiyor)", tw: "Windows 拒絕此重新啟動（需要 UEFI 與系統管理員權限）");
            MessageBoxW(BAR.load(Relaxed) as HWND, wide(t).as_ptr(), wide("WinRust").as_ptr(), MB_ICONWARNING | MB_TOPMOST | MB_SETFOREGROUND);
        }
    });
}

/// "Close the bar" (#302): under rs-shell the bar came straight back, and without Explorer there was no taskbar to go back to.
pub(crate) fn close_bar() {
    thread::spawn(|| unsafe {
        use winrust_common::{launch, proc, settings};
        let with = |exe: &str, arg: &str| proc::pids(exe).into_iter().filter(|&p| proc::cmdline(p).is_some_and(|c| c.contains(arg))).collect::<Vec<_>>();
        with("rs-shell.exe", "--overlay").into_iter().for_each(proc::kill); // it restarts a missing bar
        if find_other("Shell_TrayWnd").is_null() {
            with("rust-explorer.exe", "--desktop").into_iter().for_each(proc::kill); // Explorer does not become the shell next to it
            settings::mark_autostart_done();
            if !(proc::elevated() && launch::program(r"C:\Windows\explorer.exe")) {
                let _ = proc::start_shell_explorer();
            }
            for _ in 0..100 {
                if !find_other("Shell_TrayWnd").is_null() {
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        PostMessageW(BAR.load(Relaxed) as HWND, WM_CLOSE, 0, 0);
    });
}

/// Draws the power buttons; `cell(start, len)` is the button's rectangle along the bar.
unsafe fn paint_power(dc: HDC, l: &Layout, hot: i32, f_glyph: HFONT, cell: impl Fn(i32, i32) -> RECT) {
    let pill = cell(l.power.0, l.power.1 - l.power.0);
    fill(dc, pill, mix(pal().bg, pal().hover, 0.6), sc(8));
    SelectObject(dc, f_glyph);
    for (i, &k) in power_keys().iter().enumerate() {
        let rc = cell(l.power.0 + i as i32 * sc(32), sc(32));
        glow(dc, k, hot == k, rc, mix(pal().bg, pal().hover, 0.6), mix(pal().hover, pal().accent, 0.35), sc(8));
        text(dc, match k { POW_R => "\u{E777}", POW_S => "\u{E7E8}", _ => "\u{E765}" }, rc, pal().text, DT_CENTER);
    }
}

/// The buttons that share the row with Start and the apps, without the hidden ones (#277).
fn lead_keys() -> &'static [i32] {
    if opt(Opt::SearchPill) != 0 && opt(Opt::NoSearch) == 0 && !vert() {
        // the wide search field takes four slots (#228)
        return if opt(Opt::NoTaskView) == 0 { &[SEARCH, SEARCH, SEARCH, SEARCH, TASKVIEW] } else { &[SEARCH; 4] };
    }
    match (opt(Opt::NoSearch) == 0, opt(Opt::NoTaskView) == 0) {
        (true, true) => &[SEARCH, TASKVIEW],
        (true, false) => &[SEARCH],
        (false, true) => &[TASKVIEW],
        (false, false) => &[],
    }
}

/// What sits in slot `i` of the row: `first` = Start before the lead buttons (#226), `corner` = Start is not in the row at all.
fn slot_key(i: i32, lead: &[i32], first: bool, corner: bool) -> i32 {
    let n = lead.len() as i32;
    if corner {
        return if i < n { lead[i as usize] } else { i - n + 1 };
    }
    match i - first as i32 {
        -1 => 0,
        k if k < n => lead[k as usize],
        _ => i - n,
    }
}

/// The gear, search and Task View; `cell(start, len)` is a button's rectangle along the bar.
unsafe fn paint_lead(dc: HDC, l: &Layout, hot: i32, f_glyph: HFONT, cell: impl Fn(i32, i32) -> RECT) {
    SelectObject(dc, f_glyph);
    let all = [
        (GEAR, (opt(Opt::NoGear) == 0).then_some(l.gear_x), sc(GEAR_X.1), "\u{E713}"),
        (SEARCH, l.lead_pos(SEARCH), l.bw, "\u{E721}"),
        (TASKVIEW, l.lead_pos(TASKVIEW), l.bw, "\u{E7C4}"),
    ];
    for (k, at, len, glyph) in all {
        let Some(at) = at else { continue };
        let slots = lead_keys().iter().filter(|&&x| x == k).count() as i32;
        if slots > 1 {
            let rc = cell(at, slots * (l.bw + l.gap) - l.gap);
            glow(dc, k, hot == k, rc, mix(pal().bg, pal().hover, 0.7), pal().hover, sc(16));
            text(dc, glyph, RECT { right: rc.left + sc(36), ..rc }, pal().dim, DT_CENTER);
            SelectObject(dc, bar_fonts()[0]);
            let at = RECT { left: rc.left + sc(38), right: rc.right - sc(8), ..rc };
            match fly::typed().filter(|q| !q.is_empty()) {
                Some(q) => text(dc, &pill_text(&q), at, pal().text, DT_LEFT),
                None => text(dc, t!("Поиск", "Search", ja: "検索", pt: "Pesquisar", zh: "搜索", es: "Buscar", de: "Suche", fr: "Recherche", tr: "Ara", tw: "搜尋", ko: "검색"), at, pal().dim, DT_LEFT),
            }
            SelectObject(dc, f_glyph);
            continue;
        }
        let rc = cell(at, len);
        glow(dc, k, hot == k, rc, pal().bg, pal().hover, sc(8));
        text(dc, glyph, rc, if hot == k { pal().text } else { mix(pal().dim, pal().text, 0.5) }, DT_CENTER);
    }
}

struct Layout {
    gear_x: i32,  // Style/Bar settings gear: far left normally, or right of Start when start_left is on
    glaze_x: i32, // GlazeWM v3 workspace & tiling strip (immediately after gear/Start on the left)
    start_x: i32, // Start (Windows) button: far left corner when start_left is on, or in the main group
    x0: i32,      // first slot of the main group: Search, Task View, then Start (unless start_left) and apps
    bw: i32,
    gap: i32,
    power: (i32, i32),
    apps: (i32, i32),
    sys: (i32, i32),
    lead: i32, // how many slots the row gives to search and Task View
    wid: (i32, i32), // the mods' widgets, between the tray icons and the system group
    clock: (i32, i32),
    btn_x: Vec<i32>,
    btn_w: Vec<i32>,
}

impl Layout {
    fn btn_pos(&self, i: i32) -> i32 {
        if i == 0 {
            self.start_x
        } else if let Some(&x) = self.btn_x.get(i as usize) {
            x
        } else {
            self.x0 + (i + self.lead - i32::from(i18n::style::start_left())) * (self.bw + self.gap)
        }
    }

    fn btn_width(&self, i: i32) -> i32 {
        self.btn_w.get(i as usize).copied().unwrap_or(self.bw)
    }

    /// Where a lead button (search, Task View) starts; None when it is hidden.
    fn lead_pos(&self, key: i32) -> Option<i32> {
        let first = opt(Opt::StartFirst) != 0 && !i18n::style::start_left();
        lead_keys().iter().position(|&k| k == key).map(|i| self.x0 + (i as i32 + first as i32) * (self.bw + self.gap))
    }
}

pub(crate) fn compute_widths(avail: i32, gap: i32, compact_n: i32, labeled_n: i32, icon_min: i32, icon_max: i32, label_max: i32) -> (i32, i32) {
    let total = (compact_n + labeled_n).max(1);
    let gaps = (total - 1).max(0) * gap;
    if labeled_n > 0 && avail - gaps - compact_n * icon_max >= labeled_n * icon_max {
        let lw = ((avail - gaps - compact_n * icon_max) / labeled_n).clamp(icon_max, label_max);
        (icon_max, lw)
    } else {
        let bw = ((avail - gaps) / total).clamp(icon_min, icon_max);
        (bw, bw)
    }
}

#[derive(Clone, PartialEq, Eq)]
enum DragButton { Pin(Vec<u16>), Window(isize) }
struct ButtonDrag { button: DragButton, start_x: i32, start_y: i32, moved: bool, grab: i32, cur_x: i32 } // grab: where on the button it was taken
thread_local! { static BUTTON_DRAG: RefCell<Option<ButtonDrag>> = const { RefCell::new(None) }; }
// where each button was last drawn (x), so one that changed slot glides there instead of jumping (Windows-style reorder)
thread_local! { static SLIDE: RefCell<Vec<(DragButton, f32)>> = const { RefCell::new(Vec::new()) }; }

/// The x to draw `key` at when its slot is at `target`: a step of the glide from where it was; asks for another frame until it arrives.
fn slide_x(key: &Option<DragButton>, target: i32) -> i32 {
    let Some(key) = key else { return target };
    SLIDE.with_borrow_mut(|v| {
        let at = match v.iter_mut().find(|(k, _)| k == key) {
            Some(e) => e,
            None => { v.push((key.clone(), target as f32)); v.last_mut().unwrap() }
        };
        let d = target as f32 - at.1;
        at.1 = if d.abs() < 1.0 { target as f32 } else { at.1 + d * 0.3 };
        if at.1 != target as f32 { BUSY.set(true); }
        at.1.round() as i32
    })
}

fn move_item<T>(items: &mut Vec<T>, from: usize, to: usize) -> bool {
    if from >= items.len() || to >= items.len() || from == to { return false; }
    let item = items.remove(from);
    items.insert(to, item);
    true
}

fn button_key(index: i32) -> Option<DragButton> {
    if index < 1 { return None; }
    BTNS.with_borrow(|b| b.get(index as usize).and_then(key_for_button))
}

fn key_for_button(button: &Btn) -> Option<DragButton> {
    match button.pin {
        Some(i) => PINS.with_borrow(|pins| pins.get(i).map(|p| DragButton::Pin(p.lnk.clone()))),
        None => button.wins.first().map(|w| DragButton::Window(*w as isize)),
    }
}

fn save_button_order() {
    BUTTON_ORDER.with_borrow(|order| {
        let pins = order.iter().filter_map(|key| match key { DragButton::Pin(path) => Some(std::path::Path::new(&wstr_of(path)).file_name().unwrap_or_default().to_string_lossy().into_owned()), _ => None }).collect::<Vec<_>>().join("\n");
        let _ = std::fs::write(appdata_file("topbar-pin-order.txt"), pins);
    });
}

fn reorder_buttons(from: DragButton, to: DragButton) {
    let changed = BUTTON_ORDER.with_borrow_mut(|order| {
        if let (Some(from), Some(to)) = (order.iter().position(|x| *x == from), order.iter().position(|x| *x == to)) {
            move_item(order, from, to)
        } else {
            false
        }
    });
    if changed {
        let pins: Vec<Vec<u16>> = BUTTON_ORDER.with_borrow(|order| order.iter().filter_map(|key| match key { DragButton::Pin(path) => Some(path.clone()), _ => None }).collect());
        PINS.with_borrow_mut(|items| items.sort_by_key(|item| pins.iter().position(|p| *p == item.lnk).unwrap_or(usize::MAX)));
        refresh_buttons();
    }
}

unsafe fn drag_target(hwnd: HWND, x: i32, y: i32) -> Option<DragButton> {
    let mut rect: RECT = zeroed();
    GetClientRect(hwnd, &mut rect);
    let (axis, length) = if vert() { (y, rect.bottom) } else { (x, rect.right) };
    let layout = layout(length);
    let count = primary_n() as i32;
    let lead = layout.lead - i32::from(i18n::style::start_left()); // the same slots as Layout::btn_pos
    let slot = if layout.btn_x.is_empty() {
        drag_slot(axis, layout.x0, layout.bw, layout.gap, count, layout.apps.0, lead)
    } else if count <= 1 || axis < layout.x0 || axis >= layout.apps.0 {
        None
    } else {
        let n = (count as usize).min(layout.btn_x.len());
        Some((1..n).find(|&i| axis < layout.btn_x[i] + layout.btn_w[i] + layout.gap / 2).unwrap_or(n - 1) as i32)
    };
    slot.and_then(button_key)
}

/// The button under `axis`: button i sits in slot i + `lead` from x0 (Layout::btn_pos); Start (0) is never a target.
fn drag_slot(axis: i32, x0: i32, bw: i32, gap: i32, count: i32, apps_left: i32, lead: i32) -> Option<i32> {
    if count <= 1 || bw <= 0 || gap < 0 || axis < x0 || axis >= apps_left { return None; }
    Some(((axis - x0 + gap / 2) / (bw + gap) - lead).clamp(1, count - 1))
}

fn glaze_minimal() -> bool {
    glaze::active() && opt(Opt::GlazeMinimal) != 0
}

fn layout(w: i32) -> Layout {
    let gap = sc(4);
    let clock = (w - sc(6) - clock_w(), w - sc(6));
    let power = (clock.0 - sc(4) - sc(32) * power_keys().len() as i32, clock.0 - sc(4));
    let sys = (power.0 - sc(4) - sys_w(), power.0 - sc(4));
    let wid = (sys.0 - widgets::width(), sys.0);
    let apps = (wid.0 - sc(24) * tray_count() as i32, wid.0);
    let sl = i18n::style::start_left();
    let glaze_w = glaze::strip_width();
    let btns_len = if glaze_minimal() { 1 } else { primary_n() as i32 };
    let lead = lead_keys().len() as i32;
    let sz_idx = i18n::style::bar_size() as usize % 4;
    if show_labels() && !glaze_minimal() {
        let labeled: Vec<bool> = BTNS.with_borrow(|b| b.iter().take(primary_n()).enumerate().map(|(i, b)| i > 0 && !b.wins.is_empty()).collect());
        let (icon_min, icon_max, label_max) = (sc(16), sc(44 + [-6, 0, 8, -14][sz_idx]), sc(160 + [-12, 0, 20, -24][sz_idx]));
        let labeled_n = labeled.iter().filter(|&&on| on).count() as i32;
        let idle_pins = labeled.iter().skip(1).filter(|&&on| !on).count() as i32;
        let compact_n = lead + i32::from(!sl) + idle_pins;
        let right_edge = apps.0 - sc(8);
        let base_left = sc(GEAR_X.0) + if opt(Opt::NoGear) != 0 { 0 } else { sc(GEAR_X.1 + 6) } + glaze_w;
        let avail = (right_edge - (base_left + if sl { icon_max + gap } else { 0 })).max(1);
        let (bw, lw) = compute_widths(avail, gap, compact_n, labeled_n, icon_min, icon_max, label_max);
        let (start_left_x, gear_x) = if sl {
            let sx = sc(GEAR_X.0);
            (sx, sx + bw + gap)
        } else {
            (0, sc(GEAR_X.0))
        };
        let glaze_x = gear_x + if opt(Opt::NoGear) != 0 { 0 } else { sc(GEAR_X.1 + 6) };
        let left_min = glaze_x + glaze_w;
        let gaps = (compact_n + labeled_n - 1).max(0) * gap;
        let row_w = compact_n * bw + labeled_n * lw + gaps;
        let right_limit = right_edge - row_w;
        let centered = (w - row_w) / 2;
        let x0 = if i18n::style::align_left() { left_min } else { centered }.min(right_limit).max(left_min);
        let start_x = if sl { start_left_x } else { x0 + if opt(Opt::StartFirst) != 0 { 0 } else { lead * (bw + gap) } };
        let mut btn_x = Vec::with_capacity(labeled.len());
        let mut btn_w = Vec::with_capacity(labeled.len());
        if !labeled.is_empty() {
            btn_x.push(start_x);
            btn_w.push(bw);
        }
        let mut cur = x0 + (lead + i32::from(!sl)) * (bw + gap);
        for &on in labeled.iter().skip(1) {
            let w_i = if on { lw } else { bw };
            btn_x.push(cur);
            btn_w.push(w_i);
            cur += w_i + gap;
        }
        return Layout { lead, gear_x, glaze_x, start_x, x0, bw, gap, power, apps, sys, wid, clock, btn_x, btn_w };
    }
    // A Win 11 taskbar button has one fixed width: the icon plus the same air on both sides. Deriving it from "whatever is
    // left" made the whole row breathe with the tray, the clock and the widgets, so one digit more in "CPU 100%" shrank
    // every icon and slid the row sideways (#466, #436, #346, #235). A row that truly does not fit is compressed instead,
    // and never below 16 px.
    let total_n = (btns_len + lead).max(1); // + the search and Task View slots
    let group_n = (total_n - i32::from(sl)).max(1);
    let pitch = icon_px() + 2 * sc(8);
    let gear_air = if opt(Opt::NoGear) != 0 { 0 } else { sc(GEAR_X.1 + 6) };
    let glaze_base = sc(GEAR_X.0) + if sl { pitch + gap } else { 0 } + gear_air;
    let left_min = glaze_base + glaze_w; // clear of gear, Start (if pinned left), and GlazeWM workspace strip
    let room = (apps.0 - sc(8) - left_min).max(sc(16)); // from the left end of the row to the tray icons
    let bw = if group_n * (pitch + gap) - gap <= room { pitch } else { (((room + gap) / group_n) - gap).clamp(sc(16), pitch) };
    let group_w = group_n * (bw + gap) - gap;
    // ...but never so far right that the windows' buttons run into the tray: then the whole row shifts left
    let right_limit = (apps.0 - sc(8) - group_w).max(left_min);
    let start_left_x = if sl { sc(GEAR_X.0) } else { 0 };
    let gear_x = if sl { sc(GEAR_X.0) + bw + gap } else { sc(GEAR_X.0) };
    let glaze_x = gear_x + gear_air;
    let x0 = if i18n::style::align_left() { left_min } else { ((w - group_w) / 2).clamp(left_min, right_limit) };
    let start_x = if sl { start_left_x } else { x0 + if opt(Opt::StartFirst) != 0 { 0 } else { lead * (bw + gap) } };
    Layout { lead, gear_x, glaze_x, start_x, x0, bw, gap, power, apps, sys, wid, clock, btn_x: Vec::new(), btn_w: Vec::new() }
}

unsafe fn hit(hwnd: HWND, x: i32, y: i32) -> i32 {
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    // a side bar runs the same layout along its height
    let (x, l) = if vert() { (y, layout(r.bottom)) } else { (x, layout(r.right)) };
    let (sl, gear) = (i18n::style::start_left(), opt(Opt::NoGear) == 0);
    if sl {
        if x < l.start_x + l.bw {
            return 0; // Start reaches all the way to the screen corner
        }
        if gear && x >= l.gear_x && x < l.gear_x + sc(GEAR_X.1) {
            return GEAR;
        }
    } else if gear && x < l.gear_x + sc(GEAR_X.1) {
        return GEAR;
    }
    if let Some(gk) = glaze::hit_strip(l.glaze_x, x) {
        return gk;
    }
    if x >= l.clock.1 {
        return SHOWDESK;
    }
    if x >= l.clock.0 {
        return CLOCK;
    }
    if x >= l.power.0 {
        return power_keys().get(((x - l.power.0) / sc(32)) as usize).copied().unwrap_or(NONE);
    }
    if x >= l.sys.0 {
        let d = x - l.sys.0;
        let (lw, ww) = (sc(SYS_LANG), sc(SYS_WIFI));
        return if d < lw { LANG } else if d < lw + ww { WIFI_I } else if d < lw + ww + sc(SYS_VOL) { VOL_I } else if BAT.get().0 >= 0 { BAT_I } else { NONE };
    }
    if x >= l.wid.0 {
        return NONE; // a widget is text only
    }
    if x >= l.apps.0 {
        return TAPP + (x - l.apps.0) / sc(24);
    }
    if !l.btn_x.is_empty() {
        let lead_n = l.lead + i32::from(!sl);
        let d = x - l.x0;
        if d < 0 {
            return NONE;
        }
        let slot = d / (l.bw + l.gap);
        if slot < lead_n {
            return if d % (l.bw + l.gap) >= l.bw { NONE } else { slot_key(slot, lead_keys(), opt(Opt::StartFirst) != 0, sl) };
        }
        for i in 1..l.btn_x.len() {
            let bx = l.btn_x[i];
            if x >= bx && x < bx + l.btn_w[i] {
                return i as i32;
            }
        }
        return NONE;
    }
    let n = (if glaze_minimal() { 1 } else { primary_n() as i32 }) + l.lead - i32::from(sl);
    let (d, i) = (x - l.x0, (x - l.x0) / (l.bw + l.gap));
    if d < 0 || d % (l.bw + l.gap) >= l.bw || i >= n { NONE } else { slot_key(i, lead_keys(), opt(Opt::StartFirst) != 0, sl) }
}

// ---------- animation ----------

fn mix(a: u32, b: u32, t: f32) -> u32 {
    let ch = |s: u32| {
        let (x, y) = (((a >> s) & 255) as f32, ((b >> s) & 255) as f32);
        (x + (y - x) * t) as u32
    };
    ch(0) | ch(8) << 8 | ch(16) << 16
}

fn ease(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

unsafe fn now_ms() -> u64 {
    GetTickCount64()
}

/// Eased 0..1 hover value of one element: glides toward `on` (1) / off (0) instead of jumping. Sets BUSY while it moves,
/// the painter then schedules another frame.
unsafe fn hv(key: i32, on: bool) -> f32 {
    let now = now_ms();
    let target = if on { 1.0 } else { 0.0 };
    let v = HV.with_borrow_mut(|m| {
        let e = m.entry(key).or_insert((0.0, now));
        let dt = now.saturating_sub(e.1).min(50) as f32; // a long pause must not make the first frame jump
        e.1 = now;
        e.0 = if e.0 < target { (e.0 + dt / 130.0).min(target) } else { (e.0 - dt / 180.0).max(target) };
        e.0
    });
    if v != target {
        BUSY.set(true);
    }
    ease(v)
}

/// Rounded highlight that fades in and out; `from` is the colour it sits on. Kept subtle like native Windows 11.
unsafe fn glow(dc: HDC, key: i32, on: bool, r: RECT, from: u32, to: u32, rad: i32) {
    let t = hv(key, on);
    let p = press_t(key);
    if t > 0.01 || p > 0.0 {
        fill(dc, r, mix(mix(from, to, t * 0.55), pal().accent, 0.25 * p), rad.min(sc(4)));
    }
}

thread_local! {
    static PRESS: Cell<(i32, u64)> = const { Cell::new((i32::MIN, 0)) }; // last clicked element and when
}

/// Marks `key` as just clicked / dropped on: its highlight flashes and its icon squeezes for a moment.
unsafe fn press(key: i32) {
    PRESS.set((key, now_ms()));
}

/// 1.0 right after the click, easing to 0 over 320 ms (keeps the painter running meanwhile).
unsafe fn press_t(key: i32) -> f32 {
    let (k, t0) = PRESS.get();
    let t = now_ms().saturating_sub(t0) as f32 / 320.0;
    if k != key || t >= 1.0 {
        return 0.0;
    }
    BUSY.set(true);
    (1.0 - t) * (1.0 - t)
}

/// How far the bar sits below its place: it rises in at start and drops out of the way (and back) when a fullscreen
/// window takes the screen.
fn bar_off() -> i32 {
    ((1.0 - ease(BAR_P.get())) * (bar_h() + dock_gap()) as f32) as i32
}

unsafe fn bar_anim(hwnd: HWND) {
    BAR_T.set(now_ms());
    SetTimer(hwnd, 5, 15, None);
}

unsafe fn bar_step(hwnd: HWND) {
    // hides for a fullscreen game or video, and with "auto-hide" on while the pointer is away (never otherwise: not over the desktop, not in any style)
    let target = if FULLSCREEN.load(Relaxed) || (i18n::style::autohide() && DESK_HIDE.load(Relaxed)) { 0.0 } else { 1.0 };
    let now = now_ms();
    let dt = now.saturating_sub(BAR_T.replace(now)).min(50) as f32;
    let p = BAR_P.get();
    let p = if p < target { (p + dt / 380.0).min(target) } else { (p - dt / 240.0).max(target) };
    BAR_P.set(p);
    let shown = p > 0.0 && IsWindowVisible(hwnd) == 0;
    if shown {
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        PostMessageW(hwnd, STATUS_REFRESH, 0, 0); // defer COM/AppBar/WLAN work out of the 15 ms animation step
        refresh_lang();
    }
    let (px, py) = bar_pos();
    // on top of the other topmost windows only when it comes back; sliding away must not raise it over a fullscreen game
    SetWindowPos(hwnd, HWND_TOPMOST, px, py, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | if shown { 0 } else { SWP_NOZORDER });
    if p == target {
        KillTimer(hwnd, 5);
        InvalidateRect(hwnd, null(), 0); // a bar first painted off screen got no WM_PAINT: per-pixel it would stay blank
        if p == 0.0 {
            ShowWindow(hwnd, SW_HIDE); // not just moved away: a hidden bar cannot cover a game
        }
    }
}

/// True when the foreground window covers the whole primary monitor (game, F11 video, presentation).
/// A maximized window does not: the bar's reserved strip keeps it below the bar.
unsafe fn fullscreen_now(bar: HWND) -> bool {
    fullscreen_monitors(bar).iter().any(|m| (m[0], m[1]) == (0, 0))
}

/// Does a fullscreen window keep its monitor while `fg` has the focus? Yes unless something else was brought up on that
/// very monitor: working on another screen does not end a video or a game on this one.
fn keeps_fullscreen(is_fg: bool, fg_is_desktop: bool, fg_on_its_monitor: bool) -> bool {
    is_fg || fg_is_desktop || !fg_on_its_monitor
}

/// Every monitor a fullscreen window covers: the foreground one's, and those of windows seen fullscreen that still are.
pub(crate) unsafe fn fullscreen_monitors(bar: HWND) -> Vec<[i32; 4]> {
    thread_local!(static HELD: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) });
    let now = fg_covers(bar);
    let fg = GetForegroundWindow();
    let mut cls = [0u16; 16];
    let n = GetClassNameW(fg, cls.as_mut_ptr(), 16).max(0) as usize;
    let desktop = fg.is_null() || fg == GetShellWindow() || matches!(String::from_utf16_lossy(&cls[..n]).as_str(), "Progman" | "WorkerW");
    let fg_mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
    let mut found: Vec<[i32; 4]> = now.iter().map(|m| [m.left, m.top, m.right, m.bottom]).collect();
    HELD.with_borrow_mut(|held| {
        if now.is_some() && !fg.is_null() && !held.contains(&(fg as isize)) {
            held.push(fg as isize);
        }
        held.retain(|&h| {
            let w = h as HWND;
            let mut cloaked = 0u32;
            if IsWindow(w) == 0 || IsWindowVisible(w) == 0 || IsIconic(w) != 0 {
                return false;
            }
            DwmGetWindowAttribute(w, 14, &mut cloaked as *mut _ as *mut _, 4);
            let mon = MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST);
            let mut mi: MONITORINFO = zeroed();
            mi.cbSize = size_of::<MONITORINFO>() as u32;
            GetMonitorInfoW(mon, &mut mi);
            let mut r: RECT = zeroed();
            GetWindowRect(w, &mut r);
            let caption = GetWindowLongW(w, GWL_STYLE) as u32 & WS_CAPTION == WS_CAPTION;
            let m = mi.rcMonitor;
            let keep = cloaked == 0 && covers_monitor(r, m, caption, IsZoomed(w) != 0) && keeps_fullscreen(w == fg, desktop, mon == fg_mon);
            if keep {
                found.push([m.left, m.top, m.right, m.bottom]);
            }
            keep
        });
    });
    found
}

/// The monitor the foreground window covers whole, if it covers one.
unsafe fn fg_covers(bar: HWND) -> Option<RECT> {
    let fg = GetForegroundWindow();
    if fg.is_null() || fg == bar || IsWindowVisible(fg) == 0 {
        return None;
    }
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST), &mut mi);
    let m = mi.rcMonitor;
    // A fullscreen game brought back with Alt+Tab gets the foreground while still minimized and only then switches the screen
    // over: if the bar stayed on top then, the game lost fullscreen again. The window that was fullscreen counts as such
    // while it comes back, and so does any Direct3D game Windows itself reports as fullscreen.
    let mut quns = 0;
    if windows_sys::Win32::UI::Shell::SHQueryUserNotificationState(&mut quns) >= 0 && quns == 3 {
        return Some(m); // QUNS_RUNNING_D3D_FULL_SCREEN
    }
    if IsIconic(fg) != 0 {
        return (fg as isize == FS_WND.get()).then_some(m);
    }
    let mut cls = [0u16; 64];
    let n = GetClassNameW(fg, cls.as_mut_ptr(), 64).max(0) as usize;
    if matches!(String::from_utf16_lossy(&cls[..n]).as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "RustExplorer" | "WinRustClip" | "WinRustBarSettings" | "topbar_fullstart" | "rs_launcher" | "rs_launcher_veil") {
        return None; // the desktop itself is full size (rs-shell's desktop is a rust-explorer window; a file manager is never "fullscreen")
    }
    let mut r: RECT = zeroed();
    GetWindowRect(fg, &mut r);
    let caption = GetWindowLongW(fg, GWL_STYLE) as u32 & WS_CAPTION == WS_CAPTION;
    let fs = covers_monitor(r, m, caption, IsZoomed(fg) != 0);
    // the snipping overlay covers the screen for a moment: the bar sliding away under it flickered (#224)
    let exe = if fs { exe_of(fg).to_lowercase() } else { String::new() };
    if exe.ends_with("\\snippingtool.exe") || exe.ends_with("\\screenclippinghost.exe") || exe.ends_with("\\rust-rec.exe") {
        return None;
    }
    if fs {
        FS_WND.set(fg as isize);
    }
    fs.then_some(m)
}

/// A game switching into fullscreen leaves the screen without any foreground window for a moment, again and again until it
/// settles: the bar must not come back in that moment (it would land on top and knock the game out of fullscreen, which then
/// tries again, in a loop). So the bar returns only once fullscreen has been gone for 1.5 s without a break.
unsafe fn fs_settled(now_fs: bool) -> bool {
    if now_fs {
        FS_OFF.set(0);
        return true;
    }
    if !FULLSCREEN.load(Relaxed) {
        return false;
    }
    if now_ms().saturating_sub(FS_LEFT.get()) < 1500 {
        FS_OFF.set(0);
        return false;
    }
    // the same window back with a frame (video left fullscreen) or gone: no game switching, no wait (#269)
    let w = FS_WND.get() as HWND;
    if !w.is_null() && (IsWindow(w) == 0 || (GetForegroundWindow() == w && IsIconic(w) == 0 && GetWindowLongW(w, GWL_STYLE) as u32 & WS_CAPTION == WS_CAPTION)) {
        FS_OFF.set(0);
        return false;
    }
    let now = now_ms();
    if FS_OFF.get() == 0 {
        FS_OFF.set(now);
    }
    if now.saturating_sub(FS_OFF.get()) < 1500 {
        return true;
    }
    FS_OFF.set(0);
    false
}

/// A framed maximized window overhangs the monitor by its border and is not fullscreen (#88); but a game in "borderless
/// window" mode that keeps its caption style while sized to the monitor (SDL, GLFW, Dota 2 and others) is. Such a window
/// can sit a pixel past the monitor edge (Minecraft: 1921 wide on a 1920 monitor), so it has to "cover", not "equal".
fn covers_monitor(r: RECT, m: RECT, caption: bool, zoomed: bool) -> bool {
    if caption && zoomed {
        return false; // a framed maximized window: not a game (#88)
    }
    if caption && (r.left < m.left - 1 || r.top < m.top - 1) {
        return false; // its border overhangs: a framed window sized like a maximized one (Firefox after restore, #237)
    }
    r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
}

/// The hidden icons are open, or a menu (a tray app's) is: auto-hide waits (#345).
unsafe fn tray_in_use() -> bool {
    IsWindowVisible(TRAYFLY.get()) != 0 || IsWindowVisible(FindWindowW(wide("#32768").as_ptr(), null())) != 0
}

/// A window in the way of a bar at `bar` ([left, top, right, bottom]). Our file manager and the desktop share a class
/// and the desktop is as big as the screen, so those count only maximized.
fn in_the_way(class: &str, zoomed: bool, win: [i32; 4], bar: [i32; 4]) -> bool {
    if matches!(class, "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "WinRustClip") {
        return false;
    }
    zoomed || (class != "RustExplorer" && win[0] < bar[2] && win[2] > bar[0] && win[1] < bar[3] && win[3] > bar[1])
}

/// Smart auto-hide: the foreground window on the bar's monitor is maximized or reaches under the bar (#458).
pub(crate) unsafe fn front_covers(bar_wnd: HWND, bar: [i32; 4]) -> bool {
    let fg = GetForegroundWindow();
    if fg.is_null() || fg == bar_wnd || IsIconic(fg) != 0 || IsWindowVisible(fg) == 0
        || MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) != MonitorFromWindow(bar_wnd, MONITOR_DEFAULTTOPRIMARY) {
        return false;
    }
    let mut cls = [0u16; 64];
    let n = GetClassNameW(fg, cls.as_mut_ptr(), 64).max(0) as usize;
    let mut r: RECT = zeroed();
    GetWindowRect(fg, &mut r);
    in_the_way(&String::from_utf16_lossy(&cls[..n]), IsZoomed(fg) != 0, [r.left, r.top, r.right, r.bottom], bar)
}

/// Where the shown primary bar is.
unsafe fn bar_area() -> [i32; 4] {
    if vert() {
        let x = if i18n::style::side() == i18n::style::Side::Left { 0 } else { GetSystemMetrics(SM_CXSCREEN) - bar_h() };
        [x, 0, x + bar_h(), GetSystemMetrics(SM_CYSCREEN)]
    } else {
        let (x, w) = bar_x_w();
        [x, bar_top(), x + w, bar_top() + bar_h()]
    }
}

unsafe fn fs_update(hwnd: HWND) {
    second::update(hwnd);
    let fs = fs_settled(fullscreen_now(hwnd));
    // a fullscreen game keeps the screen: the pointer at the bottom edge does not bring the bar (games park it at the
    // edges all the time); Win opens Start, which brings the bar with it
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    // auto-hide: the bar leaves 2 s after the pointer does and comes back at the bottom edge (an open flyout keeps it)
    let now = now_ms();
    let sh = GetSystemMetrics(SM_CYSCREEN);
    let sw = GetSystemMetrics(SM_CXSCREEN);
    let over = if vert() {
        if i18n::style::side() == i18n::style::Side::Left { pt.x <= 0 || (pt.x < bar_h() && BAR_P.get() > 0.0) } else { pt.x >= sw - 1 || (pt.x >= sw - bar_h() && BAR_P.get() > 0.0) }
    } else if at_top() { pt.y <= 0 || (pt.y < bar_h() + dock_gap() && BAR_P.get() > 0.0) } else { pt.y >= sh - 1 || (pt.y >= sh - bar_h() - dock_gap() && BAR_P.get() > 0.0) };
    let hides = match i18n::style::autohide_mode() {
        i18n::style::AutoHide::Always => true,
        i18n::style::AutoHide::Smart => !fly::any_open() && front_covers(hwnd, bar_area()),
        i18n::style::AutoHide::Off => dock_covered(),
    };
    if fs || !hides || fly::any_open() || over || tray_in_use() {
        DESK_T.set(now);
    }
    let desk = !fs && hides && now.saturating_sub(DESK_T.get()) >= match opt(Opt::HideDelay) { 0 => 2000, ms => ms as u64 }; // #321
    if DESK_HIDE.swap(desk, Relaxed) != desk {
        bar_anim(hwnd);
    }
    if FULLSCREEN.swap(fs, Relaxed) != fs {
        island::wake(); // hides over a fullscreen app, comes back after it
        if fs {
            fly::close_now();
            hide_tip(hwnd);
            thumbs::hide_preview();
        }
        bar_anim(hwnd);
    }
    // the 250 ms watch is only needed while the pointer decides (auto-hide, dock, bar away); otherwise
    // the foreground event, ABN_FULLSCREENAPP and the 1 s tick call this
    let poll = i18n::style::autohide() || dock() || DESK_HIDE.load(Relaxed) || FS_OFF.get() != 0;
    if FS_POLL.replace(poll) != poll {
        if poll {
            SetTimer(hwnd, 3, 250, None);
        } else {
            KillTimer(hwnd, 3);
        }
    }
}

thread_local! {
    static FS_LEFT: Cell<u64> = const { Cell::new(0) }; // when Alt+Tab last picked another window than the fullscreen one
    static FS_POLL: Cell<bool> = const { Cell::new(true) }; // timer 3 runs (set in main)
}

/// The dock is in the way of the window in front (one dragged down under it): it hides like over the
/// desktop and comes back when the pointer touches the bottom edge.
unsafe fn dock_covered() -> bool {
    if !dock() {
        return false;
    }
    let fg = GetForegroundWindow();
    // a maximized window never hides the dock (it could stay gone until the window was restored)
    if fg.is_null() || IsIconic(fg) != 0 || IsZoomed(fg) != 0 || fg == BAR.load(Relaxed) as HWND || fly::any_open() {
        return false;
    }
    let mut r: RECT = zeroed();
    GetWindowRect(fg, &mut r);
    let (x, w) = bar_x_w();
    let top = GetSystemMetrics(SM_CYSCREEN) - bar_h() - dock_gap();
    r.bottom > top && r.right > x && r.left < x + w
}

/// A bar that should be on screen but is hidden or off its edge (a late display change at boot) is put back (#287).
unsafe fn keep_in_place(hwnd: HWND) {
    if FULLSCREEN.load(Relaxed) || DESK_HIDE.load(Relaxed) || i18n::style::autohide_mode() == i18n::style::AutoHide::Always {
        return;
    }
    if BAR_P.get() < 1.0 {
        bar_anim(hwnd);
        return;
    }
    let mut r: RECT = zeroed();
    GetWindowRect(hwnd, &mut r);
    let wrong_height = vert() && r.bottom - r.top != GetSystemMetrics(SM_CYSCREEN);
    if IsWindowVisible(hwnd) == 0 || (r.left, r.top) != bar_pos() || wrong_height {
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        place(hwnd);
    }
}

thread_local! { static DRAG_OVER: Cell<i32> = const { Cell::new(NONE) }; }

/// Something dragged from another window and held over an app button brings that app forward (#265).
// shortcut: polled by the 1 s tick, so 1-2 s; an OLE drop target if that feels slow
unsafe fn drag_hover(hwnd: HWND) {
    let mut p = POINT { x: 0, y: 0 };
    GetCursorPos(&mut p);
    // our own presses are in BUTTON_DRAG: not a drag from outside
    let held = GetAsyncKeyState(VK_LBUTTON as i32) < 0 && BUTTON_DRAG.with_borrow(|d| d.is_none()) && WindowFromPoint(p) == hwnd;
    let mut h = NONE;
    if held {
        ScreenToClient(hwnd, &mut p);
        h = hit(hwnd, p.x, p.y);
    }
    if DRAG_OVER.replace(h) != h || button_key(h).is_none() { return; }
    let w = BTNS.with_borrow(|b| b.get(h as usize).and_then(|b| b.wins.first().copied()));
    if let Some(w) = w.filter(|&w| GetForegroundWindow() != w) { bring(w); }
}

/// SetForegroundWindow that also works when the request comes from a keyboard hook (we have not "received input" then).
unsafe fn force_fg(hw: HWND) {
    winrust_common::fg::force(hw);
}

/// Restores a minimized window without injecting a keystroke into whatever was in front: see `fg::force_restore`.
unsafe fn force_fg_restore(hw: HWND) {
    winrust_common::fg::force_restore(hw);
}

thread_local! {
    // windows topbar itself minimized while maximized: they must come back maximized even if the placement flags lost it (#268)
    static WAS_MAX: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
}

/// Records that `w` is being minimized from a maximized state, so `bring` returns it maximized.
unsafe fn note_minimize(w: HWND) {
    WAS_MAX.with_borrow_mut(|v| {
        v.retain(|&x| x != w && IsWindow(x) != 0);
        if IsZoomed(w) != 0 {
            v.push(w);
        }
    });
}

/// Switches to a window (Alt+Tab, its button, a preview, a menu). A maximized one comes back maximized in a single step; any
/// other minimized one goes through SwitchToThisWindow, the call Windows' own Alt+Tab makes: it activates and restores in one
/// step. Restoring first and activating after made a fullscreen game get the foreground, lose it to the previous window and
/// get it again; it then gave up on fullscreen (stayed black).
pub(crate) unsafe fn bring(w: HWND) {
    if w.is_null() || IsWindow(w) == 0 || IsHungAppWindow(w) != 0 {
        return;
    }
    // WPF_RESTORETOMAXIMIZED: the window was maximized before it was minimized, so it must come back maximized.
    const RESTORE_TO_MAX: u32 = 0x0002;
    let mut wp: WINDOWPLACEMENT = zeroed();
    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
    let placed = GetWindowPlacement(w, &mut wp) != 0;
    let was_iconic = IsIconic(w) != 0;
    let remembered = WAS_MAX.with_borrow_mut(|v| v.iter().position(|&x| x == w).map(|i| { v.swap_remove(i); }));
    let was_max = was_iconic && (remembered.is_some() || (placed && wp.flags & RESTORE_TO_MAX != 0));
    if was_max && placed {
        // show it maximized straight away: SwitchToThisWindow first restores it, and maximizing after visibly flickers
        let mut mi: MONITORINFO = zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromRect(&wp.rcNormalPosition, MONITOR_DEFAULTTONEAREST), &mut mi) != 0 {
            clamp_rect(&mut wp.rcNormalPosition, workspace(mi.rcWork, mi.rcMonitor));
        }
        wp.showCmd = 3; // SW_SHOWMAXIMIZED
        wp.flags |= 4; // WPF_ASYNCWINDOWPLACEMENT: never stall the bar thread if the target app is busy
        if SetWindowPlacement(w, &wp) == 0 {
            SwitchToThisWindow(w, 1);
        }
        if GetForegroundWindow() != w {
            force_fg(w);
        }
    } else if was_iconic {
        // `force_restore` confirms the restore before anything else asks for the foreground: `SwitchToThisWindow` returns
        // before the window is actually in front, and following it at once with a foreground call is what left Edge hung
        // (the call itself used to inject an Alt keystroke into whichever window was in front then).
        force_fg_restore(w);
        return;
    } else if GetForegroundWindow() != w {
        force_fg(w); // the click that called us owns the foreground, so showing it may not have taken it
    }
}

/// Fills `r` (right / bottom exclusive) in colour `c`; `rad` > 0 rounds the corners (rad = corner diameter), anti-aliased
/// through GDI+. Plain GDI for square boxes and when GDI+ is not available.
unsafe fn fill(dc: HDC, r: RECT, c: u32, rad: i32) {
    let rad = if style().square() { 0 } else { rad };
    let (w, h) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let mut g: *mut GpGraphics = null_mut();
    if rad <= 0 || GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        let b = CreateSolidBrush(c);
        if rad <= 0 {
            FillRect(dc, &r, b);
        } else {
            let (ob, op) = (SelectObject(dc, b), SelectObject(dc, GetStockObject(NULL_PEN)));
            RoundRect(dc, r.left, r.top, r.right + 1, r.bottom + 1, rad, rad);
            SelectObject(dc, ob);
            SelectObject(dc, op);
        }
        DeleteObject(b);
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    GdipSetPixelOffsetMode(g, PixelOffsetModeHalf); // pixel i spans [i, i+1): straight edges stay crisp
    let (x, y, d) = (r.left as f32, r.top as f32, (rad as f32).min(w).min(h));
    let mut path: *mut GpPath = null_mut();
    GdipCreatePath(FillModeAlternate, &mut path);
    GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
    GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
    GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
    GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
    GdipClosePathFigure(path);
    let mut br: *mut GpSolidFill = null_mut();
    GdipCreateSolidFill(0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255), &mut br); // COLORREF -> ARGB
    GdipFillPath(g, br as *mut GpBrush, path);
    GdipDeleteBrush(br as *mut GpBrush);
    GdipDeletePath(path);
    GdipDeleteGraphics(g);
}

/// Anti-aliased 1 px GDI+ rounded outline matching `fill()`'s exact diameter `rad` pixel-for-pixel.
pub(crate) unsafe fn stroke(dc: HDC, r: RECT, c: u32, rad: i32) {
    let rad = if style().square() { 0 } else { rad };
    let (w, h) = ((r.right - r.left) as f32 - 1.0, (r.bottom - r.top) as f32 - 1.0);
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let mut g: *mut GpGraphics = null_mut();
    if rad <= 0 || GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        let br = CreateSolidBrush(c);
        FrameRect(dc, &r, br);
        DeleteObject(br);
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);
    let (x, y) = (r.left as f32 + 0.5, r.top as f32 + 0.5);
    let d = ((rad as f32) - 1.0).max(1.0).min(w).min(h);
    let mut path: *mut GpPath = null_mut();
    GdipCreatePath(FillModeAlternate, &mut path);
    GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
    GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
    GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
    GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
    GdipClosePathFigure(path);
    let mut pen: *mut GpPen = null_mut();
    let argb = 0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255);
    GdipCreatePen1(argb, 1.0, UnitPixel, &mut pen);
    GdipDrawPath(g, pen, path);
    GdipDeletePen(pen);
    GdipDeletePath(path);
    GdipDeleteGraphics(g);
}

const CHARGE_BARS: i32 = 4;
const CHARGE_STEP_MS: u64 = 400; // one bar more per step

/// Bars lit at time `ms` while charging: 0, 1 … 4, over again.
fn charge_bars(ms: u64) -> i32 {
    (ms / CHARGE_STEP_MS % (CHARGE_BARS as u64 + 1)) as i32
}

/// The inside of the battery outlined by `b`: the level; while charging bars that fill up one by one, as on an old Nokia;
/// full and still plugged in, the level with a bolt.
unsafe fn battery_level(dc: HDC, b: RECT, pct: i32, ac: bool, col: u32) {
    let (left, top, bottom, w) = (b.left + sc(2), b.top + sc(2), b.bottom - sc(2), b.right - b.left - sc(4));
    if ac && pct < 100 {
        let gap = sc(1).max(1);
        for k in 0..charge_bars(now_ms()) {
            let (l, r) = (left + (w + gap) * k / CHARGE_BARS, left + (w + gap) * (k + 1) / CHARGE_BARS - gap);
            fill(dc, RECT { left: l, top, right: r, bottom }, col, sc(1));
        }
        return;
    }
    fill(dc, RECT { left, top, right: left + (w * pct / 100).max(sc(1)), bottom }, col, sc(2));
    if ac {
        bolt(dc, RECT { top: b.top - sc(4), bottom: b.bottom + sc(4), ..b });
    }
}

/// A solid charging bolt filling the height of `r`, centred; its border in the bar colour keeps it readable on the green fill.
unsafe fn bolt(dc: HDC, r: RECT) {
    use windows_sys::Win32::Graphics::Gdi as g;
    let (h, cx) = (r.bottom - r.top, (r.left + r.right) / 2);
    let w = h * 2 / 3;
    // corners in tenths of the bolt's box
    let pts = [(6, 0), (0, 6), (4, 6), (3, 10), (10, 4), (6, 4), (8, 0)].map(|(x, y)| POINT { x: cx - w / 2 + w * x / 10, y: r.top + h * y / 10 });
    let (pen, brush) = (g::CreatePen(g::PS_SOLID, sc(1).max(1), pal().bg), g::CreateSolidBrush(pal().text));
    let (op, ob) = (g::SelectObject(dc as _, pen), g::SelectObject(dc as _, brush));
    g::Polygon(dc as _, pts.as_ptr() as _, pts.len() as i32);
    g::SelectObject(dc as _, op);
    g::SelectObject(dc as _, ob);
    g::DeleteObject(pen);
    g::DeleteObject(brush);
}

unsafe fn text(dc: HDC, s: &str, mut r: RECT, c: u32, flags: u32) {
    SetTextColor(dc, c);
    let w = wide(s);
    DrawTextW(dc, w.as_ptr(), -1, &mut r, flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS);
}

unsafe fn icon_of(h: HWND) -> HICON {
    for which in [1usize, 2] {
        // ICON_BIG, ICON_SMALL2
        let mut r = 0usize;
        SendMessageTimeoutW(h, WM_GETICON, which, 0, SMTO_ABORTIFHUNG, 40, &mut r);
        if r != 0 {
            return r as HICON;
        }
    }
    let c = GetClassLongPtrW(h, GCLP_HICON);
    (if c != 0 { c } else { GetClassLongPtrW(h, GCLP_HICONSM) }) as HICON
}

/// The app window the user is typing in: the foreground window, or, while our own bar / panel / menu holds the
/// foreground (after a right click, a closed Start...), the last app window that had it.
unsafe fn app_window() -> HWND {
    let fg = GetForegroundWindow();
    let mut pid = 0u32;
    GetWindowThreadProcessId(fg, &mut pid);
    if !fg.is_null() && pid != std::process::id() {
        APP_FG.set(fg);
        return fg;
    }
    let last = APP_FG.get();
    if IsWindow(last) != 0 { last } else { fg }
}

thread_local! {
    static WIN_DIRTY: Cell<bool> = const { Cell::new(false) }; // a window refresh is already scheduled (timer 8)
}

/// Repaints (GDI+, the costly part) only when something shown changed; `tick`: every 10th tick anyway as a safety net.
unsafe fn repaint_if_changed(hwnd: HWND, tick: bool) {
    let (last, quiet) = SIG.get();
    let s = view_sig();
    if s != last || (tick && quiet >= 10) {
        SIG.set((s, 0));
        InvalidateRect(hwnd, null(), 0);
        second::invalidate();
    } else if tick {
        SIG.set((s, quiet + 1));
    }
}

/// Window events (WINEVENT_OUTOFCONTEXT: delivered on the bar's thread inside GetMessageW). Instead of enumerating every
/// window twice a second, the bar looks again ~30 ms after something that can change a button happened.
static SUPPRESS_TOAST_UNTIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

unsafe fn hide_windows_toast_window(w: HWND) -> bool {
    let mut cls = [0u16; 64];
    let clen = GetClassNameW(w, cls.as_mut_ptr(), cls.len() as i32);
    if clen <= 0 || String::from_utf16_lossy(&cls[..clen as usize]) != "Windows.UI.Core.CoreWindow" {
        return false;
    }
    let mut ttl = [0u16; 64];
    let tlen = GetWindowTextW(w, ttl.as_mut_ptr(), ttl.len() as i32);
    let tl = if tlen > 0 { String::from_utf16_lossy(&ttl[..tlen as usize]).to_lowercase() } else { String::new() };
    let exe = exe_of(w).to_lowercase();
    let is_toast_host = exe.ends_with("\\shellhost.exe") || exe.ends_with("\\shellexperiencehost.exe");
    let explicit_title = tl == "новое уведомление" || tl == "new notification";
    if explicit_title || (is_toast_host && tl == "desktopwindowxamlsource") {
        let mut r: RECT = zeroed();
        GetWindowRect(w, &mut r);
        let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let (ww, wh) = (r.right - r.left, r.bottom - r.top);
        // Only hide compact bottom-right toast popups (Action Center / Quick Settings are taller than ~520 px)
        if explicit_title || (ww > 0 && ww <= sc(540) && wh > 0 && wh <= sc(480) && r.right >= sw - sc(120) && r.bottom >= sh - sc(560)) {
            ShowWindowAsync(w, SW_HIDE);
            return true;
        }
    }
    false
}

unsafe fn sweep_windows_toasts() {
    unsafe extern "system" fn each(w: HWND, _: LPARAM) -> i32 {
        if IsWindowVisible(w) != 0 {
            hide_windows_toast_window(w);
        }
        1
    }
    EnumWindows(Some(each), 0);
}

unsafe extern "system" fn win_event(_: windows_sys::Win32::UI::Accessibility::HWINEVENTHOOK, ev: u32, w: HWND, id: i32, child: i32, _: u32, _: u32) {
    if id != 0 || child != 0 || w.is_null() {
        return; // only whole windows (not carets, cursors, parts of controls)
    }
    // Windows 11 XAML toast banners appear via EVENT_OBJECT_SHOW (0x8002) or EVENT_OBJECT_UNCLOAKED (0x8018)
    if matches!(ev, 0x8002 | 0x8018) && opt(Opt::Island) != 0 && opt(Opt::IslandHideToasts) != 0 {
        if hide_windows_toast_window(w) {
            return;
        }
    }
    if ev == 0x0003 {
        island::on_foreground_change(w);
    }
    if ev == 0x8001 || (ev == 0x8003 && IsWindowVisible(w) == 0) {
        sw_remove_window(w); // EVENT_OBJECT_DESTROY / HIDE (including apps that close to the tray)
    }
    let bar = BAR.load(Relaxed) as HWND;
    if bar.is_null() {
        return;
    }
    let known = || BTNS.with_borrow(|b| b.iter().any(|b| b.wins.contains(&w)));
    let top = || GetAncestor(w, GA_PARENT) == GetDesktopWindow();
    let relevant = match ev {
        0x0003 => {
            let mut pid = 0;
            GetWindowThreadProcessId(w, &mut pid);
            if w == GetForegroundWindow() { tray_foreground_changed(w, pid); }
            if pid == windows_sys::Win32::System::Threading::GetCurrentProcessId() { return; }
            island::wake(); // back on top of the newly active app at once
            fs_update(bar); // EVENT_SYSTEM_FOREGROUND: the active button and fullscreen may change
            if IsWindowVisible(bar) != 0 {
                refresh_lang();
            }
            true
        }
        0x8001 => known(),                                                   // destroyed: it can no longer be asked anything, but it may be one of ours
        0x800C => (uncombine() && known()) || (!known() && top()),            // title set: update labels or add a newly titled window
        _ => top() || known(),       // created, shown, hidden, cloaked, uncloaked, minimized, restored
    };
    if relevant && !WIN_DIRTY.replace(true) {
        SetTimer(bar, 8, 30, None);
    }
}

/// Hash of the window buttons, tray icons and system status.
unsafe fn view_sig() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    BTNS.with_borrow(|b| b.iter().for_each(|b| (b.pin, b.icon as usize, &b.title, b.wins.iter().map(|&w| (w as usize, IsIconic(w))).collect::<Vec<_>>()).hash(&mut h)));
    (uncombine(), GetForegroundWindow() as usize, BAT.get(), VOL.get(), WIFI.get(), INET.get(), EXPLORER_UP.load(Relaxed), clock_texts()).hash(&mut h);
    PINS.with_borrow(|pins| pins.iter().for_each(|p| (p.icon as usize, p.file_manager).hash(&mut h)));
    TAPPS.with_borrow(|t| t.iter().for_each(|x| (x.hwnd as usize, x.uid, x.icon as usize, x.hidden, &x.tip).hash(&mut h)));
    h.finish()
}

unsafe fn clock_texts() -> (String, String) {
    clock_texts_of(0x0400) // LOCALE_USER_DEFAULT
}
/// The time and the date as `locale` (an LCID) formats them: short time without seconds, short date.
unsafe fn clock_texts_of(locale: u32) -> (String, String) {
    let mut t: SYSTEMTIME = zeroed();
    GetLocalTime(&mut t);
    let (mut a, mut b) = ([0u16; 40], [0u16; 40]);
    let n = GetTimeFormatW(locale, 2, &t, null(), a.as_mut_ptr(), 40).max(1) as usize - 1; // TIME_NOSECONDS
    let m = GetDateFormatW(locale, 1, &t, null(), b.as_mut_ptr(), 40).max(1) as usize - 1; // DATE_SHORTDATE
    (String::from_utf16_lossy(&a[..n]), String::from_utf16_lossy(&b[..m]))
}

/// The side bar: the same layout as the bottom one, run along the height (top to bottom: gear, search, Start, pins and windows,
/// tray, system, clock), icons only.
unsafe fn paint_vert(dc: HDC, cr: RECT, fonts: [HFONT; 4]) {
    let [f_txt, f_small, f_glyph, f_bold] = fonts;
    let l = layout(cr.bottom);
    let fg = GetForegroundWindow();
    let (lft, rgt) = (sc(6), cr.right - sc(6));
    let cx = (lft + rgt) / 2;
    let left = i18n::style::side() == i18n::style::Side::Left;
    let hot = HOT.get();
    let active_bg = mix(pal().active, pal().accent, 0.12);
    let cell = |y: i32, len: i32| RECT { left: lft, top: y, right: rgt, bottom: y + len };

    paint_lead(dc, &l, hot, f_glyph, cell);

    BTNS.with_borrow(|btns| {
        for (i, b) in btns.iter().take(PRIMARY_N.get()).enumerate() {
            let y = l.btn_pos(i as i32);
            let r = cell(y, l.bw);
            let mid = y + l.bw / 2;
            let act = b.wins.contains(&fg);
            let att = !act && FLASH.with_borrow(|f| b.wins.iter().any(|w| f.contains(w))); // flashing: lit until it is activated
            let (th, ta, tp) = (hv(i as i32, hot == i as i32), hv(2000 + i as i32, act), press_t(i as i32));
            if th > 0.01 || ta > 0.01 || tp > 0.0 {
                fill(dc, r, mix(mix(mix(pal().bg, pal().hover, th), active_bg, ta), pal().accent, 0.5 * tp), sc(8));
            }
            if att {
                fill(dc, r, mix(pal().bg, pal().accent, 0.4), sc(8));
            }
            if i == 0 {
                let t = ((icon_sc(8) as f32) * (1.0 + 0.12 * th) * (1.0 - 0.2 * tp)) as i32;
                let g = sc(1).max(1);
                let tint = [mix(pal().accent, pal().text, 0.35), mix(pal().accent, pal().text, 0.15), mix(pal().accent, pal().text, 0.15), pal().accent];
                for (k, (dx, dy)) in [(-1, -1), (0, -1), (-1, 0), (0, 0)].into_iter().enumerate() {
                    let (px, py) = (cx + if dx < 0 { -t - g } else { g }, mid + if dy < 0 { -t - g } else { g });
                    fill(dc, RECT { left: px, top: py, right: px + t, bottom: py + t }, tint[k], sc(3));
                }
                continue;
            }
            let ic = match b.pin {
                Some(p) => PINS.with_borrow(|pins| pins.get(p).map_or(null_mut(), |p| p.icon)),
                None => b.icon,
            };
            let ic = if ic.is_null() { b.wins.first().map_or(ic, |&w| icon_of(w)) } else { ic }; // a pin whose icon failed to load (#91)
            // no pop-in: an icon is always drawn at the size it was loaded at (the 260 ms zoom read as "the icons
            // changed size when the app opened")
            let isz = (icon_px().min(l.bw - sc(6)) as f32 * (1.0 - 0.10 * tp)) as i32;
            if !ic.is_null() {
                DrawIconEx(dc, cx - isz / 2, mid - isz / 2, ic, isz, isz, 0, null_mut(), DI_NORMAL);
            }
            if !b.wins.is_empty() {
                // the running-app pill stands on the edge facing the screen's border
                let min = b.wins.iter().all(|&w| IsIconic(w) != 0);
                let pl = sc(6) + (sc(12) as f32 * ta) as i32;
                let col = if act || att { pal().accent } else if min { mix(pal().dim, pal().bg, 0.45) } else { pal().dim };
                let px = if left { sc(1) } else { cr.right - sc(4) };
                fill(dc, RECT { left: px, top: mid - pl / 2, right: px + sc(3), bottom: mid + pl / 2 }, col, sc(3));
            }
        }
    });

    fill(dc, RECT { left: cx - sc(9), top: l.apps.0 - sc(5), right: cx + sc(9), bottom: l.apps.0 - sc(5) + 1 }, pal().line, 0);

    glow(dc, TAPP, hot == TAPP, cell(l.apps.0, sc(24)), pal().bg, pal().hover, sc(8));
    let turn = ease(hv(TF_KEY, IsWindowVisible(TRAYFLY.get()) != 0));
    chevron(dc, cx, l.apps.0 + sc(12), icon_sc(5), if left { 90.0 } else { 270.0 } + 180.0 * turn, mix(pal().text, pal().accent, turn));
    SelectObject(dc, f_txt);
    let bar = bar_idx();
    TAPPS.with_borrow(|t| {
        for (k, &ix) in bar.iter().enumerate() {
            let (i, ti) = (k + 1, &t[ix]);
            let y = l.apps.0 + i as i32 * sc(24);
            glow(dc, TAPP + i as i32, hot == TAPP + i as i32, cell(y, sc(24)), pal().bg, pal().hover, sc(8));
            if !ti.icon.is_null() {
                let r = tray::main_icon_bounds(cr, y);
                let size = r.right - r.left;
                DrawIconEx(dc, r.left, r.top, ti.icon, size, size, 0, null_mut(), DI_NORMAL);
            }
        }
    });

    paint_power(dc, &l, hot, f_glyph, cell);
    glow(dc, LANG, hot == LANG, cell(l.sys.0, sc(SYS_LANG)), pal().bg, pal().hover, sc(8));
    let grp = cell(l.sys.0 + sc(SYS_LANG + 2), l.sys.1 - l.sys.0 - sc(SYS_LANG + 2));
    let (tg, pg) = (hv(SYS_GRP, matches!(hot, WIFI_I | VOL_I | BAT_I) || fly::is_open(fly::Kind::Quick)), press_t(WIFI_I).max(press_t(VOL_I)).max(press_t(BAT_I)));
    if tg > 0.01 || pg > 0.0 {
        fill(dc, grp, mix(mix(pal().bg, pal().hover, tg * 0.55), pal().accent, 0.25 * pg), sc(4));
    }
    SelectObject(dc, f_bold);
    LANG_LABEL.with_borrow(|label| text(dc, label, cell(l.sys.0, sc(SYS_LANG)), pal().text, DT_CENTER));
    let y0 = l.sys.0 + sc(SYS_LANG);
    net_icon(dc, cx, y0 + sc(SYS_WIFI) / 2, icon_sc(17), f_glyph);
    SelectObject(dc, f_glyph);
    let (vol, muted) = VOL.get();
    let vg = if muted || vol == 0 { "\u{E74F}" } else if vol < 34 { "\u{E993}" } else if vol < 67 { "\u{E994}" } else { "\u{E995}" };
    let y1 = y0 + sc(SYS_WIFI);
    text(dc, vg, cell(y1, sc(SYS_VOL)), if muted { BAD } else { pal().text }, DT_CENTER);
    let (pct, ac) = BAT.get();
    if pct >= 0 {
        let col = if ac { GOOD } else if pct <= 15 { BAD } else { pal().text };
        let (bw, bh) = (icon_sc(SYS_BAT_W), icon_sc(11));
        let (bx, by) = (cx - bw / 2 - sc(1), y1 + sc(SYS_VOL));
        fill(dc, RECT { left: bx, top: by, right: bx + bw, bottom: by + bh }, col, sc(4));
        fill(dc, RECT { left: bx + sc(1), top: by + sc(1), right: bx + bw - sc(1), bottom: by + bh - sc(1) }, mix(pal().bg, pal().hover, tg), sc(3));
        battery_level(dc, RECT { left: bx, top: by, right: bx + bw, bottom: by + bh }, pct, ac, col);
        fill(dc, RECT { left: bx + bw + sc(1), top: by + sc(3), right: bx + bw + sc(3), bottom: by + bh - sc(3) }, col, sc(1));
        if opt(Opt::NoBatPct) == 0 {
            SelectObject(dc, f_small);
            text(dc, &format!("{pct}%"), cell(y1 + sc(SYS_VOL + SYS_BAT_W + 8), sc(18)), pal().text, DT_CENTER);
        }
    }

    let cb = cell(l.clock.0, l.clock.1 - l.clock.0);
    glow(dc, CLOCK, hot == CLOCK || fly::is_open(fly::Kind::Cal), cb, pal().bg, pal().hover, sc(8));
    let (tm, dt) = clock_texts();
    if opt(Opt::NoDate) != 0 {
        SelectObject(dc, f_bold);
        text(dc, &tm, cb, pal().text, DT_CENTER);
    } else {
        let mid = (cb.top + cb.bottom) / 2;
        SelectObject(dc, f_bold);
        text(dc, &tm, RECT { left: cb.left, top: cb.top, right: cb.right, bottom: mid + sc(1) }, pal().text, DT_CENTER);
        SelectObject(dc, f_small);
        text(dc, &dt, RECT { left: cb.left, top: mid - sc(1), right: cb.right, bottom: cb.bottom }, mix(pal().dim, pal().text, 0.35), DT_CENTER);
    }
}

thread_local! {
    static BG: Cell<(HDC, HBITMAP, u64)> = const { Cell::new((null_mut(), null_mut(), 0)) }; // cached background layer and its key
    static FONTS: Cell<([HFONT; 4], u64)> = const { Cell::new(([null_mut(); 4], 0)) };
    static MONO_FONTS: Cell<([HFONT; 2], u64)> = const { Cell::new(([null_mut(); 2], 0)) };
}

fn key_of(v: impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    v.hash(&mut h);
    h.finish() | 1 // never 0, the "empty" key
}

/// True when the user opted into native Windows 11 DWM Acrylic blur on top of the theme.
pub(crate) fn acrylic_opt() -> bool {
    opt(Opt::Acrylic) != 0
}

/// True when the taskbar itself should composite with DWM Acrylic (opt-in Acrylic + opacity < 100%).
pub(crate) fn bar_uses_acrylic() -> bool {
    acrylic_opt() && bar_alpha() < 255 && !on_battery_eco()
}

/// Battery Eco: on battery power the GPU blur is dropped for a flat tint (A8-class APUs save real watts).
pub(crate) fn on_battery_eco() -> bool {
    opt(Opt::BatteryEco) != 0 && {
        let (pct, ac) = BAT.get();
        pct >= 0 && !ac
    }
}

/// The bar's background for this size, side and style, redrawn only when one of them changes.
unsafe fn bg_layer(wdc: HDC, cr: RECT) -> HDC {
    let h = cr.bottom;
    let p = pal();
    let acrylic = bar_uses_acrylic();
    let key = key_of((cr.right, h, vert(), at_top(), i18n::style::side() == i18n::style::Side::Left, style().light(), format!("{:?}", style()), [p.bg, p.text, p.line, p.accent], SCALE.get().to_bits(), acrylic));
    let (mut dc, mut bmp, k) = BG.get();
    if k == key && !dc.is_null() {
        return dc;
    }
    if dc.is_null() {
        dc = CreateCompatibleDC(wdc);
    }
    if !bmp.is_null() {
        DeleteObject(bmp);
    }
    bmp = CreateCompatibleBitmap(wdc, cr.right, h);
    SelectObject(dc, bmp); // the DC's first bitmap is the stock 1x1 one: nothing to give back
    BG.set((dc, bmp, key));
    if acrylic {
        // Clean, uniform flat surface (no gradient); DWM Acrylic provides the real frosted glass behind it.
        fill(dc, cr, pal().bg, 0);
    } else {
        // Original WinRust look: subtle top light catch + theme backdrop + hairline.
        let lit = mix(pal().bg, pal().text, 0.045);
        if vert() {
            fill(dc, cr, pal().bg, 0);
        } else {
            for y in 0..h {
                fill(dc, RECT { left: 0, top: y, right: cr.right, bottom: y + 1 }, mix(lit, pal().bg, (y as f32 / sc(18) as f32).min(1.0)), 0);
            }
        }
        winrust_common::style::backdrop(dc, cr, sc(100) as f32 / 100.0);
        if !rounded_bar() {
            if vert() {
                let x = if i18n::style::side() == i18n::style::Side::Left { cr.right - 1 } else { 0 };
                fill(dc, RECT { left: x, top: 0, right: x + 1, bottom: h }, pal().line, 0);
            } else {
                let edge = if at_top() { h - 1 } else { 0 };
                fill(dc, RECT { left: 0, top: edge, right: cr.right, bottom: edge + 1 }, pal().line, 0);
            }
        }
    }
    dc
}

fn bar_fonts_key(scale: f32, ui: &str, icon: &str, icon_size: u8) -> u64 {
    key_of((scale.to_bits(), ui, icon, icon_size))
}

/// The bar's four fonts, made again only when the scale, icon size or style's faces change.
unsafe fn bar_fonts() -> [HFONT; 4] {
    let icon_size = i18n::style::icon_size();
    let pct = match opt(Opt::FontPct) { 0 => 100, p => p as i32 }; // text only (#240)
    let compact = compact_bar();
    let acrylic = bar_uses_acrylic();
    let key = bar_fonts_key(SCALE.get(), ui_face(), winrust_common::style::icon_face(), icon_size) ^ pct as u64 ^ (u64::from(compact) << 16) ^ (u64::from(acrylic) << 17);
    let (fonts, k) = FONTS.get();
    if k == key {
        return fonts;
    }
    fonts.iter().filter(|f| !f.is_null()).for_each(|&f| {
        DeleteObject(f);
    });
    let (face, gface) = (wide(ui_face()), wide(winrust_common::style::icon_face()));
    // ClearType (5) on hinted Segoe UI keeps glyphs crisp and even at 11–13 px over Acrylic.
    let font = |f: &[u16], px: i32, wt: i32| CreateFontW(-sc(px), 0, 0, 0, wt, 0, 0, 0, 1, 0, 0, 5, 0, f.as_ptr());
    let (base_txt, base_sm, base_glyph) = if compact { (12, 11, 14.0) } else { (13, 12, 16.0) };
    let icon_px = (base_glyph * icon_size as f32 / 100.0).round() as i32;
    let fonts = [font(&face, base_txt * pct / 100, 400), font(&face, base_sm * pct / 100, 400), font(&gface, icon_px, 400), font(&face, base_txt * pct / 100, 600)];
    FONTS.set((fonts, key));
    fonts
}

/// Tabular monospace fonts (JetBrainsMono Nerd Font / Cascadia Mono / Consolas) for GlazeWM workspaces, clock, and layout indicator.
unsafe fn mono_fonts() -> [HFONT; 2] {
    let pct = match opt(Opt::FontPct) { 0 => 100, p => p as i32 };
    let compact = compact_bar();
    let face_name = winrust_common::style::mono_ui_face();
    let key = key_of((SCALE.get().to_bits(), face_name, pct, compact));
    let (fonts, k) = MONO_FONTS.get();
    if k == key {
        return fonts;
    }
    fonts.iter().filter(|f| !f.is_null()).for_each(|&f| {
        DeleteObject(f);
    });
    let face = wide(face_name);
    let font = |px: i32, wt: i32| CreateFontW(-sc(px), 0, 0, 0, wt, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
    let (base_m, base_sm) = if compact { (11, 10) } else { (12, 11) };
    let fonts = [font((base_m * pct / 100).max(10), 500), font((base_sm * pct / 100).max(9), 400)];
    MONO_FONTS.set((fonts, key));
    fonts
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

/// Applies or clears native Windows 11 DWM Acrylic blur behind a topmost/no-activate taskbar window.
pub(crate) unsafe fn set_acrylic(hwnd: HWND, enable: bool, bg_colorref: u32, opacity_pct: u8) {
    type SetWcaFn = unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> i32;
    let user32 = GetModuleHandleW(wide("user32.dll").as_ptr());
    if user32.is_null() {
        return;
    }
    let Some(proc_ptr) = GetProcAddress(user32, c"SetWindowCompositionAttribute".as_ptr() as *const u8) else {
        return;
    };
    let set_wca: SetWcaFn = core::mem::transmute(proc_ptr);
    let mut policy = if enable {
        // Map bar_opacity (30..=99) to crisp translucent Windows 11 Acrylic tint alpha (24..=185).
        // Win32 COLORREF is already 0x00BBGGRR, matching AccentPolicy's 0xAABBGGRR format.
        let tint_a = ((opacity_pct as u32 * 145) / 100).clamp(24, 185);
        AccentPolicy {
            accent_state: 4, // ACCENT_ENABLE_ACRYLICBLURBEHIND
            accent_flags: 2,
            gradient_color: (tint_a << 24) | (bg_colorref & 0x00FF_FFFF),
            animation_id: 0,
        }
    } else {
        AccentPolicy {
            accent_state: 0, // ACCENT_DISABLED
            accent_flags: 0,
            gradient_color: 0,
            animation_id: 0,
        }
    };
    let mut data = WindowCompositionAttribData {
        attrib: 19, // WCA_ACCENT_POLICY
        pv_data: (&mut policy as *mut AccentPolicy).cast(),
        cb_data: size_of::<AccentPolicy>(),
    };
    set_wca(hwnd, &mut data);
}

/// Configures either opt-in Windows 11 DWM Acrylic or WinRust's original WS_EX_LAYERED opacity mode.
unsafe fn layer(hwnd: HWND, per_pixel: bool, acrylic: bool) {
    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    if acrylic {
        // Non-layered window enables GPU-composited DWM Acrylic + hardware rounded corners + fast BitBlt.
        if ex & (WS_EX_LAYERED as isize) != 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as isize));
        }
        let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let dark: i32 = i32::from(!style().light());
        let _ = DwmSetWindowAttribute(hwnd, 20, &dark as *const i32 as _, 4); // DWMWA_USE_IMMERSIVE_DARK_MODE
        let corner: i32 = if rounded_bar() { 2 } else { 1 }; // DWMWCP_ROUND / DWMWCP_DONOTROUND
        let _ = DwmSetWindowAttribute(hwnd, 33, &corner as *const i32 as _, 4); // DWMWA_WINDOW_CORNER_PREFERENCE
        let border: u32 = if rounded_bar() { pal().line } else { 0xFFFF_FFFE }; // subtle Fluent rim / DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(hwnd, 34, &border as *const u32 as _, 4); // DWMWA_BORDER_COLOR
        set_acrylic(hwnd, true, pal().bg, i18n::style::bar_opacity());
    } else {
        // Clear any DWM Acrylic first, then apply WinRust's original layered-window path.
        set_acrylic(hwnd, false, pal().bg, 100);
        let zero_m = MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 0, cyBottomHeight: 0 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &zero_m);
        let corner: i32 = if rounded_bar() { 2 } else { 1 };
        let _ = DwmSetWindowAttribute(hwnd, 33, &corner as *const i32 as _, 4);
        let no_border: u32 = 0xFFFF_FFFE;
        let _ = DwmSetWindowAttribute(hwnd, 34, &no_border as *const u32 as _, 4);
        let has_layered = ex & (WS_EX_LAYERED as isize) != 0;
        let has_lwa = has_layered && GetLayeredWindowAttributes(hwnd, null_mut(), null_mut(), null_mut()) != 0;
        if !has_layered || has_lwa == per_pixel {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as isize));
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED as isize));
        }
        if !per_pixel {
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        }
    }
    InvalidateRect(hwnd, null(), 0);
}

/// Original WinRust premultiplied pixel: fades untouched background to `a` while drawn foreground stays solid.
fn composite_pixel(bg: u32, fg: u32, a: u8) -> u32 {
    let (rgb, fa, a) = (fg & 0x00FF_FFFF, fg >> 24, a as u32);
    if fa == 0 {
        if rgb != bg {
            return 0xFF00_0000 | rgb;
        }
        let ch = |s: u32| (((bg >> s) & 255) * a / 255) << s;
        return (a << 24) | ch(16) | ch(8) | ch(0);
    }
    fg
}

/// The bar's back buffer. For Acrylic compositing it is a 32-bit DIB whose pixels `present` unmixes into premultiplied alpha.
pub(crate) unsafe fn back_buffer(wdc: HDC, w: i32, h: i32, per_pixel: bool) -> (HBITMAP, *mut u32) {
    if !per_pixel {
        return (CreateCompatibleBitmap(wdc, w, h), null_mut());
    }
    let mut bmi: BITMAPINFO = zeroed();
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    (bmi.bmiHeader.biWidth, bmi.bmiHeader.biHeight) = (w.max(1), -h.max(1));
    (bmi.bmiHeader.biPlanes, bmi.bmiHeader.biBitCount) = (1, 32);
    let mut bits = null_mut();
    let bmp = CreateDIBSection(wdc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    (bmp, bits as *mut u32)
}

/// The background alone, taken before anything is drawn over it; empty when opaque.
pub(crate) unsafe fn background(bits: *mut u32, w: i32, h: i32) -> Vec<u32> {
    if bits.is_null() {
        return Vec::new();
    }
    GdiFlush();
    let px = std::slice::from_raw_parts_mut(bits, (w.max(1) * h.max(1)) as usize);
    px.iter_mut().for_each(|p| *p &= 0x00FF_FFFF);
    px.to_vec()
}

/// Porter-Duff color unmixing against flat `bg`: recovers clean premultiplied BGRA over transparent DWM Acrylic glass.
/// - Untouched background pixels (`fg == bg`) become `0x00000000` (100% uniform hardware Acrylic blur).
/// - Subtle hover/active/widget pills become silky translucent Fluent glass highlights instead of opaque cutouts.
/// - Anti-aliased text and icons keep exact per-pixel coverage with zero halos.
pub(crate) fn unmix_pixel(bg: u32, fg: u32) -> u32 {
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

/// Puts the back buffer on screen: plain copy when opaque, Porter-Duff unmixed BGRA over DWM Acrylic,
/// or original WinRust per-pixel UpdateLayeredWindow when Acrylic is off.
pub(crate) unsafe fn present(hwnd: HWND, wdc: HDC, dc: HDC, bits: *mut u32, bg: &[u32], cr: RECT, alpha: u8) -> bool {
    present_mode(hwnd, wdc, dc, bits, bg, cr, alpha, bar_uses_acrylic())
}

pub(crate) unsafe fn present_mode(hwnd: HWND, wdc: HDC, dc: HDC, bits: *mut u32, bg: &[u32], cr: RECT, alpha: u8, acrylic: bool) -> bool {
    if bits.is_null() {
        return BitBlt(wdc, 0, 0, cr.right, cr.bottom, dc, 0, 0, SRCCOPY) != 0;
    }
    GdiFlush();
    let px = std::slice::from_raw_parts_mut(bits, bg.len());
    if acrylic {
        px.iter_mut().zip(bg).for_each(|(p, &b)| *p = unmix_pixel(b, *p));
        BitBlt(wdc, 0, 0, cr.right, cr.bottom, dc, 0, 0, SRCCOPY) != 0
    } else {
        px.iter_mut().zip(bg).for_each(|(p, &b)| *p = composite_pixel(b, *p, alpha));
        let size = SIZE { cx: cr.right, cy: cr.bottom };
        let from = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        UpdateLayeredWindow(hwnd, null_mut(), null(), &size, dc, &from, 0, &blend, ULW_ALPHA) != 0
    }
}

/// The background's alpha for the chosen bar opacity.
pub(crate) fn bar_alpha() -> u8 {
    (255 * i18n::style::bar_opacity() as u32 / 100) as u8
}

unsafe fn paint(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let wdc = BeginPaint(hwnd, &mut ps);
    let mut cr: RECT = zeroed();
    GetClientRect(hwnd, &mut cr);
    let h = cr.bottom;
    BUSY.set(false);
    let alpha = bar_alpha();
    let dc = CreateCompatibleDC(wdc);
    let (bmp, bits) = back_buffer(wdc, cr.right, h, alpha < 255);
    let old = SelectObject(dc, bmp);
    // the background is uniform flat pal().bg; draw the crisp 1px Fluent edge hairline after snapshotting `bg`
    // so it unmixes cleanly as a subtle translucent glass rim over Acrylic.
    BitBlt(dc, 0, 0, cr.right, h, bg_layer(wdc, cr), 0, 0, SRCCOPY);
    let bg = background(bits, cr.right, h);
    if bar_uses_acrylic() && !rounded_bar() {
        if vert() {
            let x = if i18n::style::side() == i18n::style::Side::Left { cr.right - 1 } else { 0 };
            fill(dc, RECT { left: x, top: 0, right: x + 1, bottom: h }, pal().line, 0);
        } else {
            let edge = if at_top() { h - 1 } else { 0 };
            fill(dc, RECT { left: 0, top: edge, right: cr.right, bottom: edge + 1 }, pal().line, 0);
        }
    }
    SetBkMode(dc, TRANSPARENT as i32);
    let [f_txt, f_small, f_glyph, f_bold] = bar_fonts();
    let of = SelectObject(dc, f_txt);

    'horiz: {

    if vert() {
        paint_vert(dc, cr, [f_txt, f_small, f_glyph, f_bold]);
        break 'horiz;
    }
    let l = layout(cr.right);
    SetPropW(hwnd, wide("WinRustTrayLeft").as_ptr(), l.apps.0 as isize as HANDLE); // audio_tray docks left of ^ to the pixel
    let fg = GetForegroundWindow();
    let compact = compact_bar();
    let pad_y = if compact { sc(2) } else { sc(4) };
    let (top, bot) = (pad_y, h - pad_y);
    let mid = (top + bot) / 2;
    let cell = |x: i32, w: i32| RECT { left: x, top, right: x + w, bottom: bot };
    // a button being dragged follows the pointer (drawn last, on top); the others glide to their slots
    let dragging = BUTTON_DRAG.with_borrow(|d| d.as_ref().filter(|d| d.moved).map(|d| (d.button.clone(), d.cur_x - d.grab)));
    let hot = if dragging.is_some() { -1 } else { HOT.get() };
    let active_bg = mix(pal().bg, pal().accent, 0.22); // soft translucent accent tint matching GlazeWM strip
    let [f_mono, f_mono_sm] = mono_fonts();

    paint_lead(dc, &l, hot, f_glyph, cell);
    glaze::paint_strip(dc, l.glaze_x, top, bot, hot, f_mono, f_mono_sm);

    // Start, pinned apps, open windows (center)
    SelectObject(dc, f_txt);
    BTNS.with_borrow(|btns| {
        let n = if glaze_minimal() { btns.len().min(1) } else { btns.len().min(PRIMARY_N.get()) };
        let keys: Vec<Option<DragButton>> = (0..n).map(|i| if i == 0 { None } else { key_for_button(&btns[i]) }).collect();
        let mut order: Vec<usize> = (0..n).collect();
        if let Some((d, _)) = &dragging {
            if let Some(p) = keys.iter().position(|k| k.as_ref() == Some(d)) { order.remove(p); order.push(p); }
        }
        for i in order {
            let b = &btns[i];
            let lifted = dragging.as_ref().is_some_and(|(d, _)| keys[i].as_ref() == Some(d));
            let x = if lifted {
                let x = dragging.as_ref().map_or(0, |d| d.1).clamp(l.x0, (l.apps.0 - l.bw).max(l.x0));
                SLIDE.with_borrow_mut(|v| if let Some(e) = v.iter_mut().find(|(k, _)| Some(k) == keys[i].as_ref()) { e.1 = x as f32 }); // dropping glides from here
                x
            } else if i == 0 { l.btn_pos(0) } else { slide_x(&keys[i], l.btn_pos(i as i32)) };
            let bw = l.btn_width(i as i32);
            let r = RECT { left: x, top, right: x + bw, bottom: bot };
            let labeled = show_labels() && i > 0 && !b.wins.is_empty() && bw > l.bw + sc(16);
            let act = b.wins.contains(&fg);
            let att = !act && FLASH.with_borrow(|f| b.wins.iter().any(|w| f.contains(w))); // flashing: lit until it is activated
            let (th, ta, tp) = (if lifted { 1.0 } else { hv(i as i32, hot == i as i32) }, hv(2000 + i as i32, act), press_t(i as i32));
            if th > 0.01 || ta > 0.01 || tp > 0.0 {
                let base = if labeled { mix(pal().bg, pal().text, 0.05) } else { pal().bg };
                fill(dc, r, mix(mix(mix(base, pal().hover, th * 0.55), active_bg, ta * 0.75), pal().accent, 0.25 * tp), sc(4));
            } else if labeled {
                fill(dc, r, mix(pal().bg, pal().text, 0.05), sc(4));
            }
            if att {
                fill(dc, r, mix(pal().bg, pal().accent, 0.35), sc(4));
            }
            if i == 0 {
                // Windows logo in four tiles, lit from the top left; grows a little on hover, squeezes on click
                let tile_base = if compact { 6 } else { 8 };
                let t = ((icon_sc(tile_base) as f32) * (1.0 + 0.12 * th) * (1.0 - 0.2 * tp)) as i32;
                let (g, cx) = (sc(1).max(1), (r.left + r.right) / 2);
                let tint = [mix(pal().accent, pal().text, 0.35), mix(pal().accent, pal().text, 0.15), mix(pal().accent, pal().text, 0.15), pal().accent];
                for (k, (dx, dy)) in [(-1, -1), (0, -1), (-1, 0), (0, 0)].into_iter().enumerate() {
                    let (px, py) = (cx + if dx < 0 { -t - g } else { g }, mid + if dy < 0 { -t - g } else { g });
                    fill(dc, RECT { left: px, top: py, right: px + t, bottom: py + t }, tint[k], sc(if compact { 2 } else { 3 }));
                }
                continue;
            }
            let ic = match b.pin {
                Some(p) => PINS.with_borrow(|pins| pins.get(p).map_or(null_mut(), |p| p.icon)),
                None => b.icon,
            };
            let ic = if ic.is_null() { b.wins.first().map_or(ic, |&w| icon_of(w)) } else { ic }; // a pin whose icon failed to load (#91)
            if labeled {
                let isz = (icon_px().min(labeled_icon_cap()).min((bot - top - sc(if compact { 4 } else { 8 })).max(sc(12))) as f32 * (1.0 - 0.10 * tp)) as i32;
                let ix = x + sc(8);
                if !ic.is_null() {
                    DrawIconEx(dc, ix, mid - isz / 2 - sc(1) - (sc(1) as f32 * th) as i32, ic, isz, isz, 0, null_mut(), DI_NORMAL);
                }
                let min = b.wins.iter().all(|&w| IsIconic(w) != 0);
                let tc = if act || att { pal().text } else if min { mix(pal().dim, pal().text, 0.3) } else { mix(pal().text, pal().dim, 0.15) };
                text(dc, &b.title, RECT { left: ix + isz + sc(6), top, right: x + bw - sc(8), bottom: bot - sc(2) }, tc, DT_LEFT);
                let pw = sc(8) + (sc(16) as f32 * ta) as i32;
                let (py, ph) = if compact { (bot - sc(2), sc(2).max(1)) } else { (bot - sc(4), sc(3)) };
                let col = if act || att { pal().accent } else if min { mix(pal().dim, pal().bg, 0.45) } else { pal().dim };
                fill(dc, RECT { left: x + (bw - pw) / 2, top: py, right: x + (bw + pw) / 2, bottom: py + ph }, col, ph);
            } else {
                // squeezes a little on click, lifts a pixel on hover; the size itself never changes
                let isz = (icon_px().min(bw - sc(6)).min((bot - top - sc(if compact { 6 } else { 4 })).max(sc(12))) as f32 * (1.0 - 0.10 * tp)) as i32;
                let y_shift = if compact { sc(1) } else { sc(2) };
                if !ic.is_null() {
                    DrawIconEx(dc, x + (bw - isz) / 2, mid - isz / 2 - y_shift - (sc(1) as f32 * th) as i32, ic, isz, isz, 0, null_mut(), DI_NORMAL);
                }
                if !b.wins.is_empty() {
                    let min = b.wins.iter().all(|&w| IsIconic(w) != 0);
                    let pw = sc(6) + (sc(12) as f32 * ta) as i32; // the running-app pill stretches when its window is active
                    let (py, ph) = if compact { (bot - sc(2), sc(2).max(1)) } else { (bot - sc(4), sc(3)) };
                    let col = if act || att { pal().accent } else if min { mix(pal().dim, pal().bg, 0.45) } else { pal().dim };
                    fill(dc, RECT { left: x + (bw - pw) / 2, top: py, right: x + (bw + pw) / 2, bottom: py + ph }, col, ph);
                    if b.wins.len() > 1 {
                        // a second, shorter pill: more than one window behind this button
                        fill(dc, RECT { left: x + (bw + pw) / 2 + sc(2), top: py, right: x + (bw + pw) / 2 + sc(5), bottom: py + ph }, col, ph);
                    }
                }
            }
        }
        SLIDE.with_borrow_mut(|v| v.retain(|(k, _)| keys.iter().any(|x| x.as_ref() == Some(k)))); // closed windows leave no entry
    });

    // Subtle 1 px hairlines cleanly centered between tray | system | clock (no floating line left of ^)
    let sep_h = if compact { sc(6) } else { sc(8) };
    let sep_c = mix(pal().bg, pal().text, 0.12);
    let sep_sys = if l.wid.0 < l.sys.0 { l.sys.0 - sc(2) } else { (l.apps.1 + l.sys.0) / 2 };
    fill(dc, RECT { left: sep_sys, top: mid - sep_h, right: sep_sys + 1, bottom: mid + sep_h }, sep_c, 0);
    let sep_clk = (l.sys.1 + l.clock.0) / 2;
    fill(dc, RECT { left: sep_clk, top: mid - sep_h, right: sep_clk + 1, bottom: mid + sep_h }, sep_c, 0);

    // tray apps
    glow(dc, TAPP, hot == TAPP, cell(l.apps.0, sc(24)), pal().bg, pal().hover, sc(8));
    SelectObject(dc, f_glyph);
    let open_tf = IsWindowVisible(TRAYFLY.get()) != 0;
    let turn = ease(hv(TF_KEY, open_tf)); // the chevron turns over as the flyout opens, and back
    let cc = cell(l.apps.0, sc(24));
    chevron(dc, (cc.left + cc.right) / 2, mid, icon_sc(5), if at_top() { 180.0 } else { 0.0 } + 180.0 * turn, mix(pal().text, pal().accent, turn));
    SelectObject(dc, f_txt);
    let bar = bar_idx();
    TAPPS.with_borrow(|t| {
        for (k, &ix) in bar.iter().enumerate() {
            let (i, ti) = (k + 1, &t[ix]);
            let x = l.apps.0 + i as i32 * sc(24);
            glow(dc, TAPP + i as i32, hot == TAPP + i as i32, cell(x, sc(24)), pal().bg, pal().hover, sc(8));
            if !ti.icon.is_null() {
                let r = tray::main_icon_bounds(cr, x);
                let size = r.right - r.left;
                DrawIconEx(dc, r.left, r.top, ti.icon, size, size, 0, null_mut(), DI_NORMAL);
            }
        }
    });

    widgets::paint(dc, l.wid.0, top, bot);
    // system group: language on its own, then one pill for wifi + volume + battery (like Windows 11: they open one panel)
    paint_power(dc, &l, hot, f_glyph, |s, len| RECT { left: s, top, right: s + len, bottom: bot });
    let tb = RECT { left: l.sys.0, top, right: l.sys.1, bottom: bot };
    glow(dc, LANG, hot == LANG, cell(tb.left, sc(SYS_LANG)), pal().bg, pal().hover, sc(8));
    let grp = RECT { left: tb.left + sc(SYS_LANG + 2), top, right: tb.right, bottom: bot };
    let (tg, pg) = (hv(SYS_GRP, matches!(hot, WIFI_I | VOL_I | BAT_I) || fly::is_open(fly::Kind::Quick)), press_t(WIFI_I).max(press_t(VOL_I)).max(press_t(BAT_I)));
    if tg > 0.01 || pg > 0.0 {
        fill(dc, grp, mix(mix(pal().bg, pal().hover, tg * 0.55), pal().accent, 0.25 * pg), sc(4));
    }
    let x = tb.left + sc(SYS_LANG);
    SelectObject(dc, f_mono);
    LANG_LABEL.with_borrow(|label| text(dc, label, cell(tb.left, sc(SYS_LANG)), pal().text, DT_CENTER));
    net_icon(dc, x + sc(SYS_WIFI) / 2, mid, icon_sc(17), f_glyph);
    SelectObject(dc, f_glyph);
    let (vol, muted) = VOL.get();
    let vg = if muted || vol == 0 { "\u{E74F}" } else if vol < 34 { "\u{E993}" } else if vol < 67 { "\u{E994}" } else { "\u{E995}" };
    let xv = x + sc(SYS_WIFI);
    text(dc, vg, cell(xv, sc(SYS_VOL)), if muted { BAD } else { pal().text }, DT_CENTER);
    let (pct, ac) = BAT.get();
    if pct >= 0 {
        let x = xv + sc(SYS_VOL);
        let col = if ac { GOOD } else if pct <= 15 { BAD } else { pal().text };
        let (bw, bh) = (icon_sc(SYS_BAT_W), icon_sc(11));
        let by = mid - bh / 2;
        fill(dc, RECT { left: x, top: by, right: x + bw, bottom: by + bh }, col, sc(4)); // outline
        fill(dc, RECT { left: x + sc(1), top: by + sc(1), right: x + bw - sc(1), bottom: by + bh - sc(1) }, mix(pal().bg, pal().hover, tg), sc(3));
        battery_level(dc, RECT { left: x, top: by, right: x + bw, bottom: by + bh }, pct, ac, col);
        fill(dc, RECT { left: x + bw + sc(1), top: by + sc(3), right: x + bw + sc(3), bottom: by + bh - sc(3) }, col, sc(1)); // terminal nub
        if opt(Opt::NoBatPct) == 0 {
            SelectObject(dc, f_txt);
            text(dc, &format!("{pct}%"), cell(x + bw + sc(8), sc(SYS_BAT_PCT)), pal().text, DT_LEFT);
        }
    }

    // Tabular monospace clock (JetBrainsMono Nerd Font): crisp, aligned digits in both 28 px compact and standard height
    let cb = cell(l.clock.0, l.clock.1 - l.clock.0);
    glow(dc, CLOCK, hot == CLOCK || fly::is_open(fly::Kind::Cal), cb, pal().bg, pal().hover, sc(8));
    let (tm, dt) = clock_texts();
    if opt(Opt::NoDate) != 0 {
        SelectObject(dc, f_mono);
        text(dc, &tm, cb, pal().text, DT_CENTER);
    } else if compact {
        let tw = text_size(dc, f_mono, &tm).0;
        let dw = text_size(dc, f_mono_sm, &dt).0;
        let gap = sc(6);
        let x0 = cb.left + ((cb.right - cb.left) - (tw + gap + dw)) / 2;
        SelectObject(dc, f_mono);
        text(dc, &tm, RECT { left: x0, top: cb.top, right: x0 + tw, bottom: cb.bottom }, pal().text, DT_LEFT);
        SelectObject(dc, f_mono_sm);
        text(dc, &dt, RECT { left: x0 + tw + gap, top: cb.top, right: x0 + tw + gap + dw, bottom: cb.bottom }, mix(pal().dim, pal().text, 0.35), DT_LEFT);
    } else {
        SelectObject(dc, f_mono);
        text(dc, &tm, RECT { left: cb.left, top: cb.top, right: cb.right, bottom: mid + sc(1) }, pal().text, DT_CENTER);
        SelectObject(dc, f_mono_sm);
        text(dc, &dt, RECT { left: cb.left, top: mid - sc(1), right: cb.right, bottom: cb.bottom }, mix(pal().dim, pal().text, 0.35), DT_CENTER);
    }
    }

    present(hwnd, wdc, dc, bits, &bg, cr, alpha);
    SelectObject(dc, of);
    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
    if BUSY.get() {
        SetTimer(hwnd, 4, 16, None); // next animation frame
    } else {
        KillTimer(hwnd, 4);
    }
    // the charging bars move: a repaint per step, only while charging
    let (pct, ac) = BAT.get();
    if ac && (0..100).contains(&pct) {
        SetTimer(hwnd, 9, CHARGE_STEP_MS as u32, None);
    } else {
        KillTimer(hwnd, 9);
    }
    EndPaint(hwnd, &ps);
}

// ---------- input ----------

/// Presses the keys in order, releases them in reverse (e.g. Win+A).
unsafe fn keys(vks: &[u16]) {
    let send = |vk: u16, up: bool| {
        let mut i: INPUT = zeroed();
        i.r#type = INPUT_KEYBOARD;
        i.Anonymous.ki.wVk = vk;
        i.Anonymous.ki.dwFlags = if up { KEYEVENTF_KEYUP } else { 0 };
        SendInput(1, &i, size_of::<INPUT>() as i32);
    };
    vks.iter().for_each(|&v| send(v, false));
    vks.iter().rev().for_each(|&v| send(v, true));
}

/// Releases a Win key with an unassigned key tap before it (so no Start opens): one SendInput call, so no real key lands in
/// between. false = Windows took nothing or only a part.
unsafe fn win_release(vk: u16) -> bool {
    let key = |vk: u16, flags: u32| {
        let mut i: INPUT = zeroed();
        i.r#type = INPUT_KEYBOARD;
        i.Anonymous.ki.wVk = vk;
        i.Anonymous.ki.dwFlags = flags;
        i
    };
    let v = [key(0xE8, 0), key(0xE8, KEYEVENTF_KEYUP), key(vk, KEYEVENTF_KEYUP | KEYEVENTF_EXTENDEDKEY)];
    SendInput(v.len() as u32, v.as_ptr(), size_of::<INPUT>() as i32) == v.len() as u32
}

/// WM_CLOSE. A window of an elevated app ignores it from our normal-rights process (UIPI), so then
/// ask for admin once (UAC) and let an elevated taskkill send the close request.
unsafe fn close_window(w: HWND) {
    if PostMessageW(w, WM_CLOSE, 0, 0) == 0 {
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, &mut pid);
        ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide("taskkill.exe").as_ptr(), wide(&format!("/PID {pid}")).as_ptr(), null(), SW_HIDE);
    }
}

struct LnkDetails {
    target: String,
    args: String,
    work_dir: String,
    aumid: String,
    runas: bool,
}

/// Reads target path, arguments, working directory, RunAs flag, and (when needed) AUMID from a `.lnk` in a single COM load.
unsafe fn read_lnk_details(lnk: &[u16]) -> Option<LnkDetails> {
    use windows::Win32::UI::Shell::IShellLinkDataList;
    let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
    sl.cast::<IPersistFile>().ok()?.Load(PCWSTR(lnk.as_ptr()), STGM(0)).ok()?;
    let mut b = [0u16; 520];
    let target = if sl.GetPath(&mut b, null_mut(), 0).is_ok() {
        expand_env(&wstr_of(&b))
    } else {
        String::new()
    };
    b.fill(0);
    let args = if sl.GetArguments(&mut b).is_ok() {
        expand_env(&wstr_of(&b))
    } else {
        String::new()
    };
    b.fill(0);
    let work_dir = if sl.GetWorkingDirectory(&mut b).is_ok() {
        expand_env(&wstr_of(&b))
    } else {
        String::new()
    };
    // SLDF_RUNAS_USER (0x2000): keep shortcuts configured "Run as administrator" on the ShellExecute/explorer path.
    let runas = sl.cast::<IShellLinkDataList>().ok().and_then(|d| d.GetFlags().ok()).is_some_and(|f| f & 0x2000 != 0);
    let aumid = if target.is_empty() { lnk_aumid(lnk) } else { String::new() };
    Some(LnkDetails { target, args, work_dir, aumid, runas })
}

/// Extracts the executable path from a Windows shell command line like `"C:\Users\1\Downloads\arke.exe" "%1"`.
fn parse_shell_command_exe(cmd: &str) -> Option<String> {
    let s = cmd.trim();
    if s.is_empty() {
        return None;
    }
    let exe = if let Some(rest) = s.strip_prefix('"') {
        rest.split('"').next()?
    } else {
        s.split_whitespace().next()?
    };
    let expanded = expand_env(exe.trim());
    (!expanded.is_empty()).then_some(expanded)
}

/// Reads the user's custom third-party file manager (e.g. Arke, Files, OneCommander) registered under
/// `HKCU\Software\Classes\Folder\shell\open\command`, returning its `.exe` path if present and not Explorer.
unsafe fn custom_folder_handler() -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW};
    let sub = wide(r"Software\Classes\Folder\shell\open\command");
    let mut buf = [0u16; 520];
    let mut bytes = (buf.len() * 2) as u32;
    let ok = RegGetValueW(
        HKEY_CURRENT_USER,
        sub.as_ptr(),
        null(),
        RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
        null_mut(),
        buf.as_mut_ptr() as *mut _,
        &mut bytes,
    );
    if ok != 0 {
        return None;
    }
    let cmd = wstr_of(&buf);
    let exe = parse_shell_command_exe(&cmd)?;
    if !i18n::files::windows_explorer(&exe)
        && exe.to_ascii_lowercase().ends_with(".exe")
        && std::path::Path::new(&exe).is_file()
    {
        Some(exe)
    } else {
        None
    }
}

/// App id of the Store app a target exe points into (its package folder), None for anything else.
unsafe fn msix_app_id_for_target(target: &str) -> Option<String> {
    let (family, _) = msix_family(&target.to_lowercase())?;
    let prefix = format!("{family}!").to_lowercase();
    fly::apps_folder().into_iter().map(|a| a.1).find(|id| id.to_lowercase().starts_with(&prefix))
}

/// Starts a Store app by its app id. false = it did not start (the caller falls back to explorer).
unsafe fn activate_app(aumid: &str) -> bool {
    use windows::Win32::UI::Shell::{ACTIVATEOPTIONS, ApplicationActivationManager, IApplicationActivationManager};
    CoCreateInstance::<_, IApplicationActivationManager>(&ApplicationActivationManager, None, CLSCTX_ALL)
        .and_then(|m| m.ActivateApplication(PCWSTR(wide(aumid).as_ptr()), PCWSTR::null(), ACTIVATEOPTIONS(0)))
        .is_ok()
}

/// Opens a file, shortcut, URI or program with the desktop user's normal token: the bar itself may run elevated (see the
/// launcher), and everything started from it must not inherit that.
unsafe fn open(path: &[u16]) {
    let n = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    let p = String::from_utf16_lossy(&path[..n]);
    // the bar never takes the foreground (WS_EX_NOACTIVATE), so what it starts (via explorer / runas) may not come to the
    // front either; it did get the click, which lets it hand that right on (#207)
    AllowSetForegroundWindow(u32::MAX); // ASFW_ANY
    if winrust_common::open_this_pc(&p) {
        return;
    }
    let p_low = p.to_lowercase();
    if p_low.starts_with("ms-settings:") {
        return winrust_common::settings::open(&p); // needs Explorer as shell: it is started for the time Settings is open
    }
    if let Some(exe) = file_manager::replacement() && let Some(target) = file_manager::target(&p, &exe) {
        target.launch(&exe, false);
        return;
    }
    if p_low.ends_with(".lnk") {
        bump(&p);
        if let Some(d) = read_lnk_details(path) {
            // File Explorer pin with a custom third-party folder handler (e.g. Arke): launch directly without explorer.exe relay.
            let is_explorer_pin = i18n::files::windows_explorer(&d.target)
                || (d.target.is_empty() && d.aumid.eq_ignore_ascii_case("microsoft.windows.explorer"));
            if is_explorer_pin && d.args.trim().is_empty() {
                if let Some(handler) = custom_folder_handler() {
                    if winrust_common::launch::program_with_args(&handler, "", None) {
                        return;
                    }
                }
            }
            // Store (MSIX) apps: activate via ApplicationActivationManager.
            if !d.target.is_empty() && msix_app_id_for_target(&d.target).is_some_and(|id| activate_app(&id)) {
                return;
            }
            // Direct .lnk -> .exe launch via CreateProcessWithTokenW (~10 ms instead of spawning explorer.exe).
            if !d.runas
                && !d.target.is_empty()
                && !i18n::files::windows_explorer(&d.target)
                && d.target.to_ascii_lowercase().ends_with(".exe")
                && std::path::Path::new(&d.target).is_file()
            {
                let wd = (!d.work_dir.is_empty()).then_some(d.work_dir.as_str());
                if winrust_common::launch::program_with_args(&d.target, &d.args, wd) {
                    return;
                }
            }
            // Shortcut to a directory when a custom folder handler (e.g. Arke) is registered.
            if !d.target.is_empty() && std::path::Path::new(&d.target).is_dir() {
                if let Some(handler) = custom_folder_handler() {
                    if winrust_common::launch::program_with_args(&handler, &format!("\"{}\"", d.target), None) {
                        return;
                    }
                }
            }
        }
    } else {
        if p_low.starts_with(r"shell:appsfolder\") && activate_app(&p[r"shell:appsfolder\".len()..]) {
            return;
        }
        // A program is a path to Explorer, and Explorer is not the shell on a WinRust machine: launch directly.
        if winrust_common::launch::is_program(&p) {
            winrust_common::launch::program(&p);
            return;
        }
        // Directory path with a custom folder handler (e.g. Arke): open directly without spawning explorer.exe.
        if std::path::Path::new(&p).is_dir() {
            if let Some(handler) = custom_folder_handler() {
                if winrust_common::launch::program_with_args(&handler, &format!("\"{p}\""), None) {
                    return;
                }
            }
        }
    }
    // Everything else (RunAs shortcuts, documents, URIs, shell namespaces) through explorer.exe -> ShellExecuteW fallback.
    if Command::new("explorer.exe").arg(&p).spawn().is_err() {
        ShellExecuteW(null_mut(), wide("open").as_ptr(), wide(&p).as_ptr(), null(), null(), SW_SHOWNORMAL);
    }
}

/// Starts the disk cleaner (rs-du, installed next to the task manager) elevated: it reads the raw volume.
/// Right-click menu of an app button, like the Windows taskbar's jump list: pin / unpin, close, end process.
fn wstr_of(w: &[u16]) -> String {
    String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(w.len())])
}

/// "1 окно", "3 окна", "5 окон"; "1 window", "2 windows"; "3 个窗口" (no plural in Chinese).
fn windows_ru(n: usize) -> String {
    use i18n::Lang;
    let w = match lang!() {
        Lang::En | Lang::Cs => if n == 1 { "window" } else { "windows" },
        Lang::Pt => if n == 1 { "janela" } else { "janelas" },
        Lang::Ja => "ウィンドウ",
        Lang::Zh => "个窗口",
        Lang::ZhTw => "個視窗",
        Lang::Tr => "pencere",
        Lang::Ko => "개 창",
        Lang::Fr => if n == 1 { "fenêtre" } else { "fenêtres" },
        Lang::De => "Fenster",
        Lang::Es => if n == 1 { "ventana" } else { "ventanas" },
        Lang::Ru => match (n % 10, n % 100) {
            (1, x) if x != 11 => "окно",
            (2..=4, x) if !(12..=14).contains(&x) => "окна",
            _ => "окон",
        },
    };
    format!("{n} {w}")
}

/// Right-click menu of an app button, like the Windows 11 jump list: the app on top, its windows (when there are several),
/// open / pin / Start, then close and end process in red.
unsafe fn app_menu(hwnd: HWND, h: i32) {
    #[derive(Clone, Copy)]
    enum A {
        Win(HWND),
        Open,
        Pin,
        Left,
        Right,
        Start,
        Monitor,
        Close,
        Kill,
    }
    let (wins, pin, bicon) = BTNS.with_borrow(|b| b.get(h as usize).map(|b| (b.wins.clone(), b.pin, b.icon)).unwrap_or((vec![], None, null_mut())));
    let exe = wins.first().map(|&w| exe_of(w)).unwrap_or_default();
    let (lnk, picon, manager_pin) = pin.and_then(|p| PINS.with_borrow(|p2| p2.get(p).map(|x| (wstr_of(&x.lnk), x.icon, x.file_manager)))).unwrap_or_default();
    let manager = file_manager::replacement().filter(|_| manager_pin || (pin.is_none() && wins.first().is_some_and(|&w| file_manager::window(w, &exe))));
    let launch = if let Some(rx) = &manager { rx.to_string_lossy().into_owned() } else if lnk.is_empty() { exe.clone() } else { lnk.clone() };
    let stem = std::path::Path::new(&launch).file_stem().unwrap_or_default().to_string_lossy().to_string();
    let name: String = if manager.is_some() { file_manager::NAME.into() } else { stem.chars().take(1).flat_map(char::to_uppercase).chain(stem.chars().skip(1)).collect() };
    let sub = match (wins.len(), pin.is_some()) {
        (0, _) => t!("Закреплено · не запущено", "Pinned · not running", ja: "固定済み · 未起動", pt: "Fixado · não está em execução", zh: "已固定 · 未运行", es: "Anclado · sin ejecutar", de: "Angeheftet · nicht gestartet", fr: "Épinglé · inactif", tr: "Sabitlenmiş · çalışmıyor", tw: "已釘選 · 未執行").to_string(),
        (n, true) => tf!("Закреплено · {}", "Pinned · {}", ja: "固定済み · {}", pt: "Fixado · {}", zh: "已固定 · {}", es: "Anclado · {}", de: "Angeheftet · {}", fr: "Épinglé · {}", tr: "Sabitlenmiş · {}", tw: "已釘選 · {}", windows_ru(n)),
        (n, false) => tf!("Запущено · {}", "Running · {}", ja: "実行中 · {}", pt: "Em execução · {}", zh: "运行中 · {}", es: "En ejecución · {}", de: "Aktiv · {}", fr: "En cours · {}", tr: "Çalışıyor · {}", tw: "執行中 · {}", windows_ru(n)),
    };
    let icon = if picon.is_null() { bicon } else { picon };
    let mut items: Vec<(fly::MItem, A)> = Vec::new();
    if wins.len() > 1 {
        for &w in wins.iter().take(6) {
            let mut b = [0u16; 256];
            let n = GetWindowTextW(w, b.as_mut_ptr(), 256).max(0) as usize;
            items.push((fly::MItem { icon: icon_of(w), ..fly::MItem::new(String::from_utf16_lossy(&b[..n])).closable() }, A::Win(w)));
        }
    }
    if !launch.is_empty() {
        let it = fly::MItem::new(if wins.is_empty() { t!("Открыть", "Open", ja: "開く", pt: "Abrir", zh: "打开", es: "Abrir", de: "Öffnen", fr: "Ouvrir", tr: "Aç", tw: "開啟", ko: "열기") } else { t!("Новое окно", "New window", ja: "新しいウィンドウ", pt: "Nova janela", zh: "新建窗口", es: "Nueva ventana", de: "Neues Fenster", fr: "Nouvelle fenêtre", tr: "Yeni pencere", tw: "開啟新視窗") });
        items.push((if items.is_empty() { it } else { it.sep() }, A::Open));
    }
    if pin.is_some() {
        items.push((fly::MItem::new(t!("Открепить от панели", "Unpin from the bar", ja: "バーから固定を外す", pt: "Desafixar da barra", zh: "从任务栏取消固定", es: "Desanclar de la barra", de: "Von Leiste lösen", fr: "Désépingler de la barre", tr: "Çubuktan kaldır", tw: "從工作列取消釘選")), A::Pin));
    } else if !exe.is_empty() {
        items.push((fly::MItem::new(t!("Закрепить на панели", "Pin to the bar", ja: "バーに固定する", pt: "Fixar na barra", zh: "固定到任务栏", es: "Anclar a la barra", de: "An Leiste anheften", fr: "Épingler à la barre", tr: "Çubuğa sabitle", tw: "釘選到工作列")), A::Pin));
    }
    if let Some(p) = pin.filter(|_| !lnk.is_empty()) {
        let n = PINS.with_borrow(|p| p.len());
        if p > 0 {
            items.push((fly::MItem::new(if vert() { t!("Выше", "Move up", ja: "上へ移動", pt: "Mover para cima", zh: "上移", es: "Mover arriba", de: "Nach oben", fr: "Déplacer vers le haut", tr: "Yukarı taşı", tw: "上移") } else { t!("Сдвинуть влево", "Move left", ja: "左へ移動", pt: "Mover para a esquerda", zh: "左移", es: "Mover a la izquierda", de: "Nach links verschieben", fr: "Déplacer vers la gauche", tr: "Sola taşı", tw: "左移") }), A::Left));
        }
        if p + 1 < n {
            items.push((fly::MItem::new(if vert() { t!("Ниже", "Move down", ja: "下へ移動", pt: "Mover para baixo", zh: "下移", es: "Mover abajo", de: "Nach unten", fr: "Déplacer vers le bas", tr: "Aşağı taşı", tw: "下移") } else { t!("Сдвинуть вправо", "Move right", ja: "右へ移動", pt: "Mover para a direita", zh: "右移", es: "Mover a la derecha", de: "Nach rechts verschieben", fr: "Déplacer vers la droite", tr: "Sağa taşı", tw: "右移") }), A::Right));
        }
    }
    if !launch.is_empty() {
        let s = fly::start_pinned(&launch);
        items.push((fly::MItem::new(if s { t!("Убрать из Пуска", "Remove from Start", ja: "スタートから削除", pt: "Remover do Iniciar", zh: "从开始菜单移除", es: "Quitar de Inicio", de: "Aus Start entfernen", fr: "Retirer de Démarrer", tr: "Başlat'tan kaldır", tw: "從開始功能表移除") } else { t!("Добавить в Пуск", "Add to Start", ja: "スタートに追加", pt: "Adicionar ao Iniciar", zh: "添加到开始菜单", es: "Agregar a Inicio", de: "Zu Start hinzufügen", fr: "Ajouter à Démarrer", tr: "Başlat'a ekle", tw: "新增至開始功能表", ko: "시작 메뉴에 추가") }), A::Start));
    }
    if !wins.is_empty() {
        if GetSystemMetrics(SM_CMONITORS) > 1 {
            items.push((fly::MItem::new(t!("На следующий монитор", "Move to the next monitor", ja: "次のモニターへ移動", pt: "Mover para o próximo monitor", zh: "移到下一个显示器", es: "Mover al siguiente monitor", de: "Auf den nächsten Monitor", fr: "Déplacer vers l’écran suivant", tr: "Sonraki ekrana taşı", tw: "移至下一個顯示器")), A::Monitor));
        }
        items.push((fly::MItem::new(if wins.len() > 1 { t!("Закрыть все окна", "Close all windows", ja: "すべてのウィンドウを閉じる", pt: "Fechar todas as janelas", zh: "关闭所有窗口", es: "Cerrar todas las ventanas", de: "Alle Fenster schließen", fr: "Fermer toutes les fenêtres", tr: "Tüm pencereleri kapat", tw: "關閉所有視窗") } else { t!("Закрыть окно", "Close window", ja: "ウィンドウを閉じる", pt: "Fechar janela", zh: "关闭窗口", es: "Cerrar ventana", de: "Fenster schließen", fr: "Fermer la fenêtre", tr: "Pencereyi kapat", tw: "關閉視窗") }).hint("Alt+F4").sep(), A::Close));
        if opt(Opt::NoKill) == 0 {
            items.push((fly::MItem::new(t!("Завершить процесс", "End process", ja: "プロセスを終了", pt: "Finalizar processo", zh: "结束进程", es: "Finalizar proceso", de: "Prozess beenden", fr: "Terminer le processus", tr: "İşlemi sonlandır", tw: "結束處理程序")).danger(), A::Kill));
        }
    }
    let acts: Vec<A> = items.iter().map(|x| x.1).collect();
    let rows: Vec<Option<HWND>> = acts.iter().map(|a| if let A::Win(w) = *a { Some(w) } else { None }).collect();
    let items = items.into_iter().map(|x| x.0).collect();
    let first_pid = wins.first().map_or(0, |&w| { let mut pid = 0; GetWindowThreadProcessId(w, &mut pid); pid });
    fly::menu(tip_cx(&bar_layout(hwnd), h), Some((icon, "", name, sub)), items, move |i| {
        match acts.get(i).copied() {
            Some(A::Win(w)) => {
                bring(w);
            }
            Some(A::Open) => {
                if let Some(rx) = &manager { open_file_manager(rx, !wins.is_empty()); } else { open(&wide(&launch)); }
            }
            Some(A::Pin) => {
                // by path, not by the index seen when the menu opened: PINS may have changed meanwhile
                match PINS.with_borrow(|p| p.iter().position(|x| !lnk.is_empty() && wstr_of(&x.lnk) == lnk)) {
                    Some(p) => unpin(p),
                    None if lnk.is_empty() && manager.is_some() => pin_exe(&launch, ""),
                    None if lnk.is_empty() => pin_exe(&exe, &proc_args(first_pid)),
                    None => {}
                }
                refresh_buttons(); // the buttons hold indices into PINS: a stale one would index past the end on the next paint
            }
            Some(a @ (A::Left | A::Right)) => {
                // by path again; the new order is saved and load_pins takes it
                if let Some(p) = PINS.with_borrow(|p| p.iter().position(|x| wstr_of(&x.lnk) == lnk)) {
                    let to = if matches!(a, A::Left) { p.wrapping_sub(1) } else { p + 1 };
                    if PINS.with_borrow_mut(|v| (to < v.len()).then(|| v.swap(p, to))).is_some() {
                        let pins: Vec<DragButton> = PINS.with_borrow(|v| v.iter().map(|p| DragButton::Pin(p.lnk.clone())).collect());
                        BUTTON_ORDER.with_borrow_mut(|order| {
                            let mut pins = pins.into_iter();
                            for entry in order.iter_mut() { if matches!(entry, DragButton::Pin(_)) { if let Some(pin) = pins.next() { *entry = pin; } } }
                        });
                        save_pin_order();
                        refresh_buttons();
                    }
                }
            }
            Some(A::Start) => fly::start_toggle(&launch),
            Some(A::Monitor) => wins.iter().for_each(|&w| next_monitor(w)),
            Some(A::Close) => wins.iter().for_each(|&w| close_window(w)),
            Some(A::Kill) => {
                let mut pids: Vec<u32> = wins
                    .iter()
                    .map(|&w| {
                        let mut pid = 0u32;
                        GetWindowThreadProcessId(w, &mut pid);
                        pid
                    })
                    .collect();
                pids.sort_unstable();
                pids.dedup(); // several windows of one app: one kill (and at most one UAC prompt), not one per window
                for pid in pids {
                    let p = OpenProcess(1, 0, pid); // PROCESS_TERMINATE; works on elevated apps when the bar itself runs elevated
                    if p.is_null() || TerminateProcess(p, 1) == 0 {
                        ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide("taskkill.exe").as_ptr(), wide(&format!("/F /T /PID {pid}")).as_ptr(), null(), SW_HIDE);
                    }
                    if !p.is_null() {
                        CloseHandle(p);
                    }
                }
            }
            None => {}
        }
        InvalidateRect(BAR.load(Relaxed) as HWND, null(), 0);
    });
    // the × on a window's row closes just that one: a window gone black hides its own close box (#401)
    fly::menu_closer(move |i| {
        if let Some(&Some(w)) = rows.get(i) {
            close_window(w);
        }
    });
}

/// Where a window goes on monitor `to`: the same place as on `from`, pulled in if it would hang over the edge.
fn same_spot(r: RECT, from: [i32; 4], to: [i32; 4]) -> (i32, i32) {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let at = |off: i32, len: i32, lo: i32, hi: i32| (lo + off).min(hi - len).max(lo);
    (at(r.left - from[0], w, to[0], to[2]), at(r.top - from[1], h, to[1], to[3]))
}

/// Every monitor (l, t, r, b), left to right.
unsafe fn monitors() -> Vec<[i32; 4]> {
    let mut v = second::others();
    v.push([0, 0, GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)]);
    v.sort_unstable();
    v
}

/// The same spot, as a share of the monitor, on the monitor after the one holding (x, y). None with a single monitor.
fn next_spot((x, y): (i32, i32), mons: &[[i32; 4]]) -> Option<(i32, i32)> {
    let i = mons.iter().position(|m| x >= m[0] && x < m[2] && y >= m[1] && y < m[3])?;
    let (a, b) = (mons[i], *mons.get((i + 1) % mons.len()).filter(|_| mons.len() > 1)?);
    let part = |v: i32, a0: i32, a1: i32, b0: i32, b1: i32| b0 + ((v - a0) as i64 * (b1 - b0) as i64 / (a1 - a0).max(1) as i64) as i32;
    Some((part(x, a[0], a[2], b[0], b[2]), part(y, a[1], a[3], b[1], b[3])))
}

thread_local! { static DRAG_HOOK: Cell<HHOOK> = const { Cell::new(null_mut()) }; }

/// Only while a window is being dragged (#314): a middle click carries the pointer, and the window with it, to the next monitor.
unsafe extern "system" fn drag_hook(n: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if n >= 0 && (w == WM_MBUTTONDOWN as usize || w == WM_MBUTTONUP as usize) {
        let p = (*(l as *const MSLLHOOKSTRUCT)).pt;
        if let Some((x, y)) = next_spot((p.x, p.y), &monitors()) {
            if w == WM_MBUTTONDOWN as usize {
                SetCursorPos(x, y);
            }
            return 1; // the window under the pointer never sees the click
        }
    }
    CallNextHookEx(null_mut(), n, w, l)
}

unsafe fn drag_watch(on: bool) {
    let old = DRAG_HOOK.replace(null_mut());
    if !old.is_null() {
        UnhookWindowsHookEx(old);
    }
    if on && GetSystemMetrics(SM_CMONITORS) > 1 {
        DRAG_HOOK.set(SetWindowsHookExW(WH_MOUSE_LL, Some(drag_hook), GetModuleHandleW(null()), 0));
    }
}

/// Moves a window to the next monitor, left to right and round again (#314); a maximized one stays maximized.
unsafe fn next_monitor(w: HWND) {
    if IsHungAppWindow(w) != 0 {
        return;
    }
    let mons = monitors();
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST), &mut mi);
    let i = mons.iter().position(|m| (m[0], m[1]) == (mi.rcMonitor.left, mi.rcMonitor.top)).unwrap_or(0);
    let (from, to) = (mons[i], mons[(i + 1) % mons.len()]);
    let (zoomed, iconic) = (IsZoomed(w) != 0, IsIconic(w) != 0);
    if zoomed || iconic {
        ShowWindow(w, SW_RESTORE);
    }
    let zoomed = zoomed || IsZoomed(w) != 0; // minimized while maximized
    if iconic && zoomed {
        ShowWindow(w, SW_RESTORE);
    }
    let mut r: RECT = zeroed();
    GetWindowRect(w, &mut r);
    let (x, y) = same_spot(r, from, to);
    SetWindowPos(w, null_mut(), x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    if zoomed {
        ShowWindow(w, SW_MAXIMIZE);
    }
    bring(w);
}

fn pin_dir() -> PathBuf {
    appdata_file(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar")
}

fn set_manager_unpinned(unpin: bool) -> bool {
    let file = unpinned_file();
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    if text.lines().any(|l| l == file_manager::UNPINNED) == unpin {
        return false;
    }
    let mut text: String = text.lines().filter(|l| *l != file_manager::UNPINNED).map(|l| format!("{l}\n")).collect();
    if unpin { text.push_str(file_manager::UNPINNED); text.push('\n'); }
    std::fs::create_dir_all(appdata_file("topbar-taskband")).is_ok() && std::fs::write(file, text).is_ok()
}

unsafe fn unpin(i: usize) {
    let Some(p) = PINS.with_borrow_mut(|p| (i < p.len()).then(|| p.remove(i))) else { return };
    if p.file_manager {
        // Leave the original shortcuts usable in Windows and if replacement is disabled.
        if set_manager_unpinned(true) { DestroyIcon(p.icon); }
        else { PINS.with_borrow_mut(|pins| pins.insert(i, p)); }
        return;
    }
    let n = p.lnk.iter().position(|&c| c == 0).unwrap_or(p.lnk.len());
    // remembered, or the next start would bring it back from the Windows taskbar's list
    let key = pin_key(&p.lnk);
    if !key.0.is_empty() {
        let mut t = std::fs::read_to_string(unpinned_file()).unwrap_or_default();
        t.push_str(&key_line(&key));
        t.push('\n');
        let _ = std::fs::create_dir_all(appdata_file("topbar-taskband"));
        let _ = std::fs::write(unpinned_file(), t);
    }
    let _ = std::fs::remove_file(String::from_utf16_lossy(&p.lnk[..n]));
    DestroyIcon(p.icon);
}

/// Arguments of a shortcut ("" if none).
unsafe fn lnk_args(lnk: &[u16]) -> String {
    (|| -> Option<String> {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        sl.cast::<IPersistFile>().ok()?.Load(PCWSTR(lnk.as_ptr()), STGM(0)).ok()?;
        let mut b = [0u16; 2048];
        sl.GetArguments(&mut b).ok()?;
        Some(wstr_of(&b))
    })()
    .unwrap_or_default()
}

/// What a running process was started with, minus the exe (e.g. `--profile-directory="Profile 2"`).
fn proc_args(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    // the PEB first (microseconds); WMI only for a process that cannot be opened for reading
    let cl = winrust_common::proc::cmdline(pid).or_else(|| wmi::string(r"root\cimv2", &format!("SELECT CommandLine FROM Win32_Process WHERE ProcessId={pid}"), "CommandLine"));
    let cl = cl.map(|c| c.trim().to_string()).unwrap_or_default();
    let rest = match cl.strip_prefix('"') {
        Some(r) => r.split_once('"').map_or("", |x| x.1),
        None => cl.split_once(' ').map_or("", |x| x.1),
    };
    rest.trim().to_string()
}

/// Pins an app: a shortcut to its exe (with `args`) in the folder where Windows keeps taskbar pins.
/// A dropped .lnk is copied as it is, so its arguments (browser profile) and icon stay. Already pinned (same target and
/// arguments) = nothing.
unsafe fn pin_exe(path: &str, args: &str) {
    let mut is_lnk = path.to_lowercase().ends_with(".lnk");
    // targets are compared with exe_of(), which is lower-case
    let mut exe = if is_lnk { lnk_target(&wide(path)) } else { path.to_lowercase() };
    let args = if is_lnk { lnk_args(&wide(path)) } else { args.to_string() };
    let manager = file_manager::replacement().filter(|rx| {
        let lnk = is_lnk.then(|| wide(path));
        let aumid = lnk.as_deref().map_or_else(String::new, |lnk| lnk_aumid(lnk));
        file_manager::is_alias(lnk.as_deref(), &exe, &args, &aumid, rx)
    });
    if let Some(rx) = &manager {
        if set_manager_unpinned(false) { load_pins(); }
        if PINS.with_borrow(|p| p.iter().any(|p| p.file_manager)) { return; }
        exe = rx.to_string_lossy().to_lowercase();
        is_lnk = false;
    }
    let exe = exe.as_str();
    if exe.is_empty() || PINS.with_borrow(|p| p.iter().any(|p| p.target == exe && p.args == args)) {
        return;
    }
    let stem = std::path::Path::new(if is_lnk { path } else { exe }).file_stem().unwrap_or_default().to_string_lossy().to_string();
    let name: String = stem.chars().enumerate().map(|(i, c)| if i == 0 { c.to_ascii_uppercase() } else { c }).collect();
    let _ = std::fs::create_dir_all(pin_dir());
    // a free name: two pins of one exe with different arguments (two browser profiles) must not overwrite each other
    let Some(file) = (1..).map(|n| pin_dir().join(if n == 1 { format!("{name}.lnk") } else { format!("{name} ({n}).lnk") })).find(|p| !p.exists()) else { return };
    let lnk = wide(&file.to_string_lossy());
    let ok = if is_lnk && std::fs::copy(path, &file).is_ok() {
        Some(())
    } else {
        (|| -> Option<()> {
            let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
            sl.SetPath(PCWSTR(wide(exe).as_ptr())).ok()?;
            if !args.is_empty() {
                sl.SetArguments(PCWSTR(wide(&args).as_ptr())).ok()?;
            }
            sl.cast::<IPersistFile>().ok()?.Save(PCWSTR(lnk.as_ptr()), true).ok()
        })()
    };
    if ok.is_some() {
        // pinned again: no longer on the unpinned list
        let line = key_line(&(exe.to_string(), args.to_lowercase()));
        if let Ok(t) = std::fs::read_to_string(unpinned_file()) {
            let _ = std::fs::write(unpinned_file(), t.lines().filter(|l| *l != line).map(|l| format!("{l}\n")).collect::<String>());
        }
        let icon = lnk_icon(&lnk, exe);
        PINS.with_borrow_mut(|p| p.push(Pin { lnk, target: exe.to_string(), args, aumid: String::new(), icon, file_manager: manager.is_some() }));
    }
}

/// Files dropped on the bar: on the Start button they are added to Start (the panel opens and the new row pulses),
/// anywhere else they are pinned to the bar.
unsafe fn on_drop(hwnd: HWND, hd: HDROP) {
    let mut pt: POINT = zeroed();
    DragQueryPoint(hd, &mut pt);
    let n = DragQueryFileW(hd, u32::MAX, null_mut(), 0);
    let files: Vec<String> = (0..n)
        .map(|i| {
            let len = DragQueryFileW(hd, i, null_mut(), 0) as usize;
            let mut b = vec![0u16; len + 1];
            DragQueryFileW(hd, i, b.as_mut_ptr(), b.len() as u32);
            String::from_utf16_lossy(&b[..len])
        })
        .collect();
    DragFinish(hd);
    let h = hit(hwnd, pt.x, pt.y);
    press(if h == NONE { 0 } else { h });
    if h == 0 {
        let added: Vec<&String> = files.iter().filter(|f| fly::start_pin(f)).collect();
        let name = |p: &str| std::path::Path::new(p).file_stem().unwrap_or_default().to_string_lossy().to_string();
        if !fly::is_open(fly::Kind::Start) {
            fly::toggle(fly::Kind::Start);
        }
        fly::note(&match added.len() {
            0 => "Already in Start".to_string(),
            1 => format!("Added to Start: {}", name(added[0])),
            n => format!("Added {n} items to Start"),
        });
    } else {
        files.iter().for_each(|f| pin_exe(f, ""));
        refresh_buttons();
    }
    InvalidateRect(hwnd, null(), 0);
}

/// The junk remover (purge, installed on request): lists what it would delete and asks for YES in its own elevated console.
pub(crate) fn purge_installed() -> bool {
    std::env::var_os("ProgramFiles").is_some_and(|pf| PathBuf::from(pf).join(r"purge\purge.exe").is_file())
}

unsafe fn open_purge() {
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        let exe = PathBuf::from(pf).join(r"purge\purge.exe");
        ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide(&exe.to_string_lossy()).as_ptr(), wide("--ask").as_ptr(), null(), SW_SHOWNORMAL);
    }
}

unsafe fn open_cleaner() {
    let Some(pf) = std::env::var_os("ProgramFiles") else { return };
    let exe = PathBuf::from(pf).join(r"rtaskmgr\rs-du.exe");
    if exe.is_file() {
        ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide(&exe.to_string_lossy()).as_ptr(), wide("C: --clean --ask").as_ptr(), null(), SW_SHOWNORMAL);
    }
}

unsafe extern "system" fn find_launcher(h: HWND, lp: LPARAM) -> i32 {
    let mut cls = [0u16; 32];
    let n = GetClassNameW(h, cls.as_mut_ptr(), 32).max(0) as usize;
    if String::from_utf16_lossy(&cls[..n]) == "rs_launcher" {
        *(lp as *mut HWND) = h;
        return 0;
    }
    1
}

/// Asks the running rs-launcher to show itself by sending the message its Alt+Space hotkey produces.
/// Faking the key presses did not reliably reach it from this (elevated) process. false = it is not running.
unsafe fn open_launcher() -> bool {
    let mut h: HWND = null_mut();
    EnumWindows(Some(find_launcher), &mut h as *mut _ as LPARAM);
    if h.is_null() {
        return false;
    }
    AllowSetForegroundWindow(u32::MAX); // else no focus, so no click-outside close (#292)
    PostMessageW(h, WM_HOTKEY, 1, (MOD_ALT | MOD_NOREPEAT) as isize | ((VK_SPACE as isize) << 16));
    true
}

/// Right click on Start: the Win+X menu (Explorer's own is gone with the bar).
/// Win+X: (label in ru/en/ja/pt/zh, target); "!" targets are actions of ours, the rest goes through `open`.
const WINX_TOOLS: [(&str, &str, &str, &str, &str, &str); 16] = [
    ("Центр мобильности", "Mobility Center", "モビリティ センター", "Central de Mobilidade", "移动中心", "mblctr.exe"),
    ("Приложения и возможности", "Apps and Features", "アプリと機能", "Aplicativos e Recursos", "应用和功能", "ms-settings:appsfeatures"),
    ("Электропитание", "Power Options", "電源オプション", "Opções de Energia", "电源选项", "powercfg.cpl"),
    ("Просмотр событий", "Event Viewer", "イベント ビューアー", "Visualizador de Eventos", "事件查看器", "eventvwr.msc"),
    ("Система", "System", "システム", "Sistema", "系统", "ms-settings:about"),
    ("Диспетчер устройств", "Device Manager", "デバイス マネージャー", "Gerenciador de Dispositivos", "设备管理器", "devmgmt.msc"),
    ("Сетевые подключения", "Network Connections", "ネットワーク接続", "Conexões de Rede", "网络连接", "ms-settings:network"),
    ("Управление дисками", "Disk Management", "ディスクの管理", "Gerenciamento de Disco", "磁盘管理", "diskmgmt.msc"),
    ("Управление компьютером", "Computer Management", "コンピューターの管理", "Gerenciamento do Computador", "计算机管理", "compmgmt.msc"),
    ("Терминал", "Terminal", "ターミナル", "Terminal", "终端", "!term"),
    ("Диспетчер задач", "Task Manager", "タスク マネージャー", "Gerenciador de Tarefas", "任务管理器", "taskmgr.exe"),
    ("Параметры", "Settings", "設定", "Configurações", "设置", "ms-settings:"),
    ("Проводник", "File Explorer", "エクスプローラー", "Explorador de Arquivos", "文件资源管理器", "shell:MyComputerFolder"),
    ("Выполнить", "Run", "ファイル名を指定して実行", "Executar", "运行", "!run"),
    ("Рабочий стол", "Desktop", "デスクトップ", "Área de Trabalho", "桌面", "!desktop"),
    ("Представление задач", "Task View", "タスク ビュー", "Visão de Tarefas", "任务视图", "!taskview"),
];
const WINX_POWER: [(&str, &str, &str, &str, &str, &str); 5] = [
    ("Блокировка", "Lock", "ロック", "Bloquear", "锁定", "!lock"),
    ("Сон", "Sleep", "スリープ", "Suspender", "睡眠", "!sleep"),
    ("Гибернация", "Hibernate", "休止状態", "Hibernar", "休眠", "!hibernate"),
    ("Перезагрузка", "Restart", "再起動", "Reiniciar", "重启", "!restart"),
    ("Завершение работы", "Shut down", "シャットダウン", "Desligar", "关机", "!shutdown"),
];
/// The letters of each Win+X item in order, Windows' own (#321): Win+X, U, U shuts down; U, R restarts. The test below
/// keeps them on their items: one item added on top once shifted them all, and U, U hibernated.
const WINX_KEYS: [&str; 21] = ["b", "f", "o", "v", "y", "m", "w", "k", "g", "i", "t", "n", "e", "r", "d", "", "", "us", "uh", "ur", "uu"];

unsafe fn start_menu() {
    let bar = BAR.load(Relaxed) as HWND;
    let (mut items, mut targets, mut letters) = (Vec::new(), Vec::new(), Vec::new());
    let hibernate = winrust_common::power::can_hibernate();
    for ((i, (ru, en, ja, pt, zh, to)), k) in WINX_TOOLS.iter().chain(WINX_POWER.iter()).enumerate().zip(WINX_KEYS) {
        if *to == "!hibernate" && !hibernate {
            continue; // switched off in Windows: the item would do nothing (#458)
        }
        let it = fly::MItem::new(winrust_common::tables::extra(en, t!(*ru, *en, ja: *ja, pt: *pt, zh: *zh)));
        items.push(if i == WINX_TOOLS.len() { it.sep() } else { it });
        targets.push(*to);
        letters.push(k);
    }
    let head = (null_mut(), "\u{E700}", t!("Пуск", "Start", ja: "開始", pt: "Iniciar", zh: "启动", es: "Iniciar", fr: "Démarrer", tr: "Başlat", tw: "啟動").to_string(), String::new());
    fly::menu(tip_cx(&bar_layout(bar), 0), Some(head), items, move |i| {
        let Some(&to) = targets.get(i) else { return };
        let quiet = |c: &mut Command| { let _ = c.creation_flags(NO_WINDOW).spawn(); };
        match to {
            "!term" => {
                let wt = std::env::var_os("LOCALAPPDATA").map(|b| PathBuf::from(b).join(r"Microsoft\WindowsApps\wt.exe")).filter(|p| p.is_file());
                open(&wide(if wt.is_some() { "wt.exe" } else { "powershell.exe" }));
            }
            "!run" => run_box(),
            "!desktop" => winrust_common::desktop::toggle(),
            "!taskview" => keys(&[VK_LWIN, VK_TAB]), // virtual desktops (#83)
            "!lock" => quiet(Command::new("rundll32.exe").args(["user32.dll,LockWorkStation"])),
            "!sleep" => fly::sleep_now(),
            "!hibernate" => quiet(Command::new("shutdown").arg("/h")),
            "!restart" => quiet(Command::new("shutdown").args(["/r", "/t", "0"])),
            "!shutdown" => quiet(Command::new("shutdown").args(["/s", "/t", "0"])),
            _ => open(&wide(to)),
        }
    });
    fly::menu_keys(letters);
}

/// Puts the open, not minimized windows side by side in the work area.
/// A window dropped with the pointer on the screen edge snaps (Windows 11 style): left / right edge = that half of the monitor's
/// work area, top edge = maximized. Only resizable windows; without Explorer nothing else does this.
unsafe extern "system" fn snap_proc(_: windows_sys::Win32::UI::Accessibility::HWINEVENTHOOK, ev: u32, w: HWND, id: i32, _: i32, _: u32, _: u32) {
    if id != 0 || w.is_null() {
        return;
    }
    drag_watch(ev == 0x000A);
    if ev == 0x000A {
        // the drag starts: its size, so that the end can tell a move (magnet) from a resize (left alone)
        let r = frame(w);
        DRAG_SIZE.set((r.right - r.left, r.bottom - r.top));
        return;
    }
    if IsWindowVisible(w) == 0 || IsZoomed(w) != 0 {
        return;
    }
    if stick() && !edge_snap(w) {
        let r = frame(w);
        if DRAG_SIZE.get() == (r.right - r.left, r.bottom - r.top) {
            magnet_window(w, r);
        }
        return;
    }
    if GetWindowLongW(w, GWL_STYLE) as u32 & WS_THICKFRAME == 0 {
        return;
    }
    let mut pt: POINT = zeroed();
    GetCursorPos(&mut pt);
    let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(mon, &mut mi) == 0 {
        return;
    }
    let (m, a) = (mi.rcMonitor, mi.rcWork);
    let half = (a.right - a.left) / 2;
    if pt.y <= m.top + 1 {
        ShowWindow(w, SW_MAXIMIZE);
    } else if pt.x <= m.left + 1 {
        SetWindowPos(w, null_mut(), a.left, a.top, half, a.bottom - a.top, SWP_NOZORDER | SWP_NOACTIVATE);
    } else if pt.x >= m.right - 2 {
        SetWindowPos(w, null_mut(), a.left + half, a.top, half, a.bottom - a.top, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

// ---------- window magnet (#133): a dragged window that ends near a screen edge or another window's edge sticks to it ----------

thread_local! {
    static DRAG_SIZE: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
}
static STICK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0xFF); // 0 off, 1 on, 0xFF not read yet

fn stick_file() -> PathBuf {
    appdata_file("topbar-stick.txt")
}

pub(crate) fn stick() -> bool {
    if STICK.load(Relaxed) == 0xFF {
        STICK.store(std::fs::read_to_string(stick_file()).is_ok_and(|s| s.trim() == "1") as u8, Relaxed);
    }
    STICK.load(Relaxed) == 1
}

pub(crate) fn set_stick(on: bool) {
    STICK.store(on as u8, Relaxed);
    let _ = std::fs::write(stick_file(), if on { "1" } else { "0" });
}

/// Would the edge snap above take this drop (the pointer on a screen edge)?
unsafe fn edge_snap(w: HWND) -> bool {
    let mut pt: POINT = zeroed();
    GetCursorPos(&mut pt);
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), &mut mi) != 0
        && GetWindowLongW(w, GWL_STYLE) as u32 & WS_THICKFRAME != 0
        && (pt.y <= mi.rcMonitor.top + 1 || pt.x <= mi.rcMonitor.left + 1 || pt.x >= mi.rcMonitor.right - 2)
}

/// The window's visible frame (without the invisible resize borders Windows 10/11 add around it).
unsafe fn frame(w: HWND) -> RECT {
    let mut r: RECT = zeroed();
    if DwmGetWindowAttribute(w, 9, &mut r as *mut _ as *mut _, size_of::<RECT>() as u32) != 0 {
        GetWindowRect(w, &mut r); // DWMWA_EXTENDED_FRAME_BOUNDS failed
    }
    r
}

/// How far to move `r` so that its nearest edge within `d` px lands on one of the edges (0 when none is that close).
/// `xs`/`ys`: the vertical / horizontal lines it may stick to.
fn magnet(r: RECT, xs: &[i32], ys: &[i32], d: i32) -> (i32, i32) {
    let best = |a: i32, b: i32, es: &[i32]| es.iter().flat_map(|&e| [e - a, e - b]).filter(|v| v.abs() <= d).min_by_key(|v| v.abs()).unwrap_or(0);
    (best(r.left, r.right, xs), best(r.top, r.bottom, ys))
}

unsafe fn magnet_window(w: HWND, r: RECT) {
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST), &mut mi) == 0 {
        return;
    }
    let a = mi.rcWork;
    let (mut xs, mut ys) = (vec![a.left, a.right], vec![a.top, a.bottom]);
    // the other windows' edges: only those beside this one (overlapping along the other axis), so a far window does not pull
    let mut v: Vec<HWND> = Vec::new();
    EnumWindows(Some(collect), &mut v as *mut _ as LPARAM);
    for o in v.into_iter().filter(|&o| o != w && IsIconic(o) == 0 && IsZoomed(o) == 0) {
        let f = frame(o);
        if f.top < r.bottom && f.bottom > r.top {
            xs.extend([f.left, f.right]);
        }
        if f.left < r.right && f.right > r.left {
            ys.extend([f.top, f.bottom]);
        }
    }
    let (dx, dy) = magnet(r, &xs, &ys, sc(14));
    if (dx, dy) != (0, 0) {
        let mut wr: RECT = zeroed();
        GetWindowRect(w, &mut wr);
        SetWindowPos(w, null_mut(), wr.left + dx, wr.top + dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Win+1..9: opens the n-th app button's pin, or brings its window up (a second press on the only window minimizes it,
/// with several windows each press moves on to the next one).
unsafe fn win_num(n: usize) {
    let Some((wins, pin)) = BTNS.with_borrow(|b| b.get(n + 1).map(|b| (b.wins.clone(), b.pin))) else { return };
    if wins.is_empty() {
        if let Some(l) = pin.and_then(|p| PINS.with_borrow(|p2| p2.get(p).map(|x| x.lnk.clone()))) {
            open(&l);
        }
        return;
    }
    let i = wins.iter().position(|&w| w == GetForegroundWindow());
    let w = i.map_or(wins[0], |i| wins[(i + 1) % wins.len()]);
    if wins.len() == 1 && i.is_some() {
        note_minimize(w);
        ShowWindowAsync(w, SW_MINIMIZE);
    } else {
        bring(w);
    }
}

unsafe fn tile_windows() {
    let wins: Vec<HWND> = BTNS.with_borrow(|b| b.iter().flat_map(|b| b.wins.iter().copied()).filter(|&w| IsIconic(w) == 0 && IsHungAppWindow(w) == 0).collect());
    if wins.is_empty() {
        return;
    }
    let mut wa: RECT = zeroed();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut wa as *mut _ as *mut _, 0);
    for &w in &wins {
        ShowWindow(w, SW_RESTORE); // a maximized window ignores tiling
    }
    TileWindows(null_mut(), MDITILE_VERTICAL, &wa, wins.len() as u32, wins.as_ptr());
}

/// The end of what was typed (the pill is narrow), with a caret.
fn pill_text(q: &str) -> String {
    let skip = q.chars().count().saturating_sub(16);
    format!("{}|", q.chars().skip(skip).collect::<String>())
}

unsafe fn click(h: i32, left: bool, mid: bool) {
    if left && glaze::on_click(h) {
        return;
    }
    match h {
        // the wide pill is a search field itself: typing goes into it, the results open over it (#228)
        SEARCH if left && lead_keys().iter().filter(|&&k| k == SEARCH).count() > 1 => {
            fly::toggle(fly::Kind::Start);
            let bar = BAR.load(Relaxed) as HWND;
            let (mut r, mut c): (RECT, RECT) = (zeroed(), zeroed());
            GetWindowRect(bar, &mut r);
            GetClientRect(bar, &mut c);
            if fly::is_open(fly::Kind::Start) {
                if let Some(x) = layout(c.right).lead_pos(SEARCH) {
                    fly::move_over_pill(r.left + x);
                }
            }
        }
        SEARCH if left => {
            // our search (rs-launcher listens for Alt+Space); without it the Start panel's own search
            let exe = std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join(r"rs-search\rs-launcher.exe")).filter(|p| p.is_file());
            if let Some(exe) = exe {
                if !open_launcher() {
                    // killed: restart it; faked Alt+Space opens the window menu (#291)
                    let _ = i18n::launch::program(&exe.to_string_lossy());
                    fly::toggle(fly::Kind::Start);
                }
            } else {
                fly::toggle(fly::Kind::Start);
            }
        }
        // virtual desktops (#83). Task View lives in explorer's shell: without it Win+Tab does nothing (#120), so the button
        // opens our window grid instead (the Alt+Tab one: click a card, arrows + Enter, Esc or the button again closes)
        TASKVIEW if left && !find_other("Shell_TrayWnd").is_null() => keys(&[VK_LWIN, VK_TAB]),
        TASKVIEW if left => {
            if IsWindowVisible(SWWND.get()) != 0 {
                SWITCHING.store(false, Relaxed);
                alt_done(true);
            } else {
                SWITCHING.store(true, Relaxed);
                alt_tab(false);
            }
        }
        // left: the language picker; right: straight to the next one (Win+Space is explorer's, gone under rs-shell)
        LANG if left => lang_menu(BAR.load(Relaxed) as HWND),
        LANG => next_lang(BAR.load(Relaxed) as HWND, false),
        WIFI_I => fly::toggle_click(if left { fly::Kind::Quick } else { fly::Kind::Wifi }), // right click: the network list
        VOL_I | BAT_I => fly::toggle_click(fly::Kind::Quick),
        CLOCK if left => fly::toggle_click(fly::Kind::Cal),
        CLOCK => {
            // right click: like Windows 11, a menu with the date and time and notification settings (#126)
            let items = vec![
                fly::MItem::new(t!("Настройка даты и времени", "Adjust date and time", ja: "日付と時刻を調整する", pt: "Ajustar data e hora", es: "Ajustar fecha y hora", de: "Datum und Uhrzeit anpassen", fr: "Régler la date et l’heure", tr: "Tarih ve saati ayarla", tw: "調整日期和時間")),
                fly::MItem::new(t!("Параметры уведомлений", "Notification settings", ja: "通知の設定", pt: "Configurações de notificação", es: "Configuración de notificaciones", de: "Benachrichtigungseinstellungen", fr: "Paramètres des notifications", tr: "Bildirim ayarları", tw: "通知設定")),
            ];
            fly::menu(tip_cx(&bar_layout(BAR.load(Relaxed) as HWND), CLOCK), None, items, |i| {
                if i == 0 {
                    // the classic applet opens at once with or without Explorer; the Settings page needs Explorer started first
                    let _ = Command::new("control.exe").arg("timedate.cpl").creation_flags(NO_WINDOW).spawn();
                } else {
                    open(&wide("ms-settings:notifications"));
                }
            });
        }
        SHOWDESK if left => winrust_common::desktop::toggle(),
        POW_R | POW_S if left => power_click(h),
        POW_R => restart_menu(tip_cx(&bar_layout(BAR.load(Relaxed) as HWND), POW_R)),
        KEYB if left => fly::touch_keyboard(),
        GEAR => bar_settings(),
        TAPP..=-900 => {
            let slot = (h - TAPP) as usize;
            if slot == 0 {
                if left {
                    fly_toggle();
                } else if !mid {
                    choose_shown(); // right-click / two-finger tap: manage which icons stay on the bar
                }
            } else if mid || (left && GetAsyncKeyState(VK_CONTROL as i32) < 0) {
                if let Some(k) = bar_idx().get(slot - 1).and_then(|&i| TAPPS.with_borrow(|t| t.get(i).map(|x| x.key.clone()))) {
                    toggle_shown(&k); // back into the flyout
                    fly_refresh();
                }
            } else {
                let ti = bar_idx().get(slot - 1).and_then(|&i| TAPPS.with_borrow(|t| t.get(i).map(|x| (x.hwnd, x.uid, x.cb, x.ver))));
                ti.into_iter().for_each(|ti| tray_click(ti, left));
            }
        }
        0 if left => {
            if opt(Opt::FullStart) != 0 {
                // Defer toggle out of WM_LBUTTONDOWN via WIN_START (identical to pressing the Win key)
                if !fly::consume_start_deact() {
                    PostMessageW(BAR.load(Relaxed) as HWND, WIN_START, 0, 0);
                }
            } else {
                fly::toggle_click(fly::Kind::Start);
            }
        }
        0 => start_menu(),
        1.. => {
            let (wins, pin) = BTNS.with_borrow(|b| b.get(h as usize).map(|b| (b.wins.clone(), b.pin))).unwrap_or_default();
            match (wins.first(), left) {
                // not running: launch the pinned app (a Store app may have updated since the pins were loaded)
                (None, true) => {
                    let launch = PINS.with_borrow_mut(|pins| pin.and_then(|i| pins.get_mut(i)).map(|p| {
                        if !p.file_manager {
                            p.target = fix_msix_pin(&p.lnk, &p.target).unwrap_or(std::mem::take(&mut p.target));
                        }
                        (p.file_manager, p.lnk.clone())
                    }));
                    if let Some((manager, lnk)) = launch {
                        if manager {
                            if let Some(exe) = file_manager::replacement() { open_file_manager(&exe, false); }
                        } else {
                            open(&lnk);
                        }
                    }
                }
                (Some(&w), false) => close_window(w), // right / middle click
                // several windows of one app: pick which one (the same list the right-click menu opens with)
                (Some(_), true) if wins.len() > 1 => {
                    let bar = BAR.load(Relaxed) as HWND;
                    if opt(Opt::ClickPreview) == 0 || !thumbs::show_preview(h, tip_cx(&bar_layout(bar), h)) {
                        app_menu(bar, h); // (#358)
                    }
                }
                (Some(&w), true) => {
                    // like the Windows taskbar: the active app's button minimizes it, a minimized one restores, any other raises
                    let fg = GetForegroundWindow();
                    if wins.contains(&fg) && IsIconic(fg) == 0 {
                        note_minimize(fg);
                        ShowWindowAsync(fg, SW_MINIMIZE);
                    } else {
                        bring(w);
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

unsafe fn open_file_manager(exe: &std::path::Path, new_window: bool) {
    AllowSetForegroundWindow(u32::MAX);
    i18n::files::Target::Default.launch(exe, new_window);
}

#[repr(C)]
struct ShellHookInfo {
    hwnd: HWND,
    rc: RECT,
}

/// HSHELL_GETMINRECT: a window is minimizing / restoring and asks where its taskbar button is: the shrink animation
/// flies there instead of to the bottom left corner of the screen.
unsafe fn min_rect(info: *mut ShellHookInfo, bar: HWND) {
    let (w, l) = ((*info).hwnd, bar_layout(bar));
    let exe = exe_of(w);
    let i = BTNS.with_borrow(|b| b.iter().position(|b| b.wins.contains(&w)).or_else(|| b.iter().position(|b| !exe.is_empty() && b.wins.first().is_some_and(|&x| exe_of(x) == exe))));
    let (x, bw) = match i {
        Some(i) => (l.btn_pos(i as i32), l.btn_width(i as i32)),
        None => ((l.x0 + l.apps.0) / 2, l.bw), // no button (yet): the middle of the bar
    };
    if vert() {
        let left = bar_x() + sc(4);
        (*info).rc = RECT { left, top: x, right: left + bar_h() - sc(8), bottom: x + bw };
        return;
    }
    let (top, x) = (bar_top() + sc(4), x + bar_x_w().0);
    (*info).rc = RECT { left: x, top, right: x + bw, bottom: top + bar_h() - sc(8) };
}

/// Screen x of the middle of a bar element, for its tooltip and menus.
unsafe fn tip_cx(l: &Layout, h: i32) -> i32 {
    // along the bar: screen x for a bottom bar, screen y for a side bar
    (if vert() { 0 } else { bar_x_w().0 }) + match h {
        GEAR => l.gear_x + sc(GEAR_X.1 / 2),
        SEARCH | TASKVIEW => l.lead_pos(h).unwrap_or(l.x0) + l.bw / 2,
        CLOCK => (l.clock.0 + l.clock.1) / 2,
        SHOWDESK => l.clock.1 + sc(3),
        POW_R | POW_S | KEYB => l.power.0 + power_keys().iter().position(|&k| k == h).unwrap_or(0) as i32 * sc(32) + sc(16),
        LANG => l.sys.0 + sc(21),
        WIFI_I => l.sys.0 + sc(58),
        VOL_I => l.sys.0 + sc(90),
        BAT_I => l.sys.0 + sc(130),
        t if (TAPP..TAPP + 100).contains(&t) => l.apps.0 + (t - TAPP) * sc(24) + sc(12),
        i => l.btn_pos(i) + l.btn_width(i) / 2,
    }
}

unsafe fn bar_layout(hwnd: HWND) -> Layout {
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    layout(if vert() { r.bottom } else { r.right })
}

/// Registers the bar as an appbar with explorer (again after explorer restarts: its list starts empty).
unsafe fn appbar_new(hwnd: HWND) {
    let mut ab: APPBARDATA = zeroed();
    ab.cbSize = size_of::<APPBARDATA>() as u32;
    ab.hWnd = hwnd;
    ab.uCallbackMessage = CALLBACK;
    SHAppBarMessage(ABM_NEW, &mut ab);
    EXP_TRAY.set(tray()[0]);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if (msg == WM_THEMECHANGED || (msg == WM_SETTINGCHANGE && wp == 0)) && i18n::style::refresh_windows_look() {
        // A saved look can change the bar's shape and opacity too, not just its RGB palette.
        if BAR.load(Relaxed) != 0 { relook(true); }
        i18n::style::broadcast();
        fly::invalidate();
        for popup in [SWWND.get(), thumbs::PVWND.get(), TIPWND.get(), TRAYFLY.get()] {
            if !popup.is_null() && IsWindowVisible(popup) != 0 { InvalidateRect(popup, null(), 0); }
        }
    }
    if msg != 0 && msg == SH_MSG.get() {
        if wp == 5 && lp != 0 {
            min_rect(lp as *mut ShellHookInfo, hwnd); // HSHELL_GETMINRECT
            return 1;
        }
        let w = lp as HWND;
        match wp {
            0x8006 => FLASH.with_borrow_mut(|f| if !f.contains(&w) { f.push(w) }), // HSHELL_FLASH
            4 | 0x8004 | 2 => FLASH.with_borrow_mut(|f| f.retain(|&x| x != w)), // activated (HSHELL_WINDOWACTIVATED / RUDEAPPACTIVATED), destroyed
            _ => return 0,
        }
        InvalidateRect(hwnd, null(), 0);
        second::invalidate();
        return 0;
    }
    if msg != 0 && msg == TB_MSG.get() {
        // also our own announce(): act only when explorer's taskbar is a new window (explorer restarted / came back)
        let t = tray()[0];
        if !t.is_null() && t != EXP_TRAY.get() {
            appbar_new(hwnd);
            hide_taskbar();
            place(hwnd);
        }
        return 0;
    }
    match msg {
        msg if msg == winrust_common::fg::WM_FORCE => {
            winrust_common::fg::take_foreground(hwnd);
            return 0;
        }
        WM_PAINT => paint(hwnd),
        WM_ERASEBKGND => return 1,
        WM_TIMER if wp == 2 => {
            KillTimer(hwnd, 2);
            let h = HOT.get();
            if h != NONE && !fly::any_open() {
                let cx = tip_cx(&bar_layout(hwnd), h);
                // an app button with windows shows their live previews (#92), anything else its tip
                if !thumbs::show_preview(h, cx) {
                    thumbs::hide_preview();
                    show_tip(tip_text(h), cx);
                }
            }
        }
        WM_TIMER if wp == 6 => hide_tip(hwnd), // the volume readout after a wheel turn
        WM_TIMER if wp == 3 => fs_update(hwnd),
        WM_TIMER if wp == 7 => {
            KillTimer(hwnd, 7);
            let (tid, before, next) = LANG_TRY.get();
            if GetKeyboardLayout(tid) as usize == before && !system_switcher() {
                // no explorer, so no system switcher to fall back on: ask the app's top-level window as well (some apps
                // only listen there, not on the focused child)
                PostMessageW(app_window(), WM_INPUTLANGCHANGEREQUEST, 0, next as isize);
            } else if GetKeyboardLayout(tid) as usize == before {
                let w = app_window();
                if GetForegroundWindow() != w {
                    force_fg(w); // Win+Space switches the window in front: put the app back there first
                }
                keys(&[VK_LWIN, VK_SPACE]); // the app ignored the request: the system switcher always works (with explorer)
            }
            refresh_lang();
        }
        WM_TIMER if wp == LANG_TIMER => {
            if IsWindowVisible(hwnd) != 0 {
                refresh_lang();
            }
        }
        LANG_READY => lang_ready(hwnd),
        GLAZE_REDRAW => {
            InvalidateRect(hwnd, null(), 0);
            second::invalidate();
        }
        STATUS_REFRESH => {
            refresh_status();
            repaint_if_changed(hwnd, false);
        }
        WIFI_READY => {
            status::sync_wifi_cache();
            repaint_if_changed(hwnd, false);
        }
        WM_TIMER if wp == 9 => _ = InvalidateRect(hwnd, null(), 0), // the next charging bar
        WM_TIMER if wp == 4 => {
            InvalidateRect(hwnd, null(), 0);
        }
        WM_TIMER if wp == 5 => bar_step(hwnd),
        WIN_START => fly::toggle(fly::Kind::Start),
        ALT_TAB => alt_tab(wp == 1),
        WIN_NUM => win_num(wp),
        WIN_X => start_menu(),
        WIN_V => {
            let (x, w) = bar_x_w();
            hist::show(hwnd, x + w / 2);
        }
        0x031D => hist::on_update(hwnd), // WM_CLIPBOARDUPDATE
        NEXT_LANG => next_lang(hwnd, wp == 1),
        TILE_WINDOWS => tile_windows(),
        ALT_UP if wp == 2 => alt_close(SW.with_borrow(|(_, i)| *i)),
        ALT_UP => alt_done(wp == 1),
        TOAST => {
            let fresh: Vec<notif::Note> = notif::FRESH.lock().unwrap().drain(..).collect();
            if opt(Opt::Island) != 0 {
                if opt(Opt::IslandHideToasts) != 0 {
                    SUPPRESS_TOAST_UNTIL.store(GetTickCount64() + 2500, Relaxed);
                    sweep_windows_toasts();
                }
                island::push_notifications(fresh);
            } else if !EXPLORER_UP.load(Relaxed) && !fly::any_open() {
                let text = fresh.iter().map(|n| format!("{}\n{}", n.app, n.text)).collect::<Vec<_>>().join("\n\n");
                if !text.is_empty() {
                    show_tip(text, tip_cx(&bar_layout(hwnd), CLOCK));
                    SetTimer(hwnd, 6, 6000, None);
                }
            }
        }
        SNIP if wp == 1 && opt(Opt::PrtScRegion) == 0 => screenshot_notice(hwnd),
        SNIP if wp == 2 => clip_notice(hwnd),
        SNIP if wp == 3 => rec::toggle(),
        SNIP if wp == 4 => rec::notice(hwnd),
        SNIP => clip::start(),
        VOLKEY => {
            if wp == 2 { toggle_mute() } else { add_volume(if wp == 0 { 4 } else { -4 }) }
            KillTimer(hwnd, 2);
            show_tip(vol_tip(), tip_cx(&bar_layout(hwnd), VOL_I));
            SetTimer(hwnd, 6, 1200, None);
            InvalidateRect(hwnd, null(), 0);
        }
        WM_DROPFILES => on_drop(hwnd, wp as HDROP),
        WM_TIMER if wp == 8 => {
            // window events since the last look (win_event): one refresh for the whole burst
            KillTimer(hwnd, 8);
            WIN_DIRTY.set(false);
            hide_taskbar_if_shown();
            refresh_windows();
            repaint_if_changed(hwnd, false);
        }
        WM_TIMER => {
            hide_taskbar_if_shown();
            if work_area_drifted() && may_fix_drift() { place(hwnd); }
            // slid away (auto-hide): poll wifi/battery/audio only every 5 s; everything refreshes when it slides back
            if IsWindowVisible(hwnd) == 0 && !fly::any_open() && TICK.get() % 5 != 0 {
                TICK.set(TICK.get() + 1);
                rem::check();
                fs_update(hwnd);
                keep_in_place(hwnd);
                return 0;
            }
            refresh_status();
            if widgets::poll() {
                // a mod's widget text changed (a file date check, once a second); this tick may run on another window.
                // Only that strip is repainted: a pill keeps its width, so nothing else on the bar has to move (#466)
                let bar = BAR.load(Relaxed) as HWND;
                let l = bar_layout(bar);
                let mut cr: RECT = zeroed();
                GetClientRect(bar, &mut cr);
                let strip = RECT { left: (l.wid.0 - sc(4)).max(0), top: 0, right: (l.wid.1 + sc(4)).min(cr.right), bottom: cr.bottom };
                if strip.right > strip.left {
                    InvalidateRect(bar, &strip, 0);
                }
            }
            if TICK.get() % 5 == 0 {
                refresh_windows(); // safety net for a window event the hook did not report
            }
            fs_update(hwnd); // style switches (auto-hide, dock) take effect without a window event
            drag_hover(hwnd);
            keep_in_place(hwnd);
            repaint_if_changed(hwnd, true);
        }
        WM_MOUSEMOVE => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = (lp >> 16) as i16 as i32;
            BUTTON_DRAG.with_borrow_mut(|d| if let Some(d) = d { d.cur_x = x; if (x - d.start_x).abs() >= sc(4) || (y - d.start_y).abs() >= sc(4) { d.moved = true; } });
            let moving = BUTTON_DRAG.with_borrow(|d| d.as_ref().filter(|d| d.moved).map(|d| d.button.clone()));
            if let Some(from) = moving {
                if let Some(to) = drag_target(hwnd, x, y) { reorder_buttons(from, to); }
                hide_tip(hwnd);
                InvalidateRect(hwnd, null(), 0);
                return 0;
            }
            let h = hit(hwnd, (lp & 0xffff) as i16 as i32, (lp >> 16) as i16 as i32);
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            TrackMouseEvent(&mut tme);
            if HOT.replace(h) != h {
                hide_tip(hwnd);
                if h != NONE {
                    SetTimer(hwnd, 2, 450, None);
                }
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_MOUSELEAVE => {
            hide_tip(hwnd);
            HOT.set(-1);
            InvalidateRect(hwnd, null(), 0);
        }
        WM_MOUSEWHEEL => {
            if !vert() && glaze::active() {
                let mut pt: POINT = zeroed();
                if GetCursorPos(&mut pt) != 0 && ScreenToClient(hwnd, &mut pt) != 0 {
                    if glaze::point_in_strip(bar_layout(hwnd).glaze_x, pt.x) {
                        glaze::cycle_workspace(((wp >> 16) as i16) < 0);
                        return 0;
                    }
                }
            }
            add_volume(if (wp >> 16) as i16 > 0 { 2 } else { -2 }); // wheel anywhere on the bar = volume
            press(VOL_I); // the speaker flashes so it is clear what the wheel changed
            KillTimer(hwnd, 2);
            if !fly::any_open() {
                show_tip(vol_tip(), tip_cx(&bar_layout(hwnd), VOL_I)); // and the level shows above it for a moment
                SetTimer(hwnd, 6, 1200, None);
            }
            InvalidateRect(hwnd, null(), 0);
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = (lp >> 16) as i16 as i32;
            let h = hit(hwnd, x, y);
            if msg == WM_LBUTTONDOWN {
                if let Some(button) = button_key(h) {
                    let grab = if vert() { 0 } else { (x - bar_layout(hwnd).btn_pos(h)).clamp(0, bar_layout(hwnd).bw) };
                    BUTTON_DRAG.set(Some(ButtonDrag { button, start_x: x, start_y: y, moved: false, grab, cur_x: x }));
                    SetCapture(hwnd);
                    hide_tip(hwnd);
                    press(h);
                    InvalidateRect(hwnd, null(), 0);
                    return 0;
                }
            }
            let x = if vert() { (lp >> 16) as i16 as i32 } else { x }; // position along the bar
            hide_tip(hwnd);
            thumbs::hide_preview();
            if h != NONE {
                press(h);
            }
            if h == NONE && msg == WM_RBUTTONDOWN {
                fly::context_menu(x); // right click on an empty spot
            } else if h >= 1 && msg == WM_RBUTTONDOWN {
                app_menu(hwnd, h);
            } else {
                click(h, msg == WM_LBUTTONDOWN, msg == WM_MBUTTONDOWN);
            }
            InvalidateRect(hwnd, null(), 0);
        }
        WM_LBUTTONUP => {
            let drag = BUTTON_DRAG.take();
            if let Some(drag) = drag {
                ReleaseCapture();
                let target = hit(hwnd, (lp & 0xffff) as i16 as i32, (lp >> 16) as i16 as i32);
                if drag.moved {
                    if let Some(to) = drag_target(hwnd, (lp & 0xffff) as i16 as i32, (lp >> 16) as i16 as i32) { reorder_buttons(drag.button, to); }
                    save_button_order();
                } else if button_key(target).as_ref() == Some(&drag.button) {
                    click(target, true, false);
                }
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_CAPTURECHANGED => { if BUTTON_DRAG.take().is_some_and(|d| d.moved) { save_button_order(); } }
        CALLBACK => {
            if wp == ABN_FULLSCREENAPP as usize {
                fs_update(hwnd);
            } else if wp == ABN_POSCHANGED as usize && may_fix_drift() {
                place(hwnd);
            }
        }
        WM_DISPLAYCHANGE => place(hwnd),
        WM_SETTINGCHANGE if wp == SPI_SETWORKAREA as usize => {
            if work_area_drifted() && may_fix_drift() { place(hwnd); }
        }
        WM_DESTROY => {
            lang::stop();
            let mut ab: APPBARDATA = zeroed();
            ab.cbSize = size_of::<APPBARDATA>() as u32;
            ab.hWnd = hwnd;
            SHAppBarMessage(ABM_REMOVE, &mut ab);
            set_work_area(RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }); // ours: give the strip back
            second::release();
            show_taskbar(OLD_STATE.get());
            forget_taskbar_state();
            DestroyWindow(HOST.replace(null_mut()));
            announce(); // icons go back to explorer's tray
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

fn main() {
    unsafe {
        if std::env::args().any(|a| a == "--restore") {
            show_taskbar(saved_taskbar_state().unwrap_or(ABS_ALWAYSONTOP as usize));
            forget_taskbar_state();
            set_work_area(RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }); // a killed bar's reserved strip
            second::restore_work_areas();
            announce(); // a killed bar took its tray icons with it; apps re-register with explorer
            return;
        }
        if std::env::args().any(|a| a == "--shot") {
            SetProcessDPIAware();
            let dc = GetDC(null_mut());
            SCALE.set(GetDeviceCaps(dc, LOGPIXELSX as i32) as f32 / 96.0);
            ReleaseDC(null_mut(), dc);
            let (mut tok, mut inp): (usize, GdiplusStartupInput) = (0, zeroed());
            inp.GdiplusVersion = 1;
            GdiplusStartup(&mut tok, &inp, null_mut());
            screenshot();
            return;
        }
        // `topbar --preview quick|wifi|menu|settings`: one flyout (or the settings window) on its own (no bar, no hooks), to look
        // at a style change; the process is closed by hand
        if let Some(p) = std::env::args().skip_while(|a| a != "--preview").nth(1) {
            SetProcessDPIAware();
            let (mut tok, mut inp): (usize, GdiplusStartupInput) = (0, zeroed());
            inp.GdiplusVersion = 1;
            GdiplusStartup(&mut tok, &inp, null_mut());
            fly::init(GetModuleHandleW(null()));
            fly::PREVIEW.store(true, Relaxed);
            if p == "settings" {
                settings::bar_settings();
            } else if p == "menu" {
                // an app button's menu with three windows, laid out like app_menu's; nothing in it acts
                let row = |t: &str| fly::MItem::new(t).closable();
                let items = vec![
                    row("README.md - Notepad"),
                    row("notes.txt - Notepad"),
                    row("todo.txt - Notepad"),
                    fly::MItem::new(t!("Новое окно", "New window", ja: "新しいウィンドウ", pt: "Nova janela", zh: "新建窗口", es: "Nueva ventana", de: "Neues Fenster", fr: "Nouvelle fenêtre", tr: "Yeni pencere", tw: "開啟新視窗")).sep(),
                    fly::MItem::new(t!("Закрыть все окна", "Close all windows", ja: "すべてのウィンドウを閉じる", pt: "Fechar todas as janelas", zh: "关闭所有窗口", es: "Cerrar todas las ventanas", de: "Alle Fenster schließen", fr: "Fermer toutes les fenêtres", tr: "Tüm pencereleri kapat", tw: "關閉所有視窗")).hint("Alt+F4").sep(),
                    fly::MItem::new(t!("Завершить процесс", "End process", ja: "プロセスを終了", pt: "Finalizar processo", zh: "结束进程", es: "Finalizar proceso", de: "Prozess beenden", fr: "Terminer le processus", tr: "İşlemi sonlandır", tw: "結束處理程序")).danger(),
                ];
                let sub = tf!("Запущено · {}", "Running · {}", ja: "実行中 · {}", pt: "Em execução · {}", zh: "运行中 · {}", es: "En ejecución · {}", de: "Aktiv · {}", fr: "En cours · {}", tr: "Çalışıyor · {}", tw: "執行中 · {}", windows_ru(3));
                fly::menu(GetSystemMetrics(SM_CXSCREEN) / 2, Some((null_mut(), "\u{E8A5}", "Notepad".into(), sub)), items, |_| {});
                fly::menu_closer(|_| {});
            } else {
                fly::toggle(if p == "wifi" { fly::Kind::Wifi } else { fly::Kind::Quick });
            }
            let mut msg: MSG = zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            return;
        }
        // Atomic single-instance guard (FindWindow alone raced when two launchers started us at once); the handle lives until exit.
        let m = windows_sys::Win32::System::Threading::CreateMutexW(null(), 0, wide("Local\\topbar-single").as_ptr());
        if m.is_null() || GetLastError() == ERROR_ALREADY_EXISTS || !FindWindowW(wide("topbar").as_ptr(), null()).is_null() {
            return; // already running
        }
        // our Shell_TrayWnd up before Explorer's kept a sign-in Explorer from becoming the shell (no Settings, no Win+I)
        winrust_common::settings::wait_for_explorer(std::time::Duration::from_secs(45));
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // Without explorer nobody hides minimized windows: they sit as small caption stubs at the bottom left of the screen.
        // ARW_HIDE moves them off screen (this session only: fWinIni 0 does not touch the saved setting).
        let mut mm: MINIMIZEDMETRICS = zeroed();
        mm.cbSize = size_of::<MINIMIZEDMETRICS>() as u32;
        if SystemParametersInfoW(SPI_GETMINIMIZEDMETRICS, mm.cbSize, &mut mm as *mut _ as *mut _, 0) != 0 {
            mm.iArrange |= ARW_HIDE as i32;
            SystemParametersInfoW(SPI_SETMINIMIZEDMETRICS, mm.cbSize, &mut mm as *mut _ as *mut _, 0);
        }
        let (mut gtok, mut gin): (usize, GdiplusStartupInput) = (0, zeroed());
        gin.GdiplusVersion = 1;
        GdiplusStartup(&mut gtok, &gin, null_mut()); // anti-aliased shapes; fill() falls back to GDI if this failed
        TB_MSG.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
        SH_MSG.set(RegisterWindowMessageW(wide("SHELLHOOK").as_ptr()));
        SetProcessDPIAware();
        let dc = GetDC(null_mut());
        SCALE.set(GetDeviceCaps(dc, LOGPIXELSX as i32) as f32 / 96.0);
        ReleaseDC(null_mut(), dc);
        // our own list once the user moved an icon; before that, what Windows 11 shows on its taskbar
        SHOWN.set(std::fs::read_to_string(appdata_file("topbar-tray.txt")).ok().map(|s| s.lines().map(str::to_string).collect()).or_else(windows_promoted));
        load_pins();
        fly::init(GetModuleHandleW(null()));
        thread::spawn(fly::load_apps);
        start_full::warm_recent();
        glaze::start();
        thread::spawn(winrust_common::eco::auto_loop); // efficiency mode for background CPU hogs while the Game profile is on
        thread::spawn(winrust_common::mem::auto_loop); // standby purge when memory runs short, switched on from the task manager's Speed page
        let hi = GetModuleHandleW(null());
        let class = wide("topbar");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hi, hCursor: LoadCursorW(null_mut(), IDC_ARROW), lpszClassName: class.as_ptr(), ..zeroed() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, class.as_ptr(), class.as_ptr(), WS_POPUP, 0, 0, GetSystemMetrics(SM_CXSCREEN), bar_h(), null_mut(), null_mut(), hi, null());
        // Our own Shell_TrayWnd (hidden, topmost, so apps find it before explorer's): apps register their tray icons here.
        let tc = wide("Shell_TrayWnd");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(tray_proc), hInstance: hi, lpszClassName: tc.as_ptr(), ..zeroed() });
        HOST.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, tc.as_ptr(), null(), WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), hi, null()));
        // The bar may run elevated while apps and explorer do not; UIPI would drop their messages to us (icon data, appbar callbacks).
        ChangeWindowMessageFilterEx(HOST.get(), WM_COPYDATA, MSGFLT_ALLOW, null_mut());
        // ITaskbarList::HrInit reads the task band from this property of the first Shell_TrayWnd, which is ours: without it
        // HrInit failed (E_NOTIMPL) for every app while the bar ran. DeleteTab / AddTab then come here (tray_proc).
        SetPropW(HOST.get(), wide("TaskbandHWND").as_ptr(), HOST.get());
        ChangeWindowMessageFilterEx(HOST.get(), SH_MSG.get(), MSGFLT_ALLOW, null_mut());
        ChangeWindowMessageFilterEx(hwnd, CALLBACK, MSGFLT_ALLOW, null_mut());
        ChangeWindowMessageFilterEx(hwnd, TB_MSG.get(), MSGFLT_ALLOW, null_mut()); // explorer restarted (it runs unelevated)
        // files dragged from a normal-rights app onto the (elevated) bar: Start button = add to Start, elsewhere = pin
        DragAcceptFiles(hwnd, 1);
        for m in [WM_DROPFILES, 0x49 /* WM_COPYGLOBALDATA */, WM_COPYDATA] {
            ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, null_mut());
        }
        let fc = wide("topbar_trayfly");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(fly_proc), hInstance: hi, hCursor: LoadCursorW(null_mut(), IDC_ARROW), lpszClassName: fc.as_ptr(), ..zeroed() });
        TRAYFLY.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED, fc.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), hi, null()));
        let tipc = wide("topbar_tip");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(tip_proc), hInstance: hi, lpszClassName: tipc.as_ptr(), ..zeroed() });
        TIPWND.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, tipc.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), hi, null()));
        let swc = wide("topbar_alttab");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(sw_proc), hInstance: hi, lpszClassName: swc.as_ptr(), ..zeroed() });
        SWWND.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, swc.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), hi, null()));
        let pvc = wide("topbar_preview");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(thumbs::pv_proc), hInstance: hi, hCursor: LoadCursorW(null_mut(), IDC_ARROW), lpszClassName: pvc.as_ptr(), ..zeroed() });
        thumbs::PVWND.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, pvc.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), hi, null()));
        OLD_STATE.set(remember_taskbar_state());
        appbar_new(hwnd);
        // Without explorer nobody is the "taskman" window, so Windows treats minimized windows as loose icons and leaves
        // them as caption stubs on the desktop. Becoming that window (what explorer's taskbar does) makes them hide properly
        // and gets us HSHELL_GETMINRECT. Only when explorer's taskbar is absent: with it running its own registration stays.
        if find_other("Shell_TrayWnd").is_null() {
            if let Some(f) = GetProcAddress(GetModuleHandleW(wide("user32.dll").as_ptr()), b"SetTaskmanWindow\0".as_ptr()) {
                std::mem::transmute::<_, unsafe extern "system" fn(HWND) -> i32>(f)(hwnd);
            }
        }
        // window events for the shell (minimize target, HSHELL_FLASH): also next to explorer, whose taskbar we hide
        RegisterShellHookWindow(hwnd);
        hide_taskbar();
        lang::init(hwnd);
        refresh_lang();
        place(hwnd);
        refresh();
        announce(); // apps already running re-add their icons to us
        SetTimer(hwnd, 1, 1000, None); // status poll; windows come from win_event
        SetTimer(hwnd, LANG_TIMER, 350, None); // Shift can change IME mode without changing the layout or focus (was 80 ms: 12 wakeups/s)
        BAR.store(hwnd as isize, Relaxed);
        hist::init(hwnd);
        island::update(); // the Dynamic Island, when it is switched on
        bar_anim(hwnd); // the bar slides in (it starts hidden above the screen)
        SetTimer(hwnd, 3, 250, None); // fullscreen watch
        windows_sys::Win32::UI::Accessibility::SetWinEventHook(0x000A, 0x000B, null_mut(), Some(snap_proc), 0, 0, 0); // EVENT_SYSTEM_MOVESIZESTART..END
        // Foreground includes our own popups, so opening Start or another panel dismisses the tray.
        windows_sys::Win32::UI::Accessibility::SetWinEventHook(0x0003, 0x0003, null_mut(), Some(win_event), 0, 0, 0);
        // Minimize start/end, create..hide, name, cloaked/uncloaked (2 = WINEVENT_SKIPOWNPROCESS). Not
        // LOCATIONCHANGE: it fires for every caret and cursor move; a fullscreen switch comes as ABN_FULLSCREENAPP and the 1 s tick
        for (a, b) in [(0x0016, 0x0017), (0x8000, 0x8003), (0x800C, 0x800C), (0x8017, 0x8018)] {
            windows_sys::Win32::UI::Accessibility::SetWinEventHook(a, b, null_mut(), Some(win_event), 0, 0, 2);
        }
        thread::spawn(|| {
            // every key waits for this thread: a game using all cores must not delay it (#308)
            windows_sys::Win32::System::Threading::SetThreadPriority(windows_sys::Win32::System::Threading::GetCurrentThread(), 15); // THREAD_PRIORITY_TIME_CRITICAL
            let mut hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook), GetModuleHandleW(null()), 0);
            // Windows silently drops a low-level hook that once answers too slowly (busy boot), leaving Win+R, Start and
            // Alt+Tab dead with no explorer to fall back on: set it again now and then. Callbacks run only inside
            // GetMessageW on this thread, so swapping here never delivers a key twice.
            SetTimer(null_mut(), 0, 30_000, None);
            let mut m: MSG = zeroed();
            while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                if m.message == WM_TIMER {
                    let new = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook), GetModuleHandleW(null()), 0);
                    if !new.is_null() {
                        if !hook.is_null() {
                            UnhookWindowsHookEx(hook);
                        }
                        hook = new;
                    }
                }
            }
        });
        let mut m: MSG = zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

#[cfg(test)]
mod pin_match_tests {
    use super::pin_of_other_exe;

    #[test]
    fn windows_find_their_pin_across_exes() {
        let up = r"c:\users\a\appdata\local\discord\update.exe";
        let app = r"c:\users\a\appdata\local\discord\app-1.0.9002\discord.exe";
        assert!(pin_of_other_exe(up, "--processStart Discord.exe", "", app, ""));
        assert!(pin_of_other_exe(up, "--processStart=\"Discord.exe\"", "", app, ""));
        assert!(pin_of_other_exe(r"c:\users\a\appdata\local\discord\app-1.0.9001\discord.exe", "", "", app, ""));
        assert!(pin_of_other_exe(r"c:\x\launcher.exe", "", "com.app", app, "com.app"));
        assert!(!pin_of_other_exe(up, "--processStart Slack.exe", "", app, ""));
        assert!(!pin_of_other_exe(r"c:\x\launcher.exe", "", "", app, ""));
        assert!(!pin_of_other_exe("", "", "", app, ""));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn switcher_close_preserves_selection_until_the_window_closes() {
        use super::*;
        use windows_sys::Win32::{
            System::{StationsAndDesktops::*, Threading::{GetCurrentProcessId, GetCurrentThreadId}},
            UI::Accessibility::{SetWinEventHook, UnhookWinEvent},
        };

        unsafe extern "system" fn app_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            if msg == WM_CLOSE && GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0 { return 0; } // the app vetoes close
            DefWindowProcW(hwnd, msg, wp, lp)
        }

        unsafe {
            let original = GetThreadDesktop(GetCurrentThreadId());
            let desk_name = wide(&format!("WinRustCloseTest-{}", std::process::id()));
            let desk = CreateDesktopW(desk_name.as_ptr(), null(), null(), 0, DESKTOP_CREATEWINDOW | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS, null());
            assert!(!desk.is_null());
            assert_ne!(SetThreadDesktop(desk), 0);
            let hi = GetModuleHandleW(null());
            let (switcher_class, app_class) = (wide("WinRustTestSwitcher"), wide("WinRustTestCloseApp"));
            let classes: [(&[u16], WNDPROC); 2] = [(&switcher_class, Some(sw_proc)), (&app_class, Some(app_proc))];
            for (class, proc) in classes {
                RegisterClassW(&WNDCLASSW { lpfnWndProc: proc, hInstance: hi, lpszClassName: class.as_ptr(), ..zeroed() });
            }
            let sw = CreateWindowExW(WS_EX_NOACTIVATE, switcher_class.as_ptr(), null(), WS_POPUP, 0, 0, 240, 100, null_mut(), null_mut(), hi, null());
            let app = || CreateWindowExW(0, app_class.as_ptr(), wide("Test app").as_ptr(), WS_POPUP | WS_VISIBLE | WS_MINIMIZEBOX, 30, 30, 200, 100, null_mut(), null_mut(), hi, null());
            let [pointed, selected] = [app(), app()];
            assert!([sw, pointed, selected].iter().all(|w| !w.is_null()));
            ShowWindow(pointed, SW_SHOWMINNOACTIVE);
            SWWND.set(sw);
            SW_MON.set(RECT { left: 0, top: 0, right: 1920, bottom: 1080 });
            SW.set((vec![pointed, selected], 1));
            SW_CARDS.set((vec![
                RECT { left: 10, top: 10, right: 100, bottom: 90 },
                RECT { left: 110, top: 10, right: 200, bottom: 90 },
            ], Vec::new()));
            ShowWindow(sw, SW_SHOWNOACTIVATE);

            let opt = &opt_vals()[Opt::NoAltHover as usize];
            let saved = opt.swap(1, Relaxed);
            let first_card = (50 << 16) | 50;
            SW_PT.set(Some(cursor()));
            SendMessageW(sw, WM_MOUSEMOVE, 0, first_card);
            assert!(SW_HOVER.get().is_none(), "a card appearing under a still mouse must not pick it");
            SW_PT.set(None);
            SendMessageW(sw, WM_MOUSEMOVE, 0, first_card);
            assert_eq!(SW_HOVER.get(), Some(0));
            assert_eq!(SW.with_borrow(|(_, i)| *i), 1);
            SendMessageW(sw, WM_MOUSELEAVE, 0, 0);
            assert!(SW_HOVER.get().is_none());
            opt.store(0, Relaxed);
            SendMessageW(sw, WM_MOUSEMOVE, 0, first_card);
            assert_eq!(SW.with_borrow(|(_, i)| *i), 0, "hover still picks a window when enabled");
            opt.store(1, Relaxed);
            alt_tab(false);

            let close = SW_CARDS.with_borrow(|(cards, _)| thumbs::close_rect(&cards[0]));
            let at_close = ((close.top + 2) << 16 | (close.left + 2)) as isize;
            let click_close = || {
                SendMessageW(sw, WM_MOUSEMOVE, 0, at_close);
                SendMessageW(sw, WM_LBUTTONDOWN, 0, at_close);
                SendMessageW(sw, WM_LBUTTONUP, 0, at_close);
            };
            let dispatch_close = |target| {
                let mut msg: MSG = zeroed();
                assert_ne!(PeekMessageW(&mut msg, target, WM_CLOSE, WM_CLOSE, PM_REMOVE), 0);
                DispatchMessageW(&msg);
            };
            click_close();
            dispatch_close(pointed);
            SW.with_borrow(|(wins, i)| assert_eq!((wins.as_slice(), *i), (&[pointed, selected][..], 1)));
            assert_ne!(IsIconic(pointed), 0, "requesting close must not restore the other window");
            wndproc(sw, ALT_UP, 2, 0); // Delete still requests close on the selected card.
            dispatch_close(selected);
            assert_ne!(IsWindowVisible(sw), 0);

            let hook = SetWinEventHook(0x8001, 0x8003, null_mut(), Some(win_event), GetCurrentProcessId(), GetCurrentThreadId(), 0);
            assert!(!hook.is_null());
            SetWindowLongPtrW(pointed, GWLP_USERDATA, 1);
            click_close();
            dispatch_close(pointed);
            assert_eq!(IsWindow(pointed), 0);
            let start = std::time::Instant::now();
            while SW.with_borrow(|(wins, _)| wins.len()) > 1 && start.elapsed().as_secs() < 2 {
                let mut msg: MSG = zeroed();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 { DispatchMessageW(&msg); }
                thread::sleep(std::time::Duration::from_millis(10));
            }
            UnhookWinEvent(hook);
            SW.with_borrow(|(wins, i)| assert_eq!((wins.as_slice(), *i), (&[selected][..], 0)));
            assert_ne!(IsWindowVisible(sw), 0);

            opt.store(saved, Relaxed);
            alt_done(true);
            DestroyWindow(sw);
            DestroyWindow(selected);
            SWWND.set(null_mut());
            UnregisterClassW(app_class.as_ptr(), hi);
            UnregisterClassW(switcher_class.as_ptr(), hi);
            SetThreadDesktop(original); // best effort: fails while a system window (IME) is left on the thread, which ends here anyway
            CloseDesktop(desk);
        }
    }

    #[test]
    fn win_x_letters_sit_on_their_items() {
        let targets: Vec<&str> = super::WINX_TOOLS.iter().chain(super::WINX_POWER.iter()).map(|t| t.5).collect();
        assert_eq!(targets.len(), super::WINX_KEYS.len(), "an item without a letter (or a letter without an item)");
        let key = |to: &str| super::WINX_KEYS[targets.iter().position(|&t| t == to).unwrap()];
        // the letters Windows' own Win+X menu uses
        for (to, k) in [("mblctr.exe", "b"), ("ms-settings:appsfeatures", "f"), ("powercfg.cpl", "o"), ("eventvwr.msc", "v"), ("ms-settings:about", "y"),
            ("devmgmt.msc", "m"), ("ms-settings:network", "w"), ("diskmgmt.msc", "k"), ("compmgmt.msc", "g"), ("!term", "i"), ("taskmgr.exe", "t"),
            ("ms-settings:", "n"), ("shell:MyComputerFolder", "e"), ("!run", "r"), ("!desktop", "d"), ("!sleep", "us"), ("!hibernate", "uh"),
            ("!restart", "ur"), ("!shutdown", "uu")]
        {
            assert_eq!(key(to), k, "{to}");
        }
    }

    #[test]
    fn a_nudge_does_not_pick_an_alt_tab_card() {
        assert!(super::nudged((500, 300), (500, 300), 10)); // the switcher appeared under a still pointer
        assert!(super::nudged((500, 300), (507, 296), 10)); // the hand on the mouse while typing
        assert!(!super::nudged((500, 300), (512, 300), 10)); // a real move: the pointer picks
        assert!(!super::nudged((500, 300), (500, 280), 10));
    }

    #[test]
    fn an_overlay_of_a_tray_app_gets_no_button() {
        use super::{app_style, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW};
        const NOACTIVATE: u32 = 0x0800_0000;
        assert!(app_style(0), "an ordinary window");
        assert!(app_style(WS_EX_APPWINDOW));
        assert!(app_style(WS_EX_TOOLWINDOW | WS_EX_APPWINDOW), "a tool window that asks for a button");
        assert!(!app_style(WS_EX_TOOLWINDOW), "a plain tool window");
        assert!(!app_style(WS_EX_TOOLWINDOW | WS_EX_APPWINDOW | NOACTIVATE), "a full-screen layer that cannot be activated");
        assert!(app_style(NOACTIVATE), "no-activate alone is not a tool window: it keeps its button");
    }

    #[test]
    fn work_area_fights_end() {
        let mut g = (0, 0);
        let ok: Vec<bool> = (0..5).map(|i| { let (n, ok) = super::drift_gate(g, 1000 + i); g = n; ok }).collect();
        assert_eq!(ok, [true, true, true, false, false]);
        assert!(super::drift_gate(g, 70_000).1);
    }

    #[test]
    fn magnet_picks_the_nearest_edge_within_reach() {
        let r = windows_sys::Win32::Foundation::RECT { left: 105, top: 50, right: 505, bottom: 350 };
        assert_eq!(super::magnet(r, &[100, 900], &[0, 1000], 14), (-5, 0)); // left edge to 100
        assert_eq!(super::magnet(r, &[512, 100], &[], 14), (-5, 0)); // 105->100 (5) beats 505->512 (7)
        assert_eq!(super::magnet(r, &[515], &[340], 14), (10, -10)); // right edge to 515, bottom to 340
        assert_eq!(super::magnet(r, &[130, 0], &[80], 14), (0, 0)); // nothing close enough
    }

    #[test]
    fn a_far_off_appbar_edge_goes_back_to_the_screen_edge() {
        assert_eq!(super::sane_edge(48, 1080), 48); // another bar below ours: stack above it
        assert_eq!(super::sane_edge(540, 1080), 0); // half the screen (#106)
        assert_eq!(super::sane_edge(-20, 1080), 0);
    }

    /// The clock cell is measured from the time and the date in the bar's own fonts, so the air around the block is the
    /// same in every language, and the date of a locale still fits (no ellipsis, no clipped slash).
    #[test]
    fn clock_cell_fits_every_locale() {
        use super::*;
        const LOCALES: [(u32, &str); 5] = [(0x0409, "en-US"), (0x0419, "ru-RU"), (0x0411, "ja-JP"), (0x0416, "pt-BR"), (0x0804, "zh-CN")];
        let prev = opt_vals()[Opt::NoDate as usize].swap(0, Relaxed);
        unsafe {
            SCALE.set(2.0); // the 200 % case, the tightest one: everything else scales with it
            let [f_time, f_date] = mono_fonts(); // the fonts the bar paints the clock with
            let dc = CreateCompatibleDC(null_mut());
            for (locale, name) in LOCALES {
                let (tm, dt) = clock_texts_of(locale);
                let (tw, dw) = (text_size(dc, f_time, &tm).0, text_size(dc, f_date, &dt).0);
                let w = clock_cell_w(tw, dw);
                assert!(tw <= w - 2 * sc(CLOCK_PAD), "{name}: the time {tm} does not fit its cell");
                assert!(dw <= w - 2 * sc(CLOCK_PAD), "{name}: the date {dt} does not fit its cell");
                assert!(w >= sc(CLOCK_MIN), "{name}: the cell is narrower than the minimum");
            }
            opt_vals()[Opt::NoDate as usize].store(1, Relaxed);
            let w_time_only = clock_cell_w(sc(34), sc(70));
            assert!(w_time_only >= sc(48) && w_time_only < sc(CLOCK_MIN));
            DeleteDC(dc);
        }
        opt_vals()[Opt::NoDate as usize].store(prev, Relaxed);
    }

    /// The right group ends where its last icon ends: a wider slot was the hole between the volume icon and the clock
    /// (and a battery panel under a click on empty space).
    #[test]
    fn system_group_is_as_wide_as_it_draws() {
        use super::*;
        let prev = opt_vals()[Opt::NoBatPct as usize].swap(0, Relaxed);
        BAT.set((-1, false)); // a desktop: no battery in the group
        assert_eq!(sys_w(), SYS_LANG + SYS_WIFI + SYS_VOL + SYS_END);
        BAT.set((80, false));
        assert_eq!(sys_w(), SYS_LANG + SYS_WIFI + SYS_VOL + SYS_BAT + SYS_END);
        opt_vals()[Opt::NoBatPct as usize].store(1, Relaxed);
        assert_eq!(sys_w(), SYS_LANG + SYS_WIFI + SYS_VOL + SYS_BAT_W + 6 + SYS_END);
        BAT.set((-1, false));
        opt_vals()[Opt::NoBatPct as usize].store(prev, Relaxed);
    }

    #[test]
    fn battery_eco_drops_acrylic_only_on_battery() {
        use super::*;
        let v = opt_vals();
        let (pe, pa) = (v[Opt::BatteryEco as usize].swap(1, Relaxed), v[Opt::Acrylic as usize].swap(1, Relaxed));
        let prev_bat = BAT.get();
        BAT.set((80, false));
        assert!(on_battery_eco());
        assert!(!bar_uses_acrylic());
        BAT.set((80, true));
        assert!(!on_battery_eco());
        BAT.set((-1, false)); // desktop: no battery, never eco
        assert!(!on_battery_eco());
        BAT.set(prev_bat);
        v[Opt::BatteryEco as usize].store(pe, Relaxed);
        v[Opt::Acrylic as usize].store(pa, Relaxed);
    }

    #[test]
    fn borderless_games_count_as_fullscreen() {
        use super::{RECT, covers_monitor};
        let m = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(covers_monitor(m, m, false, false)); // plain borderless / exclusive fullscreen
        assert!(covers_monitor(m, m, true, false)); // borderless window that kept its caption style
        // Minecraft (SDL_app): caption style, not maximized, sized one pixel past the monitor — still fullscreen
        assert!(covers_monitor(RECT { left: 0, top: 0, right: 1921, bottom: 1080 }, m, true, false));
        assert!(!covers_monitor(RECT { left: -8, top: -8, right: 1928, bottom: 1088 }, m, true, true)); // framed maximized window (#88)
        assert!(!covers_monitor(m, m, true, true)); // a maximized window is never a game
        assert!(!covers_monitor(RECT { left: -8, top: -8, right: 1928, bottom: 1088 }, m, true, false)); // same, IsZoomed false (#237)
        assert!(!covers_monitor(RECT { left: 0, top: 0, right: 1920, bottom: 1032 }, m, false, false)); // leaves the bar's strip
    }

    #[test]
    fn a_middle_click_goes_round_the_monitors() {
        let m = [[0, 0, 1000, 1000], [1000, 0, 3000, 500]];
        assert_eq!(super::next_spot((500, 500), &m), Some((2000, 250)));
        assert_eq!(super::next_spot((2000, 250), &m), Some((500, 500)));
        assert_eq!(super::next_spot((500, 500), &m[..1]), None);
    }

    #[test]
    fn a_window_keeps_its_place_on_the_next_monitor() {
        let r = |l, t, rr, b| super::RECT { left: l, top: t, right: rr, bottom: b };
        let (a, b) = ([0, 0, 1920, 1080], [1920, 0, 3200, 1024]);
        assert_eq!(super::same_spot(r(100, 50, 900, 650), a, b), (2020, 50));
        assert_eq!(super::same_spot(r(1200, 600, 1900, 1070), a, b), (2500, 554)); // pulled in
        assert_eq!(super::same_spot(r(0, 0, 1920, 1080), a, b), (1920, 0)); // bigger than the monitor: its corner
    }

    #[test]
    fn slots_follow_the_hidden_buttons_and_start() {
        use super::{SEARCH, TASKVIEW, slot_key};
        let row = |lead: &[i32], first, corner| (0..4).map(|i| slot_key(i, lead, first, corner)).collect::<Vec<_>>();
        assert_eq!(row(&[SEARCH, TASKVIEW], false, false), [SEARCH, TASKVIEW, 0, 1]);
        assert_eq!(row(&[SEARCH, TASKVIEW], true, false), [0, SEARCH, TASKVIEW, 1]);
        assert_eq!(row(&[SEARCH, TASKVIEW], true, true), [SEARCH, TASKVIEW, 1, 2]); // Start in the corner
        assert_eq!(row(&[TASKVIEW], false, false), [TASKVIEW, 0, 1, 2]);
        assert_eq!(row(&[], true, false), [0, 1, 2, 3]);
        assert_eq!(row(&[], false, true), [1, 2, 3, 4]);
    }

    #[test]
    fn pinned_and_running_items_can_be_reordered_together() {
        use super::DragButton::{Pin, Window};
        let mut items = vec![Pin(vec![1]), Window(42), Pin(vec![2])];
        assert!(super::move_item(&mut items, 0, 1));
        assert!(matches!(items.as_slice(), [Window(42), Pin(_), Pin(_)]));
        assert!(super::move_item(&mut items, 2, 0));
        assert!(matches!(items.as_slice(), [Pin(_), Window(42), Pin(_)]));
    }
    #[test]
    fn drag_accepts_gaps_and_edges_without_targeting_start() {
        assert_eq!(super::drag_slot(208, 100, 40, 4, 5, 400, 1), Some(1));
        assert_eq!(super::drag_slot(232, 100, 40, 4, 5, 400, 1), Some(2));
        assert_eq!(super::drag_slot(399, 100, 40, 4, 5, 400, 1), Some(4));
        assert_eq!(super::drag_slot(400, 100, 40, 4, 5, 400, 1), None);
        // search and Task View before Start: the first button after Start is three slots in
        assert_eq!(super::drag_slot(100 + 3 * 44, 100, 40, 4, 5, 400, 2), Some(1));
    }
    #[test]
    fn network_icon_state() {
        use super::{INET, Link, WIFI, arcs_lit, net};
        let at = |q: i32, inet: bool| {
            WIFI.set(q);
            INET.set(inet);
            net()
        };
        assert!(at(80, true) == Link::Wifi(80));
        assert!(at(80, false) == Link::NoInternet(80)); // wifi without a way out: the warning icon
        assert!(at(-1, true) == Link::Cable);
        assert!(at(-1, false) == Link::Offline); // nothing at all: the crossed-out wifi icon
        assert_eq!((arcs_lit(0), arcs_lit(40), arcs_lit(100)), (1, 2, 3));
    }

    #[test]
    fn file_manager_windows_belong_to_the_file_explorer_pin() {
        use super::as_pinned_exe;
        let (rx, ex) = (r"c:\program files\rust-explorer\rust-explorer.exe", r"c:\windows\explorer.exe");
        assert_eq!(as_pinned_exe(rx, ex, true), ex); // the pin the user clicks gets the windows
        assert_eq!(as_pinned_exe(rx, ex, false), rx); // no such pin: the file manager's own pin keeps them
        assert_eq!(as_pinned_exe(r"c:\tools\other.exe", ex, true), r"c:\tools\other.exe");
    }

    #[test]
    fn bar_fonts_key_changes_with_icon_size() {
        let a = super::bar_fonts_key(1.0, "Segoe UI Variable", "Segoe Fluent Icons", 60);
        let b = super::bar_fonts_key(1.0, "Segoe UI Variable", "Segoe Fluent Icons", 100);
        assert_ne!(a, b);
    }

    #[test]
    fn mix_blends() {
        assert_eq!(super::mix(super::rgb(0, 0, 0), super::rgb(200, 100, 50), 0.0), super::rgb(0, 0, 0));
        assert_eq!(super::mix(super::rgb(0, 0, 0), super::rgb(200, 100, 50), 1.0), super::rgb(200, 100, 50));
        assert_eq!(super::mix(super::rgb(0, 0, 0), super::rgb(200, 100, 50), 0.5), super::rgb(100, 50, 25));
    }

    #[test]
    fn msix_family_from_package_path() {
        let f = super::msix_family(r"C:\Program Files\WindowsApps\Claude_5.11492.5.0_x64__pzs8sxrjxfjjc\app\claude.exe");
        assert_eq!(f, Some(("claude_pzs8sxrjxfjjc".into(), r"app\claude.exe".into())));
        assert_eq!(super::msix_family(r"C:\Program Files\Steam\steam.exe"), None);
    }

    #[test]
    fn stale_claude_pin_resolves_to_installed_version() {
        // real system check: skipped where the Claude package is not installed (CI)
        let old = r"c:\program files\windowsapps\claude_5.11492.5.0_x64__pzs8sxrjxfjjc\app\claude.exe";
        let Some((fam, _)) = super::msix_family(old) else { panic!() };
        let mut n = 0u32;
        let mut len = 0u32;
        unsafe { windows_sys::Win32::Storage::Packaging::Appx::GetPackagesByPackageFamily(super::wide(&fam).as_ptr(), &mut n, std::ptr::null_mut(), &mut len, std::ptr::null_mut()) };
        if n == 0 {
            return;
        }
        let tmp = std::env::temp_dir().join("topbar-msix-test.lnk");
        let _ = std::fs::remove_file(&tmp);
        unsafe {
            use windows::Win32::System::Com::*;
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let sl: windows::Win32::UI::Shell::IShellLinkW = CoCreateInstance(&windows::Win32::UI::Shell::ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            sl.SetPath(windows::core::PCWSTR(super::wide(old).as_ptr())).unwrap();
            windows::core::Interface::cast::<IPersistFile>(&sl).unwrap().Save(windows::core::PCWSTR(super::wide(&tmp.to_string_lossy()).as_ptr()), true).unwrap();
            let lnk = super::wide(&tmp.to_string_lossy());
            let new = super::fix_msix_pin(&lnk, old).expect("re-pointed");
            assert!(std::path::Path::new(&new).exists() && new.ends_with(r"\app\claude.exe"), "{new}");
            assert_eq!(super::lnk_target(&lnk), new);
        }
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod env_tests {
    #[test]
    fn expands_known_variables_only() {
        let windir = std::env::var("windir").unwrap();
        assert_eq!(super::expand_env(r"%windir%\explorer.exe"), format!(r"{windir}\explorer.exe"));
        assert_eq!(super::expand_env(r"%no_such_var_x%\a.exe"), r"%no_such_var_x%\a.exe");
        assert_eq!(super::expand_env("100% sure"), "100% sure");
    }

    #[test]
    fn parse_shell_command_exe_handles_quoted_and_unquoted() {
        assert_eq!(
            super::parse_shell_command_exe(r#""C:\Users\1\Downloads\arke.exe" "%1""#),
            Some(r"C:\Users\1\Downloads\arke.exe".to_string())
        );
        assert_eq!(
            super::parse_shell_command_exe(r"C:\Tools\files.exe %1"),
            Some(r"C:\Tools\files.exe".to_string())
        );
        assert_eq!(super::parse_shell_command_exe("   "), None);
    }
}

#[cfg(test)]
mod restore_rect_tests {
    use super::*;

    #[test]
    fn maximized_restore_rect_fits_under_a_top_bar() {
        let m = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let work = workspace(RECT { top: 40, ..m }, m);
        let mut n = RECT { left: -8, top: -8, right: 1928, bottom: 1088 };
        assert!(clamp_rect(&mut n, work));
        assert_eq!((n.left, n.top, n.right, n.bottom), (0, 0, 1920, 1040));
        assert!(!clamp_rect(&mut n, work));
    }
}

#[cfg(test)]
mod pill_tests {
    #[test]
    fn the_pill_shows_the_end_of_a_long_query() {
        assert_eq!(super::pill_text("paint"), "paint|");
        assert_eq!(super::pill_text("abcdefghijklmnopqrstuvwxyz"), "klmnopqrstuvwxyz|");
    }
}

#[cfg(test)]
mod monitor_tests {
    use super::*;

    #[test]
    fn each_bar_gets_its_own_windows() {
        let h = |n: usize| n as HWND;
        let b = |pin, wins: Vec<HWND>| Btn { pin, wins, icon: null_mut(), mon: 0, title: "win".into() };
        // window numbers double as their monitor: 1 = primary, 2 = the other one
        let (out, primary) = by_monitor(vec![b(None, vec![]), b(Some(0), vec![h(2)]), b(None, vec![h(1), h(2)])], 1, |w| w as isize);
        let got: Vec<(isize, usize, &str)> = out.iter().map(|b| (b.mon, b.wins.len(), b.title.as_str())).collect();
        assert_eq!(primary, 3); // Start, the idle pin, the loose app
        assert_eq!(got, [(0, 0, "win"), (0, 0, "win"), (0, 1, "win"), (2, 1, "win"), (2, 1, "win")]);
    }

    #[test]
    fn compute_widths_expands_labels_and_shrinks_under_crowding() {
        // Plenty of room: compact buttons stay icon_max (44), labeled buttons take label_max (160)
        assert_eq!(super::compute_widths(1000, 4, 3, 2, 16, 44, 160), (44, 160));
        // Moderate crowding: compact stays 44, labeled shrinks proportionally to fit
        assert_eq!(super::compute_widths(350, 4, 3, 2, 16, 44, 160), (44, 101));
        // Heavy crowding: both compact and labeled shrink together down to icon_min
        assert_eq!(super::compute_widths(150, 4, 3, 2, 16, 44, 160), (26, 26));
        assert_eq!(super::compute_widths(60, 4, 3, 2, 16, 44, 160), (16, 16));
    }
}

#[cfg(test)]
mod smart_hide_tests {
    #[test]
    fn only_a_window_under_the_bar_hides_it() {
        let bar = [0, 1032, 1920, 1080];
        assert!(super::in_the_way("Notepad", true, [-8, -8, 1928, 1040], bar));
        assert!(super::in_the_way("Notepad", false, [100, 600, 700, 1050], bar));
        assert!(!super::in_the_way("Notepad", false, [100, 100, 700, 900], bar));
        assert!(!super::in_the_way("RustExplorer", false, [0, 0, 1920, 1080], bar)); // the desktop
        assert!(super::in_the_way("RustExplorer", true, [0, 0, 1920, 1080], bar)); // a maximized file manager
        assert!(!super::in_the_way("Progman", false, [0, 0, 1920, 1080], bar));
    }
}

#[cfg(test)]
mod opacity_tests {
    use super::*;

    #[test]
    fn only_the_background_fades() {
        // Original WinRust layered mode
        let orig_bg = 0x0064_3210;
        assert_eq!(composite_pixel(orig_bg, orig_bg, 128), 0x8032_1908);
        assert_eq!(composite_pixel(orig_bg, 0x00FF_FFFF, 128), 0xFFFF_FFFF);
        assert_eq!(composite_pixel(orig_bg, 0xFF10_2030, 128), 0xFF10_2030);
        // Opt-in DWM Acrylic unmix mode
        let bg = 0x0020_2020; // dark Fluent background
        assert_eq!(unmix_pixel(bg, bg), 0); // untouched background -> pure DWM Acrylic glass
        let hover = unmix_pixel(bg, 0x002E_2E2E); // subtle hover pill -> soft translucent glass
        let hover_a = hover >> 24;
        assert!((10..=24).contains(&hover_a), "hover alpha was {hover_a}");
        let text = unmix_pixel(bg, 0x00FF_FFFF); // crisp white text -> fully opaque
        assert_eq!(text, 0xFFFF_FFFF);
        let dark_text = unmix_pixel(0x00F3_F3F3, 0x0000_0000); // black text on light Acrylic
        assert_eq!(dark_text, 0xFF00_0000);
    }

    /// The window must keep getting WM_PAINT and switch cleanly between opaque, original layered, and opt-in Acrylic modes.
    #[test]
    fn a_window_changes_between_both_layered_modes() {
        unsafe {
            let class = wide("STATIC");
            let w = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE, class.as_ptr(), null(), WS_POPUP, 0, 0, 40, 20, null_mut(), null_mut(), null_mut(), null());
            assert!(!w.is_null());
            ShowWindow(w, SW_SHOWNOACTIVATE);
            for (per_pixel, acrylic) in [(true, false), (false, false), (true, true), (true, false)] {
                layer(w, per_pixel, acrylic);
                assert_ne!(GetUpdateRect(w, null_mut(), 0), 0, "nothing to paint");
                let wdc = GetDC(w);
                let dc = CreateCompatibleDC(wdc);
                let (bmp, bits) = back_buffer(wdc, 40, 20, per_pixel);
                let old = SelectObject(dc, bmp);
                let bg = background(bits, 40, 20);
                assert!(present_mode(w, wdc, dc, bits, &bg, RECT { left: 0, top: 0, right: 40, bottom: 20 }, 128, acrylic));
                if acrylic {
                    assert_eq!(GetWindowLongPtrW(w, GWL_EXSTYLE) & (WS_EX_LAYERED as isize), 0);
                } else {
                    assert_ne!(GetWindowLongPtrW(w, GWL_EXSTYLE) & (WS_EX_LAYERED as isize), 0);
                }
                SelectObject(dc, old);
                DeleteObject(bmp);
                DeleteDC(dc);
                ReleaseDC(w, wdc);
                ValidateRect(w, null());
            }
            DestroyWindow(w);
        }
    }
}

#[cfg(test)]
mod fullscreen_hold_tests {
    use super::keeps_fullscreen;

    #[test]
    fn work_on_another_monitor_keeps_the_fullscreen_one() {
        assert!(keeps_fullscreen(false, false, false)); // a window clicked on the other screen
        assert!(keeps_fullscreen(false, true, true)); // the desktop spans every screen
        assert!(keeps_fullscreen(true, false, true));
        assert!(!keeps_fullscreen(false, false, true)); // another window brought up over it
    }
}
