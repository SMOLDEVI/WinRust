//! topbar: the Dynamic Island — a hardware Windows 11 DWM Acrylic pill in the top-center of the primary screen.
//! Three sizes, animated with a spring between them:
//!   - slim:     a thin indicator line when "fold into a thin line" is on and nothing plays / notifies;
//!   - compact:  the clock (+ unread notification badge), or a moving equalizer and track title while music plays;
//!   - expanded: live notification card (Telegram, Discord, Mail, system toasts), media player controls, or clock + latest unread note + battery.
//! Hovering opens it (and pauses notification auto-hide), clicking pins it (or focuses the notifying app), right-clicking dismisses/folds it.
//! Uses native DWM Acrylic (`SetWindowCompositionAttribute` + `DwmExtendFrameIntoClientArea`) + hardware rounded corners (`DWMWCP_ROUND`)
//! + Porter-Duff unmixing so the glass is 100% uniform with crisp anti-aliased text and icons.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};

const CLASS: &str = "topbar_island";
const TIMER: usize = 1;
const FRAME_MS: u32 = 16;
const IDLE_MS: u32 = 1000; // the clock when nothing moves
const POLL_MS: u64 = 1500; // the media is read at least this often, whatever moves (the events below are faster)
const WM_MEDIA: u32 = WM_APP + 41; // a media event came in: show it now
const WM_NOTE: u32 = WM_APP + 42;  // a new notification arrived: spring open now
const NOTE_SHOW_MS: u64 = 6000;    // how long each incoming notification stays expanded (pauses on hover)

// sizes in logical px (width, height)
const SLIM: (f32, f32) = (88.0, 5.0);
const COMPACT: (f32, f32) = (150.0, 32.0);
const COMPACT_UNREAD: (f32, f32) = (192.0, 32.0);
const COMPACT_MEDIA: (f32, f32) = (230.0, 32.0);
const EXPANDED: (f32, f32) = (380.0, 124.0);      // with a player: track row + controls row
const EXPANDED_IDLE: (f32, f32) = (300.0, 84.0);  // nothing playing: the time and date
const EXPANDED_IDLE_NOTE: (f32, f32) = (360.0, 122.0); // idle + latest unread notification preview
const EXPANDED_NOTE: (f32, f32) = (392.0, 96.0);  // active incoming notification card
const TOP_GAP: f32 = 8.0; // above a floating island
const NOTCH_EXTRA: f32 = 4.0; // a notch is a little taller: its top edge touches the top of the screen

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Size {
    Slim,
    Compact,
    Expanded,
}

struct State {
    hwnd: HWND,
    // the animated shape: current and velocity of width and height, logical px
    w: f32,
    h: f32,
    vw: f32,
    vh: f32,
    alpha: f32, // visibility toggle for smooth hide on fullscreen / disable
    hover: bool,
    pinned: bool,      // a click keeps it open
    folded: bool,      // a right click folded it to the line until the next click / hover / notification
    peek_until: u64,   // a new track opens it until this tick
    hot: i32,          // hovered control: 0..2 media buttons, 10 dismiss note button, -1 none
    track: String,     // the last title seen, to notice a new one
    phase: f32,        // the equalizer's animation clock
    shown: bool,
    last_frame: u64,   // the tick of the last animation step: the spring runs on real time
    last_poll: u64,
    // live notification toast queue
    notes: Vec<crate::notif::Note>,
    note_started: u64,
    note_until: u64,
    // cached DWM acrylic key so we only call SetWindowCompositionAttribute when look/opacity changes
    acrylic_key: u64,
}

thread_local! {
    static ST: RefCell<State> = const { RefCell::new(State {
        hwnd: null_mut(), w: 0.0, h: 0.0, vw: 0.0, vh: 0.0, alpha: 0.0, hover: false, pinned: false, folded: false,
        peek_until: 0, hot: -1, track: String::new(), phase: 0.0, shown: false, last_frame: 0, last_poll: 0,
        notes: Vec::new(), note_started: 0, note_until: 0, acrylic_key: 0,
    }) };
}
static POLLING: AtomicBool = AtomicBool::new(false);
static HWND_ISL: AtomicIsize = AtomicIsize::new(0); // for the media events' threads

fn on() -> bool {
    crate::opt(Opt::Island) != 0
}
fn notch() -> bool {
    crate::opt(Opt::IslandNotch) != 0
}
fn slim_allowed() -> bool {
    crate::opt(Opt::IslandSlim) != 0
}
fn media() -> Option<crate::quick::Media> {
    crate::quick::MEDIA.lock().ok().and_then(|m| m.clone())
}
fn unread_notes() -> Vec<crate::notif::Note> {
    crate::notif::LIST.lock().ok().and_then(|g| g.clone()).unwrap_or_default()
}
fn now() -> u64 {
    unsafe { GetTickCount64() }
}

/// Pushes newly arrived notifications into the Dynamic Island queue and springs it open.
pub(crate) unsafe fn push_notifications(incoming: Vec<crate::notif::Note>) {
    if !on() || incoming.is_empty() {
        return;
    }
    if ST.with_borrow(|s| s.hwnd.is_null()) {
        update();
    }
    let t = now();
    let h = ST.with_borrow_mut(|s| {
        for n in incoming.into_iter().rev() {
            s.notes.retain(|old| old.id != n.id);
            s.notes.insert(0, n);
        }
        s.notes.truncate(5);
        s.note_started = t;
        s.note_until = t + NOTE_SHOW_MS;
        s.folded = false;
        s.hwnd
    });
    if !h.is_null() {
        PostMessageW(h, WM_NOTE, 0, 0);
    }
}

/// Recognizable Fluent icon glyph and brand-tinted accent color for popular apps.
pub(crate) fn app_badge(app: &str, fallback_accent: u32) -> (&'static str, u32) {
    let l = app.to_lowercase();
    if l.contains("telegram") || l.contains("ayugram") || l.contains("kotatogram") || l.contains("unigram") {
        ("\u{E724}", rgb(42, 171, 238)) // Send / paper plane (Telegram blue)
    } else if l.contains("discord") || l.contains("vesktop") {
        ("\u{E8BD}", rgb(88, 101, 242)) // Message (Discord blurple)
    } else if l.contains("whatsapp") || l.contains("viber") || l.contains("signal") {
        ("\u{E8BD}", rgb(37, 211, 102)) // Message (green)
    } else if l.contains("vk") || l.contains("slack") || l.contains("teams") {
        ("\u{E8BD}", rgb(59, 130, 246))
    } else if l.contains("mail") || l.contains("outlook") || l.contains("thunderbird") || l.contains("почта") {
        ("\u{E715}", rgb(56, 189, 248)) // Mail
    } else if l.contains("steam") || l.contains("epic") || l.contains("xbox") || l.contains("game") {
        ("\u{E7FC}", rgb(129, 140, 248)) // Gamepad
    } else if l.contains("chrome") || l.contains("edge") || l.contains("firefox") || l.contains("brave") || l.contains("opera") || l.contains("yandex") || l.contains("browser") {
        ("\u{E774}", rgb(45, 212, 191)) // Globe
    } else {
        ("\u{EA8F}", fallback_accent) // Notification bell
    }
}

/// A fullscreen game, video or presentation, as Windows itself reports it (QUNS_BUSY / D3D fullscreen / presentation).
/// Not the bar's own rule: a maximized app must never hide the island.
/// Asked at most twice a second (it is not free, and every animation frame wants it).
unsafe fn fullscreen_app() -> bool {
    thread_local! { static FS: Cell<(u64, bool)> = const { Cell::new((0, false)) }; }
    let (at, v) = FS.get();
    if now().saturating_sub(at) < 500 {
        return v;
    }
    let mut q = 0;
    // Only hide for actual D3D fullscreen games (3) or presentation mode (4), not QUNS_BUSY (2).
    let v = windows_sys::Win32::UI::Shell::SHQueryUserNotificationState(&mut q) >= 0 && matches!(q, 3 | 4);
    FS.set((now(), v));
    v
}

/// Which size the island wants now. Pure, so the rules have tests.
pub(crate) fn target(hover: bool, pinned: bool, folded: bool, peek: bool, slim_ok: bool, playing: bool) -> Size {
    if hover || pinned || peek {
        Size::Expanded
    } else if folded || (slim_ok && !playing) {
        Size::Slim
    } else {
        Size::Compact
    }
}

fn dims(s: Size, playing: bool, has_media: bool, has_active_note: bool, unread_count: usize) -> (f32, f32) {
    let (w, h) = match s {
        Size::Slim => SLIM,
        Size::Compact if playing => COMPACT_MEDIA,
        Size::Compact if unread_count > 0 => COMPACT_UNREAD,
        Size::Compact => COMPACT,
        Size::Expanded if has_active_note => EXPANDED_NOTE,
        Size::Expanded if has_media => EXPANDED,
        Size::Expanded if unread_count > 0 => EXPANDED_IDLE_NOTE,
        Size::Expanded => EXPANDED_IDLE,
    };
    (w, h + if notch() { NOTCH_EXTRA } else { 0.0 })
}

/// One step of a critically-damped-ish spring toward `to` (Apple's island overshoots a touch: so does this).
pub(crate) fn spring(mut x: f32, mut v: f32, to: f32, dt: f32) -> (f32, f32) {
    const K: f32 = 700.0; // stiffness: open / close in about a quarter second
    const D: f32 = 48.0; // damping: a hint of overshoot
    let n = (dt / 0.004).ceil().max(1.0) as u32;
    let h = dt / n as f32;
    for _ in 0..n {
        v += (K * (to - x) - D * v) * h;
        x += v * h;
    }
    (x, v)
}

/// The window's top-left y in screen px: under a bar at the top, else at the screen edge (a notch touches it).
unsafe fn top_y() -> i32 {
    let base = if at_top() { bar_h() + dock_gap() } else { 0 };
    base + if notch() { 0 } else { sc(TOP_GAP as i32) }
}

/// Media buttons in the expanded island (previous, play / pause, next), centred in the bottom row, in window px.
fn media_buttons(w: i32, h: i32) -> [RECT; 3] {
    let (cx, cy) = (w / 2, h - sc(38));
    let sq = |x: i32, d: i32| RECT { left: x - d / 2, top: cy - d / 2, right: x - d / 2 + d, bottom: cy - d / 2 + d };
    [sq(cx - sc(50), sc(32)), sq(cx, sc(40)), sq(cx + sc(50), sc(32))]
}

/// Dismiss `✕` button rectangle for an active notification card, in window px.
fn note_dismiss_rect(w: i32, top_pad: i32) -> RECT {
    RECT { left: w - sc(34), top: top_pad + sc(10), right: w - sc(10), bottom: top_pad + sc(34) }
}

/// The expanded island is tall enough for its media buttons (they appear once it has grown).
fn has_controls(h: i32) -> bool {
    h > sc(100)
}

fn hit(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// Attempts to bring an open window matching the notification's PID or app name to the foreground.
unsafe fn focus_app_window(pid: u32, app_name: &str) -> bool {
    if pid > 0 {
        let by_pid: Option<HWND> = BTNS.with_borrow(|btns| {
            btns.iter().skip(1).find_map(|b| {
                b.wins.iter().copied().find(|&win| {
                    let mut wpid = 0u32;
                    GetWindowThreadProcessId(win, &mut wpid);
                    wpid == pid
                })
            })
        });
        if let Some(w) = by_pid {
            if IsIconic(w) != 0 {
                ShowWindow(w, SW_RESTORE);
            }
            SetForegroundWindow(w);
            return true;
        }
    }
    let needle = app_name.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let token = needle.split_whitespace().next().unwrap_or(&needle);
    let target_hwnd: Option<HWND> = BTNS.with_borrow(|btns| {
        btns.iter().skip(1).find_map(|b| {
            let win = *b.wins.first()?;
            let title_l = b.title.to_lowercase();
            let exe_l = exe_of(win).to_lowercase();
            if title_l.contains(&needle) || title_l.contains(token) || exe_l.contains(token) {
                Some(win)
            } else {
                None
            }
        })
    });
    if let Some(w) = target_hwnd {
        if IsIconic(w) != 0 {
            ShowWindow(w, SW_RESTORE);
        }
        SetForegroundWindow(w);
        return true;
    }
    false
}

/// Called from win_event when another window gains focus: unpins the island so it folds back cleanly.
pub(crate) unsafe fn on_foreground_change(fg: HWND) {
    let h = ST.with_borrow_mut(|s| {
        if s.pinned && !s.hwnd.is_null() && fg != s.hwnd {
            s.pinned = false;
            Some(s.hwnd)
        } else {
            None
        }
    });
    if let Some(hwnd) = h {
        SetTimer(hwnd, TIMER, FRAME_MS, None);
    }
}

/// Configures either near-invisible ghost mode (when folded to Slim), opt-in Windows 11 DWM Acrylic, or solid rounded chrome.
unsafe fn sync_acrylic(hwnd: HWND, is_slim: bool) {
    let p = pal();
    let op = i18n::style::bar_opacity();
    let acrylic = acrylic_opt();
    // Keep a distinct frosted Acrylic tint on the island (default 72% when bar is solid 100%).
    let eff_op = if op >= 100 { 72 } else { op };
    let key = key_of((p.bg, p.line, style().light(), eff_op, notch(), is_slim, acrylic));
    let changed = ST.with_borrow_mut(|s| {
        if s.acrylic_key == key {
            false
        } else {
            s.acrylic_key = key;
            true
        }
    });
    if !changed {
        return;
    }
    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    if is_slim {
        // Near-invisible whisper-thin ghost pill when folded (~14% opacity, no border, no heavy Acrylic box).
        set_acrylic(hwnd, false, p.bg, eff_op);
        let zero_m = MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 0, cyBottomHeight: 0 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &zero_m);
        let corner: i32 = 2; // DWMWCP_ROUND
        let _ = DwmSetWindowAttribute(hwnd, 33, &corner as *const i32 as _, 4);
        let no_border: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(hwnd, 34, &no_border as *const u32 as _, 4);
        if ex & (WS_EX_LAYERED as isize) == 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED as isize));
        }
        SetLayeredWindowAttributes(hwnd, 0, 36, LWA_ALPHA);
    } else if acrylic {
        // Opt-in translucent Windows 11 DWM Acrylic glass + hardware rounded corners + subtle rim.
        if ex & (WS_EX_LAYERED as isize) != 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as isize));
        }
        let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let dark: i32 = i32::from(!style().light());
        let _ = DwmSetWindowAttribute(hwnd, 20, &dark as *const i32 as _, 4);
        let corner: i32 = 2; // DWMWCP_ROUND
        let _ = DwmSetWindowAttribute(hwnd, 33, &corner as *const i32 as _, 4);
        let border: u32 = p.line;
        let _ = DwmSetWindowAttribute(hwnd, 34, &border as *const u32 as _, 4);
        set_acrylic(hwnd, true, p.bg, eff_op);
    } else {
        // Standard solid rounded island (default WinRust look when Acrylic option is off).
        if ex & (WS_EX_LAYERED as isize) != 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as isize));
        }
        set_acrylic(hwnd, false, p.bg, 100);
        let zero_m = MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 0, cyBottomHeight: 0 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &zero_m);
        let dark: i32 = i32::from(!style().light());
        let _ = DwmSetWindowAttribute(hwnd, 20, &dark as *const i32 as _, 4);
        let corner: i32 = 2; // DWMWCP_ROUND
        let _ = DwmSetWindowAttribute(hwnd, 33, &corner as *const i32 as _, 4);
        let border: u32 = p.line;
        let _ = DwmSetWindowAttribute(hwnd, 34, &border as *const u32 as _, 4);
    }
}

/// Creates the window once (on the bar's thread) and shows or hides it for the setting. Safe to call any time.
pub(crate) unsafe fn update() {
    if ST.with_borrow(|s| s.hwnd.is_null()) {
        if !on() {
            return; // nothing to make until it is switched on
        }
        let hi = GetModuleHandleW(null());
        let class = wide(CLASS);
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hi, hCursor: LoadCursorW(null_mut(), IDC_HAND), lpszClassName: class.as_ptr(), ..zeroed() });
        let h = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, class.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), hi, null());
        if h.is_null() {
            return;
        }
        let m = media();
        let playing = m.as_ref().is_some_and(|m| m.playing);
        let unread = unread_notes().len();
        let (w0, h0) = dims(target(false, false, false, false, slim_allowed(), playing), playing, m.is_some(), false, unread);
        ST.with_borrow_mut(|s| {
            s.hwnd = h;
            HWND_ISL.store(h as isize, Relaxed);
            (s.w, s.h) = (w0 * 0.4, h0 * 0.6);
        });
    }
    if on() {
        crate::notif::start_wal_watcher();
    }
    poll_media();
    watch_media();
    let h = ST.with_borrow(|s| s.hwnd);
    if !h.is_null() {
        SetTimer(h, TIMER, FRAME_MS, None);
    }
}

/// Reads the media session on a worker thread (WinRT calls wait); one at a time.
fn poll_media() {
    if POLLING.swap(true, Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        crate::quick::read_media();
        POLLING.store(false, Relaxed);
    });
}

/// Windows' media events: a new track, play / pause, or another player taking over are read and shown at once.
fn watch_media() {
    static WATCHING: AtomicBool = AtomicBool::new(false);
    if WATCHING.swap(true, Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        use windows::Foundation::TypedEventHandler;
        use windows::Media::Control::{GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager};
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let Ok(mgr) = Manager::RequestAsync().and_then(|a| a.join()) else {
            WATCHING.store(false, Relaxed);
            return;
        };
        fn refresh() {
            crate::quick::read_media();
            let h = HWND_ISL.load(Relaxed) as HWND;
            if !h.is_null() {
                unsafe { PostMessageW(h, WM_MEDIA, 0, 0) };
            }
        }
        static CUR: std::sync::Mutex<Option<(Session, i64, i64)>> = std::sync::Mutex::new(None);
        fn hook(m: &Manager) {
            let mut cur = CUR.lock().unwrap();
            if let Some((old, a, b)) = cur.take() {
                let _ = old.RemoveMediaPropertiesChanged(a);
                let _ = old.RemovePlaybackInfoChanged(b);
            }
            if let Ok(s) = m.GetCurrentSession() {
                let a = s.MediaPropertiesChanged(&TypedEventHandler::new(|_, _| {
                    refresh();
                    Ok(())
                }));
                let b = s.PlaybackInfoChanged(&TypedEventHandler::new(|_, _| {
                    refresh();
                    Ok(())
                }));
                *cur = Some((s, a.unwrap_or(0), b.unwrap_or(0)));
            }
        }
        hook(&mgr);
        let _ = mgr.CurrentSessionChanged(&TypedEventHandler::new(|m: windows::core::Ref<Manager>, _| {
            if let Some(m) = m.as_ref() {
                hook(m);
            }
            refresh();
            Ok(())
        }));
        loop {
            std::thread::park();
            let _ = &mgr;
        }
    });
}

/// One frame: notification timer, spring physics, placement, and Acrylic painting; returns whether anything still moves.
unsafe fn step() -> bool {
    let fs = fullscreen_app();
    let want_on = on() && !fs;
    let m = media();
    let playing = m.as_ref().is_some_and(|m| m.playing);
    let unread = unread_notes();
    let t = now();
    let (hwnd, moving) = ST.with_borrow_mut(|s| {
        // Advance or pause active notification toast timer
        if !s.notes.is_empty() {
            if s.hover {
                // Pause countdown cleanly while reading
                let remaining = s.note_until.saturating_sub(t).max(1500);
                s.note_until = t + remaining;
                s.note_started = s.note_until.saturating_sub(NOTE_SHOW_MS);
            } else if t >= s.note_until {
                s.notes.remove(0);
                if !s.notes.is_empty() {
                    s.note_started = t;
                    s.note_until = t + NOTE_SHOW_MS;
                }
            }
        }
        let has_active_note = !s.notes.is_empty();

        // a new track peeks for 3 s
        let title = m.as_ref().map(|m| m.title.clone()).unwrap_or_default();
        if !title.is_empty() && title != s.track && !s.track.is_empty() {
            s.peek_until = t + 3000;
        }
        s.track = title;

        let size = target(s.hover, s.pinned, s.folded, t < s.peek_until || has_active_note, slim_allowed(), playing);
        let (tw, th) = dims(size, playing, m.is_some(), has_active_note, unread.len());
        let dt = (t.saturating_sub(s.last_frame) as f32 / 1000.0).clamp(0.004, 0.05);
        s.last_frame = t;
        (s.w, s.vw) = spring(s.w, s.vw, tw, dt);
        (s.h, s.vh) = spring(s.h, s.vh, th, dt);
        let ta = if want_on { 1.0 } else { 0.0 };
        s.alpha += (ta - s.alpha) * 0.25;
        if (s.alpha - ta).abs() < 0.01 {
            s.alpha = ta;
        }
        if playing {
            s.phase += dt;
        }
        let settled = (s.w - tw).abs() < 0.3 && (s.h - th).abs() < 0.3 && s.vw.abs() < 1.0 && s.vh.abs() < 1.0 && s.alpha == ta;
        if settled {
            (s.w, s.h, s.vw, s.vh) = (tw, th, 0.0, 0.0);
        }
        let animating = !settled || (playing && size == Size::Compact && s.alpha > 0.0) || (has_active_note && !s.hover);
        (s.hwnd, animating)
    });
    let alpha = ST.with_borrow(|s| s.alpha);
    if alpha <= 0.05 {
        if ST.with_borrow(|s| s.shown) {
            ShowWindow(hwnd, SW_HIDE);
            ST.with_borrow_mut(|s| s.shown = false);
        }
        return moving;
    }
    render(hwnd, m.as_ref(), &unread);
    moving
}

/// Draws the island into a 32-bit DIB, unmixes onto transparent Acrylic glass, and blits to the DWM window.
unsafe fn render(hwnd: HWND, m: Option<&crate::quick::Media>, unread: &[crate::notif::Note]) {
    let (lw, lh, phase, hot, expanded_ish, is_slim, active_note, queued_n, progress) = ST.with_borrow(|s| {
        let active = s.notes.first().cloned();
        let queued = s.notes.len();
        let prog = if active.is_some() {
            let total = s.note_until.saturating_sub(s.note_started).max(1) as f32;
            let left = s.note_until.saturating_sub(now()) as f32;
            (left / total).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let slim_now = s.h <= SLIM.1 + 4.0 && !s.hover && !s.pinned && active.is_none();
        (s.w, s.h, s.phase, s.hot, s.h > (COMPACT.1 + EXPANDED_IDLE.1) / 2.0, slim_now, active, queued, prog)
    });
    let (w, h) = (sc(lw.round() as i32).max(2), sc(lh.round() as i32).max(2));
    let sx = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
    let sy = top_y();

    SetWindowPos(hwnd, HWND_TOPMOST, sx, sy, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    ST.with_borrow_mut(|s| s.shown = true);
    // Sync DWM Acrylic / ghost-slim AFTER window is visible and sized so DWM never ignores it on a 1x1 hidden HWND.
    sync_acrylic(hwnd, is_slim);

    let wdc = GetDC(hwnd);
    if wdc.is_null() {
        return;
    }
    paint_into(wdc, w, h, phase, hot, expanded_ish, is_slim, m, active_note.as_ref(), queued_n, progress, unread);
    ReleaseDC(hwnd, wdc);
}

unsafe fn paint_into(
    wdc: HDC,
    w: i32,
    h: i32,
    phase: f32,
    hot: i32,
    expanded_ish: bool,
    is_slim: bool,
    m: Option<&crate::quick::Media>,
    active_note: Option<&crate::notif::Note>,
    queued_n: usize,
    progress: f32,
    unread: &[crate::notif::Note],
) {
    let dc = CreateCompatibleDC(wdc);
    let mut bi: BITMAPINFO = zeroed();
    bi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB as u32, ..zeroed() };
    let mut bits: *mut std::ffi::c_void = null_mut();
    let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if bmp.is_null() || bits.is_null() {
        DeleteDC(dc);
        return;
    }
    let old = SelectObject(dc, bmp);
    let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);

    let p = pal();
    let dib = |c: u32| (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255);
    if is_slim {
        // Whisper-faint ghost pill (LWA_ALPHA = 36 handles near-invisibility cleanly).
        let ghost = mix(p.bg, p.text, 0.4);
        px.fill(0xFF00_0000 | dib(ghost));
        BitBlt(wdc, 0, 0, w, h, dc, 0, 0, SRCCOPY);
        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
        return;
    }

    // Flat pal().bg canvas; unmix_pixel will turn untouched bg pixels into 0x00000000 (pure DWM Acrylic).
    let bg_dib = dib(p.bg);
    px.fill(bg_dib);

    SetBkMode(dc, TRANSPARENT as i32);
    let fonts = island_fonts();
    let (white, dim, accent) = (p.text, p.dim, p.accent);
    let top_pad = if notch() { sc(NOTCH_EXTRA as i32) } else { 0 };
    let (time, _) = clock_texts();

    if h > sc(14) {
        if expanded_ish {
            let y = |v: i32| top_pad + sc(v);
            if let Some(n) = active_note {
                // --- Live Notification Card ---
                let (glyph, badge_col) = app_badge(&n.app, accent);
                let badge_r = RECT { left: sc(16), top: top_pad + (h - top_pad - sc(42)) / 2, right: sc(58), bottom: top_pad + (h - top_pad + sc(42)) / 2 };
                round_fill(dc, badge_r, mix(p.bg, badge_col, 0.24), sc(20) as f32);
                SelectObject(dc, fonts.art);
                text(dc, glyph, badge_r, badge_col, DT_CENTER);

                let text_l = sc(70);
                let text_r = w - sc(40);
                // Top row: App name (+ queue count if multiple)
                let app_label = if queued_n > 1 {
                    let base = if n.app.is_empty() { t!("Уведомление", "Notification") } else { n.app.as_str() };
                    format!("{base}  +{}", queued_n - 1)
                } else if n.app.is_empty() {
                    t!("Уведомление", "Notification").to_string()
                } else {
                    n.app.clone()
                };
                SelectObject(dc, fonts.caption);
                text(dc, &app_label, RECT { left: text_l, top: y(12), right: text_r, bottom: y(28) }, mix(badge_col, white, 0.35), DT_LEFT);

                // Middle row: Sender / Title
                let heading = if !n.title.is_empty() { n.title.as_str() } else { n.text.as_str() };
                SelectObject(dc, fonts.title);
                text(dc, heading, RECT { left: text_l, top: y(30), right: text_r, bottom: y(52) }, white, DT_LEFT);

                // Bottom row: Message body
                if !n.body.is_empty() {
                    SelectObject(dc, fonts.small);
                    text(dc, &n.body, RECT { left: text_l, top: y(54), right: w - sc(18), bottom: y(76) }, mix(dim, white, 0.25), DT_LEFT);
                }

                // Top-right dismiss button `✕`
                let dr = note_dismiss_rect(w, top_pad);
                if hot == 10 {
                    round_fill(dc, dr, mix(p.bg, p.hover, 0.7), sc(12) as f32);
                }
                SelectObject(dc, fonts.caption);
                text(dc, "\u{E711}", dr, if hot == 10 { white } else { dim }, DT_CENTER);

                // Subtle bottom countdown progress bar
                let bar_l = sc(18);
                let bar_w = ((w - sc(36)) as f32 * progress).round() as i32;
                let bar_y = h - sc(6);
                if bar_w > sc(2) {
                    round_fill(dc, RECT { left: bar_l, top: bar_y, right: bar_l + bar_w, bottom: bar_y + sc(2).max(2) }, mix(p.bg, badge_col, 0.7), sc(2) as f32);
                }
            } else {
                let (pct, ac) = BAT.get();
                let bat_c = if ac { rgb(48, 209, 88) } else if pct <= 15 { rgb(255, 69, 58) } else { dim };
                match m {
                    Some(m) => {
                        let art = RECT { left: sc(18), top: y(18), right: sc(66), bottom: y(66) };
                        round_fill(dc, art, mix(p.bg, accent, 0.28), sc(24) as f32);
                        SelectObject(dc, fonts.art);
                        text(dc, "\u{EC4F}", art, accent, DT_CENTER);
                        let right = w - sc(if m.playing { 52 } else { 22 });
                        SelectObject(dc, fonts.title);
                        let title = if m.title.is_empty() { t!("Без названия", "Untitled", ja: "タイトルなし", pt: "Sem título", zh: "无标题", es: "Sin título", de: "Ohne Titel", fr: "Sans titre", tr: "Başlıksız", tw: "未命名") } else { m.title.as_str() };
                        text(dc, title, RECT { left: sc(78), top: y(18), right, bottom: y(42) }, white, DT_LEFT);
                        SelectObject(dc, fonts.small);
                        text(dc, &m.artist, RECT { left: sc(78), top: y(42), right, bottom: y(62) }, dim, DT_LEFT);
                        if m.playing {
                            equalizer(dc, w - sc(40), y(42), phase, accent);
                        }
                        let cy = h - sc(38);
                        text(dc, &time, RECT { left: sc(22), top: cy - sc(10), right: w / 2 - sc(70), bottom: cy + sc(10) }, dim, DT_LEFT);
                        let btn = media_buttons(w, h);
                        if has_controls(h) {
                            SelectObject(dc, fonts.glyph);
                            for (i, r) in btn.iter().enumerate() {
                                let d = (r.bottom - r.top) as f32;
                                if i == 1 {
                                    round_fill(dc, *r, if hot == 1 { mix(accent, white, 0.15) } else { accent }, d);
                                    text(dc, if m.playing { "\u{E769}" } else { "\u{E768}" }, *r, on_accent(), DT_CENTER);
                                } else {
                                    if hot == i as i32 {
                                        round_fill(dc, *r, mix(p.bg, p.hover, 0.65), d);
                                    }
                                    text(dc, if i == 0 { "\u{E892}" } else { "\u{E893}" }, *r, white, DT_CENTER);
                                }
                            }
                        }
                        if pct >= 0 {
                            let r = RECT { left: w / 2 + sc(70), top: cy - sc(10), right: w - sc(22), bottom: cy + sc(10) };
                            battery(dc, r, pct, ac, bat_c, dim, &fonts);
                        }
                    }
                    None => {
                        // Idle expanded: big clock + date + battery, plus latest unread notification preview if any
                        SelectObject(dc, fonts.big);
                        text(dc, &time, RECT { left: sc(24), top: y(10), right: w - sc(100), bottom: y(44) }, white, DT_LEFT);
                        SelectObject(dc, fonts.small);
                        text(dc, &long_date(), RECT { left: sc(25), top: y(44), right: w - sc(100), bottom: y(64) }, dim, DT_LEFT);
                        if pct >= 0 {
                            battery(dc, RECT { left: w - sc(110), top: y(24), right: w - sc(22), bottom: y(44) }, pct, ac, bat_c, dim, &fonts);
                        }
                        if let Some(latest) = unread.first() {
                            let (glyph, badge_col) = app_badge(&latest.app, accent);
                            let card = RECT { left: sc(16), top: y(72), right: w - sc(16), bottom: h - sc(12) };
                            round_fill(dc, card, mix(p.bg, p.text, 0.06), sc(14) as f32);
                            SelectObject(dc, fonts.glyph);
                            text(dc, glyph, RECT { left: card.left + sc(6), top: card.top, right: card.left + sc(32), bottom: card.bottom }, badge_col, DT_CENTER);
                            let summary = if !latest.title.is_empty() && !latest.body.is_empty() {
                                format!("{}: {}", latest.title, latest.body)
                            } else {
                                latest.text.clone()
                            };
                            SelectObject(dc, fonts.small);
                            text(dc, &summary, RECT { left: card.left + sc(36), top: card.top, right: card.right - sc(12), bottom: card.bottom }, white, DT_LEFT);
                        }
                    }
                }
            }
        } else if let Some(m) = m.filter(|m| m.playing) {
            // compact with music: the equalizer on the left, the title on the right
            let mid = top_pad + (h - top_pad) / 2;
            equalizer(dc, sc(16), mid, phase, accent);
            SelectObject(dc, fonts.small);
            text(dc, &m.title, RECT { left: sc(44), top: top_pad, right: w - sc(16), bottom: h }, white, DT_LEFT);
        } else if !unread.is_empty() {
            // compact with unread notifications: clock + subtle bell & count
            let mid = w / 2;
            SelectObject(dc, fonts.semi);
            text(dc, &time, RECT { left: sc(14), top: top_pad, right: mid + sc(14), bottom: h }, white, DT_CENTER);
            let (_, badge_col) = app_badge(&unread[0].app, accent);
            SelectObject(dc, fonts.glyph);
            text(dc, "\u{EA8F}", RECT { left: mid + sc(16), top: top_pad, right: mid + sc(40), bottom: h }, badge_col, DT_CENTER);
            SelectObject(dc, fonts.semi);
            text(dc, &unread.len().to_string(), RECT { left: mid + sc(38), top: top_pad, right: w - sc(14), bottom: h }, white, DT_LEFT);
        } else {
            // compact: the clock
            SelectObject(dc, fonts.semi);
            text(dc, &time, RECT { left: 0, top: top_pad, right: w, bottom: h }, white, DT_CENTER);
        }
    }

    // Porter-Duff unmix against flat bg -> clean premultiplied BGRA over hardware DWM Acrylic glass.
    GdiFlush();
    if acrylic_opt() {
        for p_px in px.iter_mut() {
            *p_px = unmix_pixel(bg_dib, *p_px);
        }
    } else {
        for p_px in px.iter_mut() {
            *p_px |= 0xFF00_0000;
        }
    }

    BitBlt(wdc, 0, 0, w, h, dc, 0, 0, SRCCOPY);
    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
}

/// The battery glyph and its percent, right-aligned in `r`.
unsafe fn battery(dc: HDC, r: RECT, pct: i32, ac: bool, glyph_c: u32, text_c: u32, fonts: &Fonts) {
    SelectObject(dc, fonts.small);
    let pr = RECT { left: r.right - sc(40), ..r };
    text(dc, &format!("{pct}%"), pr, text_c, DT_RIGHT);
    SelectObject(dc, fonts.glyph);
    text(dc, if ac { "\u{E83E}" } else { "\u{E83F}" }, RECT { left: pr.left - sc(28), right: pr.left - sc(4), ..r }, glyph_c, DT_CENTER);
}

/// "Sun, 13 Dec" in the user's language.
unsafe fn long_date() -> String {
    let mut t: SYSTEMTIME = zeroed();
    GetLocalTime(&mut t);
    let mut b = [0u16; 64];
    let n = GetDateFormatW(0x0400, 0, &t, wide("ddd, d MMM").as_ptr(), b.as_mut_ptr(), 64).max(1) as usize - 1;
    String::from_utf16_lossy(&b[..n])
}

/// Four bars that bounce out of step, centred on `mid`, starting at `x`.
unsafe fn equalizer(dc: HDC, x: i32, mid: i32, phase: f32, c: u32) {
    let (bw, gap, maxh) = (sc(3).max(2), sc(2).max(1), sc(14) as f32);
    for i in 0..4 {
        let k = (phase * (5.0 + i as f32 * 1.7) + i as f32 * 1.3).sin() * 0.5 + 0.5;
        let bh = (maxh * (0.3 + 0.7 * k)).round() as i32;
        let bx = x + i * (bw + gap);
        round_fill(dc, RECT { left: bx, top: mid - bh / 2, right: bx + bw, bottom: mid - bh / 2 + bh }, c, bw as f32);
    }
}

/// An anti-aliased rounded rectangle in `c` (GDI+).
unsafe fn round_fill(dc: HDC, r: RECT, c: u32, d: f32) {
    let argb = 0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255);
    gp_rounded(dc, r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32, d, false, argb);
}

unsafe fn gp_rounded(dc: HDC, x: f32, y: f32, w: f32, h: f32, d: f32, square_top: bool, argb: u32) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let mut g: *mut GpGraphics = null_mut();
    if GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        let b = CreateSolidBrush((argb >> 16 & 255) | (argb & 0xFF00) | (argb & 255) << 16);
        let (ob, op) = (SelectObject(dc, b), SelectObject(dc, GetStockObject(NULL_PEN)));
        RoundRect(dc, x as i32, y as i32, (x + w) as i32 + 1, (y + h) as i32 + 1, d as i32, d as i32);
        SelectObject(dc, ob);
        SelectObject(dc, op);
        DeleteObject(b);
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);
    let d = d.min(w).min(h).max(0.5);
    let mut path: *mut GpPath = null_mut();
    GdipCreatePath(FillModeAlternate, &mut path);
    if square_top {
        windows_sys::Win32::Graphics::GdiPlus::GdipAddPathLine(path, x, y, x + w, y);
        GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
        GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
    } else {
        GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
        GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
        GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
        GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
    }
    GdipClosePathFigure(path);
    let mut br: *mut GpSolidFill = null_mut();
    GdipCreateSolidFill(argb, &mut br);
    GdipFillPath(g, br as *mut GpBrush, path);
    GdipDeleteBrush(br as *mut GpBrush);
    GdipDeletePath(path);
    GdipDeleteGraphics(g);
}

struct Fonts {
    big: HFONT,
    semi: HFONT,
    title: HFONT,
    small: HFONT,
    caption: HFONT,
    glyph: HFONT,
    art: HFONT,
}

thread_local! {
    static FONTS: RefCell<Option<(Fonts, u32)>> = const { RefCell::new(None) };
}

/// The island's fonts (grayscale AA for crisp rendering over DWM Acrylic glass).
unsafe fn island_fonts() -> Fonts {
    let key = SCALE.get().to_bits();
    FONTS.with_borrow_mut(|f| {
        if f.as_ref().is_none_or(|(_, k)| *k != key) {
            if let Some((old, _)) = f.take() {
                for h in [old.big, old.semi, old.title, old.small, old.caption, old.glyph, old.art] {
                    DeleteObject(h);
                }
            }
            let (face, gface) = (wide(winrust_common::style::sans_face()), wide(winrust_common::style::icon_face()));
            // ANTIALIASED_QUALITY (4) avoids ClearType RGB fringes over Acrylic glass.
            let font = |f: &[u16], px: i32, wt: i32| CreateFontW(-sc(px), 0, 0, 0, wt, 0, 0, 0, 1, 0, 0, 4, 0, f.as_ptr());
            *f = Some((
                Fonts {
                    big: font(&face, 28, 600),
                    semi: font(&face, 14, 600),
                    title: font(&face, 14, 600),
                    small: font(&face, 12, 400),
                    caption: font(&face, 11, 600),
                    glyph: font(&gface, 15, 400),
                    art: font(&gface, 20, 400),
                },
                key,
            ));
        }
        let (x, _) = f.as_ref().unwrap();
        Fonts { big: x.big, semi: x.semi, title: x.title, small: x.small, caption: x.caption, glyph: x.glyph, art: x.art }
    })
}

/// The pointer in window px, if it is over the island's rectangle.
unsafe fn pointer_in(hwnd: HWND) -> Option<(i32, i32)> {
    let mut p: POINT = zeroed();
    let mut r: RECT = zeroed();
    GetCursorPos(&mut p);
    GetWindowRect(hwnd, &mut r);
    (p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom).then(|| (p.x - r.left, p.y - r.top))
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let wdc = BeginPaint(h, &mut ps);
            let mut cr: RECT = zeroed();
            GetClientRect(h, &mut cr);
            if cr.right > 0 && cr.bottom > 0 {
                let m = media();
                let unread = unread_notes();
                let (phase, hot, expanded_ish, is_slim, active_note, queued_n, progress) = ST.with_borrow(|s| {
                    let active = s.notes.first().cloned();
                    let queued = s.notes.len();
                    let prog = if active.is_some() {
                        let total = s.note_until.saturating_sub(s.note_started).max(1) as f32;
                        let left = s.note_until.saturating_sub(now()) as f32;
                        (left / total).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let slim_now = s.h <= SLIM.1 + 4.0 && !s.hover && !s.pinned && active.is_none();
                    (s.phase, s.hot, s.h > (COMPACT.1 + EXPANDED_IDLE.1) / 2.0, slim_now, active, queued, prog)
                });
                paint_into(wdc, cr.right, cr.bottom, phase, hot, expanded_ish, is_slim, m.as_ref(), active_note.as_ref(), queued_n, progress, &unread);
            }
            EndPaint(h, &ps);
            0
        }
        WM_TIMER if wp == TIMER => {
            let over = pointer_in(h);
            let (w, hh, has_note) = ST.with_borrow(|s| (sc(s.w as i32), sc(s.h as i32), !s.notes.is_empty()));
            let top_pad = if notch() { sc(NOTCH_EXTRA as i32) } else { 0 };
            let hot = if has_note {
                over.filter(|&(x, y)| hit(&note_dismiss_rect(w, top_pad), x, y)).map_or(-1, |_| 10)
            } else {
                over.filter(|_| has_controls(hh)).and_then(|(x, y)| media_buttons(w, hh).iter().position(|r| hit(r, x, y))).map_or(-1, |i| i as i32)
            };
            let clicked_outside = over.is_none() && (GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8000) != 0;
            let changed = ST.with_borrow_mut(|s| {
                let hover = over.is_some() && s.alpha > 0.5;
                let mut c = s.hover != hover || s.hot != hot;
                if hover && !s.hover {
                    s.folded = false;
                }
                if clicked_outside && s.pinned {
                    s.pinned = false;
                    c = true;
                }
                (s.hover, s.hot) = (hover, hot);
                c
            });
            let moving = step() || changed;
            let (hover, pinned, alpha, has_note_now) = ST.with_borrow(|s| (s.hover, s.pinned, s.alpha, !s.notes.is_empty()));
            let shape_moves = ST.with_borrow(|s| s.vw.abs() > 1.0 || s.vh.abs() > 1.0 || (s.alpha > 0.0 && s.alpha < 1.0));
            let ms = if shape_moves || changed {
                FRAME_MS
            } else if moving {
                50
            } else if hover || pinned || has_note_now {
                FRAME_MS * 4
            } else {
                retop(h);
                IDLE_MS
            };
            let t = now();
            if ST.with_borrow(|s| t.saturating_sub(s.last_poll) >= POLL_MS) {
                ST.with_borrow_mut(|s| s.last_poll = t);
                poll_media();
            }
            if !on() && alpha <= 0.05 {
                KillTimer(h, TIMER);
            } else {
                SetTimer(h, TIMER, ms, None);
            }
            0
        }
        WM_MEDIA | WM_NOTE => {
            SetTimer(h, TIMER, FRAME_MS, None);
            0
        }
        WM_MOUSEMOVE => {
            SetTimer(h, TIMER, FRAME_MS, None);
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = ((lp & 0xFFFF) as i16 as i32, (lp >> 16 & 0xFFFF) as i16 as i32);
            let (w, hh, active_note) = ST.with_borrow(|s| (sc(s.w as i32), sc(s.h as i32), s.notes.first().cloned()));
            let top_pad = if notch() { sc(NOTCH_EXTRA as i32) } else { 0 };
            if let Some(n) = active_note {
                let on_dismiss = hit(&note_dismiss_rect(w, top_pad), x, y);
                ST.with_borrow_mut(|s| {
                    if !s.notes.is_empty() {
                        s.notes.remove(0);
                    }
                    if !s.notes.is_empty() {
                        let t = now();
                        s.note_started = t;
                        s.note_until = t + NOTE_SHOW_MS;
                    }
                });
                if on_dismiss {
                    crate::notif::dismiss(n.id);
                } else {
                    if !focus_app_window(n.pid, &n.app) {
                        crate::notif::open(n.id);
                    }
                    crate::notif::dismiss(n.id);
                }
                SetTimer(h, TIMER, FRAME_MS, None);
                return 0;
            }
            // Clicking the unread notification preview in idle expanded island focuses that app
            if media().is_none() && hh > sc(90) && y >= top_pad + sc(68) {
                if let Some(latest) = unread_notes().into_iter().next() {
                    if !focus_app_window(latest.pid, &latest.app) {
                        crate::notif::open(latest.id);
                    }
                    crate::notif::dismiss(latest.id);
                    SetTimer(h, TIMER, FRAME_MS, None);
                    return 0;
                }
            }
            let button = (has_controls(hh) && media().is_some()).then(|| media_buttons(w, hh).iter().position(|r| hit(r, x, y))).flatten();
            match button {
                Some(i) => crate::quick::media(i as u8),
                None => ST.with_borrow_mut(|s| {
                    s.pinned = !s.pinned;
                    s.folded = false;
                }),
            }
            SetTimer(h, TIMER, FRAME_MS, None);
            0
        }
        WM_RBUTTONUP => {
            let active_id = ST.with_borrow_mut(|s| {
                if !s.notes.is_empty() {
                    let removed = s.notes.remove(0);
                    if !s.notes.is_empty() {
                        let t = now();
                        s.note_started = t;
                        s.note_until = t + NOTE_SHOW_MS;
                    }
                    Some(removed.id)
                } else {
                    s.folded = true;
                    s.pinned = false;
                    s.peek_until = 0;
                    s.hover = false;
                    None
                }
            });
            if let Some(id) = active_id {
                crate::notif::dismiss(id);
            }
            SetTimer(h, TIMER, FRAME_MS, None);
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_SETCURSOR => {
            SetCursor(LoadCursorW(null_mut(), IDC_HAND));
            1
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

/// Wakes the island for a change it should show at once (fullscreen came or went, or look changed).
pub(crate) unsafe fn wake() {
    let (h, is_slim) = ST.with_borrow_mut(|s| {
        s.acrylic_key = 0; // force Acrylic re-sync on look/opacity change
        let slim = s.h <= SLIM.1 + 4.0 && !s.hover && !s.pinned && s.notes.is_empty();
        (s.hwnd, slim)
    });
    if !h.is_null() {
        sync_acrylic(h, is_slim);
        retop(h);
        SetTimer(h, TIMER, FRAME_MS, None);
    }
}

/// Another app may have put itself in the top band: take the top again (no move, no size, no activation).
unsafe fn retop(h: HWND) {
    if ST.with_borrow(|s| s.shown) {
        SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_pin_and_peek_open_it() {
        for (hover, pinned, peek) in [(true, false, false), (false, true, false), (false, false, true)] {
            assert_eq!(target(hover, pinned, false, peek, true, false), Size::Expanded);
        }
        assert_eq!(target(true, false, true, false, false, true), Size::Expanded);
    }

    #[test]
    fn folds_when_asked_or_idle_with_slim_on() {
        assert_eq!(target(false, false, true, false, false, true), Size::Slim);
        assert_eq!(target(false, false, false, false, true, false), Size::Slim);
        assert_eq!(target(false, false, false, false, true, true), Size::Compact);
        assert_eq!(target(false, false, false, false, false, false), Size::Compact);
    }

    #[test]
    fn spring_settles_on_the_target() {
        let (mut x, mut v) = (0.0f32, 0.0f32);
        let mut peak = 0.0f32;
        for _ in 0..120 {
            (x, v) = spring(x, v, 100.0, 1.0 / 60.0);
            peak = peak.max(x);
        }
        assert!((x - 100.0).abs() < 0.5, "x = {x}");
        assert!(peak < 110.0, "overshoots too much: {peak}");
    }

    #[test]
    fn media_buttons_sit_inside_the_expanded_island() {
        let (w, h) = (380, 124);
        let b = media_buttons(w, h);
        assert!(b[0].right <= b[1].left && b[1].right <= b[2].left);
        assert!(b.iter().all(|r| r.left >= 0 && r.right <= w && r.top >= 0 && r.bottom <= h));
    }

    #[test]
    fn app_badge_recognizes_telegram_and_discord() {
        let (tg_g, _) = app_badge("Telegram Desktop", 0);
        let (dc_g, _) = app_badge("Discord", 0);
        let (other_g, _) = app_badge("UnknownApp", 0);
        assert_eq!(tg_g, "\u{E724}");
        assert_eq!(dc_g, "\u{E8BD}");
        assert_eq!(other_g, "\u{EA8F}");
    }
}
