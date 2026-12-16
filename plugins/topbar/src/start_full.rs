//! Instant fullscreen Start launcher (Launchpad style) on native Windows 11 GPU DWM Acrylic.
//! Opt-in via `Opt::FullStart` ("Полноэкранное меню Пуск").
//!
//! Why it opens in < 15 ms instead of ~1 s:
//!   1. The fullscreen window is created once and simply shown/hidden (`SW_SHOW` / `SW_HIDE`).
//!   2. Background blur is hardware-composited by Windows DWM Acrylic (`0 ms` CPU blur).
//!   3. Apps (`fly::snapshot_apps()`), 36 px icons, and Recent files are all warmed and cached
//!      strictly on background threads — pressing `Win` performs zero disk or COM I/O on the UI thread.
use super::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Condvar, OnceLock};

const WM_FS_ICON: u32 = WM_APP + 31;
const WM_FS_RECENT: u32 = WM_APP + 32;

#[derive(Clone)]
pub(crate) struct FullApp {
    pub name: String,
    pub lower: String,
    pub initials: String,
    pub path: Vec<u16>,
    pub path_str: String,
}

#[derive(Clone)]
struct RecentItem {
    name: String,
    parent: String,
    path: String,
    tag: &'static str,
    badge_col: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    All,
    Pinned,
    Recent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    None,
    Search,
    ClearSearch,
    Tab(Tab),
    App(usize),
    Page(usize),
    Recent(usize),
    Explorer,
    RunBox,
    Settings,
    Power(u8),
}

struct Layout {
    w: i32,
    search: RECT,
    clear: RECT,
    tabs: [(Tab, RECT); 3],
    cols: usize,
    rows: usize,
    grid_x: i32,
    grid_y: i32,
    cell_w: i32,
    cell_h: i32,
    dots_y: i32,
    recent_label_y: i32,
    recent_rects: Vec<RECT>,
    footer: RECT,
    foot_btns: [(Hit, RECT); 7],
}

static RECENT_CACHE: Mutex<Vec<RecentItem>> = Mutex::new(Vec::new());
static RECENT_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RECENT_LOADING: AtomicBool = AtomicBool::new(false);
static FULL_HW: AtomicIsize = AtomicIsize::new(0);
static FULL_OPEN: AtomicBool = AtomicBool::new(false);
static OPENED_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct FullIconQueue {
    fifo: VecDeque<(Vec<u16>, i32)>,
    queued: HashSet<Vec<u16>>,
}

static FULL_ICON_WORK: OnceLock<(Mutex<FullIconQueue>, Condvar)> = OnceLock::new();
static FULL_ICON_DONE: Mutex<Vec<(Vec<u16>, isize)>> = Mutex::new(Vec::new());
static FULL_ICON_POSTED: AtomicBool = AtomicBool::new(false);

struct State {
    hwnd: HWND,
    query: String,
    tab: Tab,
    page: usize,
    sel: usize,
    hover: Hit,
    confirm_power: i32,
    apps: Vec<FullApp>,
    filtered: Vec<usize>,
    recent: Vec<RecentItem>,
    icons: HashMap<Vec<u16>, HICON>,
    user: String,
    backdrop_key: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            hwnd: null_mut(),
            query: String::new(),
            tab: Tab::All,
            page: 0,
            sel: 0,
            hover: Hit::None,
            confirm_power: -1,
            apps: Vec::new(),
            filtered: Vec::new(),
            recent: Vec::new(),
            icons: HashMap::new(),
            user: std::env::var("USERNAME").unwrap_or_else(|_| "User".to_string()),
            backdrop_key: 0,
        }
    }
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

fn full_icon_worker() -> &'static (Mutex<FullIconQueue>, Condvar) {
    FULL_ICON_WORK.get_or_init(|| {
        let pair = (
            Mutex::new(FullIconQueue { fifo: VecDeque::new(), queued: HashSet::new() }),
            Condvar::new(),
        );
        std::thread::spawn(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let (lock, cvar) = FULL_ICON_WORK.get().unwrap();
            loop {
                let item = {
                    let mut q = lock.lock().unwrap();
                    while q.fifo.is_empty() {
                        q = cvar.wait(q).unwrap();
                    }
                    let it = q.fifo.pop_front().unwrap();
                    q.queued.remove(&it.0);
                    it
                };
                let ic = lnk_icon_at(&item.0, item.1);
                FULL_ICON_DONE.lock().unwrap().push((item.0, ic as isize));
                let hw = FULL_HW.load(Relaxed);
                if hw != 0 && FULL_OPEN.load(Relaxed) && !FULL_ICON_POSTED.swap(true, std::sync::atomic::Ordering::Release) {
                    PostMessageW(hw as HWND, WM_FS_ICON, 0, 0);
                }
            }
        });
        pair
    })
}

fn enqueue_full_icon(path: Vec<u16>, px: i32) {
    let (lock, cvar) = full_icon_worker();
    let mut q = lock.lock().unwrap();
    if q.queued.insert(path.clone()) {
        q.fifo.push_back((path, px));
        cvar.notify_one();
    }
}

fn classify_recent(path: &str, is_dir: bool) -> (&'static str, u32) {
    if is_dir {
        return ("DIR", 0x0046_B5F5); // warm amber in COLORREF (BBGGRR)
    }
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "svg" => ("IMG", 0x00D4_84E8),
        "mp4" | "mkv" | "webm" | "mov" | "avi" => ("VID", 0x007A_5CF6),
        "pdf" => ("PDF", 0x004E_4EF0),
        "rs" | "py" | "js" | "ts" | "toml" | "json" | "md" | "txt" => ("CODE", 0x0081_B910),
        "zip" | "7z" | "rar" | "tar" | "gz" => ("ZIP", 0x000B_9EF5),
        _ => ("DOC", 0x00F6_823B),
    }
}

/// Background worker: reads up to 12 most recent files/folders from Windows Recent without ever touching the UI thread.
pub(crate) fn warm_recent() {
    let now = unsafe { now_ms() };
    if now.saturating_sub(RECENT_AT.load(Relaxed)) < 45_000 && !RECENT_CACHE.lock().unwrap().is_empty() {
        return;
    }
    if RECENT_LOADING.swap(true, std::sync::atomic::Ordering::Acquire) {
        return;
    }
    std::thread::spawn(|| {
        let items = load_recent_bg(12);
        *RECENT_CACHE.lock().unwrap() = items;
        RECENT_AT.store(unsafe { now_ms() }, Relaxed);
        RECENT_LOADING.store(false, std::sync::atomic::Ordering::Release);
        let hw = FULL_HW.load(Relaxed);
        if hw != 0 && FULL_OPEN.load(Relaxed) {
            unsafe { PostMessageW(hw as HWND, WM_FS_RECENT, 0, 0) };
        }
    });
}

fn load_recent_bg(limit: usize) -> Vec<RecentItem> {
    let Some(appdata) = std::env::var_os("APPDATA") else { return Vec::new() };
    let recent_dir = PathBuf::from(appdata).join(r"Microsoft\Windows\Recent");
    let Ok(rd) = std::fs::read_dir(&recent_dir) else { return Vec::new() };
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((mtime, p))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        for (_, lnk_path) in entries.into_iter().take(48) {
            if out.len() >= limit {
                break;
            }
            let lw = wide(&lnk_path.to_string_lossy());
            let Some(d) = read_lnk_details(&lw) else { continue };
            if d.target.is_empty() {
                continue;
            }
            let key = d.target.to_lowercase();
            if !seen.insert(key) {
                continue;
            }
            let tp = std::path::Path::new(&d.target);
            let Ok(meta) = std::fs::metadata(tp) else { continue };
            let is_dir = meta.is_dir();
            let name = tp.file_name().and_then(|n| n.to_str()).unwrap_or(&d.target).to_string();
            let parent = tp.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("").to_string();
            let (tag, badge_col) = classify_recent(&d.target, is_dir);
            out.push(RecentItem { name, parent, path: d.target, tag, badge_col });
        }
        windows::Win32::System::Com::CoUninitialize();
    }
    out
}

pub(crate) fn is_open() -> bool {
    FULL_OPEN.load(Relaxed)
}

pub(crate) fn close() {
    if !FULL_OPEN.swap(false, Relaxed) {
        return;
    }
    ST.with_borrow_mut(|s| {
        s.confirm_power = -1;
        s.hover = Hit::None;
        if !s.hwnd.is_null() {
            unsafe { ShowWindow(s.hwnd, SW_HIDE) };
        }
    });
    let bar = BAR.load(Relaxed) as HWND;
    if !bar.is_null() {
        unsafe { InvalidateRect(bar, null(), 0) };
    }
}

pub(crate) fn toggle() {
    if is_open() {
        close();
    } else {
        open_now();
    }
}

/// Computes the screen area available for the Launchpad (full primary monitor, keeping clear of the taskbar).
unsafe fn full_rect() -> RECT {
    let sw = GetSystemMetrics(SM_CXSCREEN);
    let sh = GetSystemMetrics(SM_CYSCREEN);
    let bh = if i18n::style::autohide() { 0 } else { bar_h() + dock_gap() };
    if vert() {
        if i18n::style::side() == i18n::style::Side::Left {
            RECT { left: bh, top: 0, right: sw, bottom: sh }
        } else {
            RECT { left: 0, top: 0, right: sw - bh, bottom: sh }
        }
    } else if at_top() {
        RECT { left: 0, top: bh, right: sw, bottom: sh }
    } else {
        RECT { left: 0, top: 0, right: sw, bottom: sh - bh }
    }
}

unsafe fn ensure_window() -> HWND {
    let existing = ST.with_borrow(|s| s.hwnd);
    if !existing.is_null() && IsWindow(existing) != 0 {
        return existing;
    }
    let hi = GetModuleHandleW(null());
    let cls = wide("topbar_fullstart");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: hi,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        lpszClassName: cls.as_ptr(),
        ..zeroed()
    };
    RegisterClassW(&wc);
    let r = full_rect();
    let hw = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        cls.as_ptr(),
        null(),
        WS_POPUP,
        r.left,
        r.top,
        (r.right - r.left).max(1),
        (r.bottom - r.top).max(1),
        null_mut(),
        null_mut(),
        hi,
        null(),
    );
    if !hw.is_null() {
        ST.with_borrow_mut(|s| s.hwnd = hw);
        FULL_HW.store(hw as isize, Relaxed);
    }
    hw
}

unsafe fn sync_backdrop(hw: HWND) {
    let p = pal();
    let dark = !style().light();
    let key = key_of((p.bg, p.line, dark));
    let changed = ST.with_borrow_mut(|s| {
        if s.backdrop_key == key {
            false
        } else {
            s.backdrop_key = key;
            true
        }
    });
    if !changed {
        return;
    }
    let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
    let _ = DwmExtendFrameIntoClientArea(hw, &margins);
    let d: i32 = i32::from(dark);
    let _ = DwmSetWindowAttribute(hw, 20, &d as *const i32 as _, 4);
    let corner: i32 = 1; // DWMWCP_DONOTROUND (flush fullscreen veil)
    let _ = DwmSetWindowAttribute(hw, 33, &corner as *const i32 as _, 4);
    let no_border: u32 = 0xFFFF_FFFE;
    let _ = DwmSetWindowAttribute(hw, 34, &no_border as *const u32 as _, 4);
    // Crisp frosted DWM Acrylic veil (GPU-composited in 0 ms)
    set_acrylic(hw, true, p.bg, if dark { 76 } else { 82 });
}

fn match_score(app: &FullApp, q: &str) -> Option<u8> {
    if q.is_empty() {
        return Some(0);
    }
    if app.lower.starts_with(q) {
        Some(0)
    } else if app.lower.split(|c: char| !c.is_alphanumeric()).any(|w| w.starts_with(q)) {
        Some(1)
    } else if app.initials.starts_with(q) {
        Some(2)
    } else if app.lower.contains(q) {
        Some(3)
    } else {
        None
    }
}

fn refilter(s: &mut State) {
    let q = s.query.trim().to_lowercase();
    let mut scored: Vec<(u8, bool, usize)> = Vec::new();
    for (i, a) in s.apps.iter().enumerate() {
        let pinned = fly::start_pinned(&a.path_str);
        if s.tab == Tab::Pinned && q.is_empty() && !pinned {
            continue;
        }
        if let Some(sc_rank) = match_score(a, &q) {
            scored.push((sc_rank, !pinned, i));
        }
    }
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(s.apps[a.2].lower.cmp(&s.apps[b.2].lower)));
    s.filtered = scored.into_iter().map(|x| x.2).collect();
    s.page = 0;
    s.sel = 0;
}

fn drain_full_icons() {
    FULL_ICON_POSTED.store(false, Relaxed);
    let ready: Vec<(Vec<u16>, isize)> = FULL_ICON_DONE.lock().unwrap().drain(..).collect();
    if ready.is_empty() {
        return;
    }
    ST.with_borrow_mut(|s| {
        for (path, ic) in ready {
            if let Some(old) = s.icons.insert(path, ic as HICON) {
                if !old.is_null() && old != ic as HICON {
                    unsafe { DestroyIcon(old) };
                }
            }
        }
    });
}

fn open_now() {
    unsafe {
        let hw = ensure_window();
        if hw.is_null() {
            return;
        }
        let r = full_rect();
        SetWindowPos(hw, HWND_TOPMOST, r.left, r.top, (r.right - r.left).max(1), (r.bottom - r.top).max(1), SWP_NOACTIVATE);
        sync_backdrop(hw);

        // Zero blocking I/O: read already-warmed caches immediately; trigger background refresh if stale.
        let apps = fly::snapshot_apps();
        let recent = RECENT_CACHE.lock().unwrap().clone();
        warm_recent();
        drain_full_icons();

        ST.with_borrow_mut(|s| {
            s.query.clear();
            s.tab = Tab::All;
            s.page = 0;
            s.sel = 0;
            s.hover = Hit::None;
            s.confirm_power = -1;
            s.apps = apps;
            s.recent = recent;
            refilter(s);
        });

        OPENED_AT.store(now_ms(), Relaxed);
        FULL_OPEN.store(true, Relaxed);
        ShowWindow(hw, SW_SHOW);
        RedrawWindow(hw, null(), null_mut(), RDW_INVALIDATE | RDW_UPDATENOW);
        force_fg(hw);
        let _ = SetForegroundWindow(hw);
    }
}

fn compute_layout(w: i32, h: i32, tab: Tab, searching: bool, recent_count: usize) -> Layout {
    let cw = sc(880).min(w - sc(64)).max(sc(420));
    let cx = (w - cw) / 2;

    // Top spacing scales gracefully with monitor height
    let top_pad = sc(44).min((h / 14).max(sc(20)));

    // Search capsule
    let sw = sc(580).min(cw);
    let sh = sc(46);
    let sx = (w - sw) / 2;
    let search = RECT { left: sx, top: top_pad, right: sx + sw, bottom: top_pad + sh };
    let clear = RECT { left: search.right - sc(40), top: search.top + sc(6), right: search.right - sc(6), bottom: search.bottom - sc(6) };

    // Filter tabs row
    let tab_y = search.bottom + sc(18);
    let tab_h = sc(32);
    let tab_w = [sc(142), sc(126), sc(110)];
    let gap = sc(10);
    let total_tw = tab_w.iter().sum::<i32>() + gap * 2;
    let mut tx = (w - total_tw) / 2;
    let tabs = [
        (Tab::All, { let r = RECT { left: tx, top: tab_y, right: tx + tab_w[0], bottom: tab_y + tab_h }; tx += tab_w[0] + gap; r }),
        (Tab::Pinned, { let r = RECT { left: tx, top: tab_y, right: tx + tab_w[1], bottom: tab_y + tab_h }; tx += tab_w[1] + gap; r }),
        (Tab::Recent, RECT { left: tx, top: tab_y, right: tx + tab_w[2], bottom: tab_y + tab_h }),
    ];

    // Footer at bottom
    let foot_h = sc(50);
    let foot_y = h - foot_h - sc(24);
    let footer = RECT { left: cx, top: foot_y, right: cx + cw, bottom: foot_y + foot_h };
    let bw = sc(38);
    let bh = sc(36);
    let by = footer.top + (foot_h - bh) / 2;
    let bgap = sc(6);
    let right_kinds = [Hit::Explorer, Hit::RunBox, Hit::Settings, Hit::Power(0), Hit::Power(1), Hit::Power(2), Hit::Power(3)];
    let mut rx = footer.right - sc(10) - (7 * bw + 6 * bgap + sc(10));
    let mut foot_btns = [(Hit::None, RECT { left: 0, top: 0, right: 0, bottom: 0 }); 7];
    for (idx, &hk) in right_kinds.iter().enumerate() {
        if idx == 3 {
            rx += sc(10); // small visual gap before power cluster
        }
        foot_btns[idx] = (hk, RECT { left: rx, top: by, right: rx + bw, bottom: by + bh });
        rx += bw + bgap;
    }

    // Recent files area (either full view in Tab::Recent or compact 1-row strip at bottom of Tab::All)
    let show_recent_strip = tab == Tab::All && !searching && recent_count > 0 && h >= sc(620);
    let grid_y = tab_y + tab_h + sc(22);
    let cell_h = sc(104);
    let cols = ((cw / sc(122)) as usize).clamp(4, 7);
    let cell_w = cw / cols as i32;
    let grid_x = cx + (cw - cell_w * cols as i32) / 2;

    let (rows, dots_y, recent_label_y, recent_rects) = if tab == Tab::Recent && !searching {
        let r_cols = if cw >= sc(760) { 3 } else { 2 };
        let r_gap = sc(12);
        let card_w = (cw - r_gap * (r_cols - 1)) / r_cols;
        let card_h = sc(56);
        let mut rects = Vec::new();
        for i in 0..recent_count.min(12) {
            let col = i as i32 % r_cols;
            let row = i as i32 / r_cols;
            let y = grid_y + row * (card_h + r_gap);
            if y + card_h > footer.top - sc(16) {
                break;
            }
            let x = cx + col * (card_w + r_gap);
            rects.push(RECT { left: x, top: y, right: x + card_w, bottom: y + card_h });
        }
        (0, 0, 0, rects)
    } else {
        let recent_block_h = if show_recent_strip { sc(86) } else { 0 };
        let dots_h = sc(24);
        let avail_grid = (footer.top - sc(14) - recent_block_h - dots_h - grid_y).max(cell_h);
        let rows = ((avail_grid / cell_h) as usize).clamp(1, 5);
        let dots_y = grid_y + rows as i32 * cell_h + sc(6);
        let recent_label_y = dots_y + sc(24);
        let mut rects = Vec::new();
        if show_recent_strip {
            let n = recent_count.min(4);
            let r_gap = sc(10);
            let card_w = (cw - r_gap * 3) / 4;
            let card_h = sc(50);
            let ry = recent_label_y + sc(22);
            for i in 0..n {
                let x = cx + i as i32 * (card_w + r_gap);
                rects.push(RECT { left: x, top: ry, right: x + card_w, bottom: ry + card_h });
            }
        }
        (rows, dots_y, recent_label_y, rects)
    };

    Layout {
        w,
        search,
        clear,
        tabs,
        cols,
        rows,
        grid_x,
        grid_y,
        cell_w,
        cell_h,
        dots_y,
        recent_label_y,
        recent_rects,
        footer,
        foot_btns,
    }
}

fn pages_count(total: usize, per_page: usize) -> usize {
    if per_page == 0 { 1 } else { total.div_ceil(per_page).max(1) }
}

fn hit_test(l: &Layout, s: &State, x: i32, y: i32) -> Hit {
    let inside = |r: RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
    if !s.query.is_empty() && inside(l.clear) {
        return Hit::ClearSearch;
    }
    if inside(l.search) {
        return Hit::Search;
    }
    for (t, r) in l.tabs {
        if inside(r) {
            return Hit::Tab(t);
        }
    }
    for (hk, r) in l.foot_btns {
        if inside(r) {
            return hk;
        }
    }
    for (i, &r) in l.recent_rects.iter().enumerate() {
        if inside(r) {
            return Hit::Recent(i);
        }
    }
    let searching = !s.query.trim().is_empty();
    if s.tab != Tab::Recent || searching {
        let per_page = l.cols * l.rows;
        let start = s.page * per_page;
        let end = (start + per_page).min(s.filtered.len());
        for slot in 0..(end.saturating_sub(start)) {
            let col = (slot % l.cols) as i32;
            let row = (slot / l.cols) as i32;
            let r = RECT {
                left: l.grid_x + col * l.cell_w + sc(4),
                top: l.grid_y + row * l.cell_h + sc(4),
                right: l.grid_x + (col + 1) * l.cell_w - sc(4),
                bottom: l.grid_y + (row + 1) * l.cell_h - sc(4),
            };
            if inside(r) {
                return Hit::App(start + slot);
            }
        }
        let pages = pages_count(s.filtered.len(), per_page);
        if pages > 1 {
            let dot_sp = sc(18);
            let total_dw = (pages as i32) * dot_sp;
            let dx0 = (l.w - total_dw) / 2;
            if y >= l.dots_y - sc(4) && y <= l.dots_y + sc(16) && x >= dx0 && x < dx0 + total_dw {
                let p = ((x - dx0) / dot_sp) as usize;
                if p < pages {
                    return Hit::Page(p);
                }
            }
        }
    }
    Hit::None
}

unsafe fn paint(hw: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let wdc = BeginPaint(hw, &mut ps);
    let mut cr: RECT = zeroed();
    GetClientRect(hw, &mut cr);
    let (w, h) = (cr.right.max(1), cr.bottom.max(1));

    let dc = CreateCompatibleDC(wdc);
    let (bmp, bits) = back_buffer(wdc, w, h, true);
    let old = SelectObject(dc, bmp);

    let p = pal();
    fill(dc, cr, p.bg, 0);
    let bg = background(bits, w, h);

    SetBkMode(dc, TRANSPARENT as i32);
    let ui = wide(ui_face());
    let gf = wide(winrust_common::style::icon_face());
    let mk = |f: &[u16], px: i32, wt: i32| CreateFontW(-sc(px), 0, 0, 0, wt, 0, 0, 0, 1, 0, 0, 4 /* grayscale AA over Acrylic */, 0, f.as_ptr());
    let f_search = mk(&ui, 15, 400);
    let f_ui = mk(&ui, 12, 400);
    let f_bold = mk(&ui, 12, 600);
    let f_sm = mk(&ui, 11, 400);
    let f_glyph = mk(&gf, 16, 400);
    let of = SelectObject(dc, f_ui);

    ST.with_borrow(|s| {
        let searching = !s.query.trim().is_empty();
        let l = compute_layout(w, h, s.tab, searching, s.recent.len());

        // 1. Search capsule
        let search_bg = mix(p.bg, p.text, 0.08);
        fill(dc, l.search, search_bg, sc(23));
        outline(dc, l.search, mix(p.accent, p.line, 0.45), sc(23));
        SelectObject(dc, f_glyph);
        text(
            dc,
            "\u{E721}",
            RECT { left: l.search.left + sc(16), top: l.search.top, right: l.search.left + sc(42), bottom: l.search.bottom },
            p.dim,
            DT_CENTER,
        );
        SelectObject(dc, f_search);
        let q_rect = RECT { left: l.search.left + sc(46), top: l.search.top, right: l.search.right - sc(44), bottom: l.search.bottom };
        if s.query.is_empty() {
            text(
                dc,
                t!("Поиск приложений…", "Search apps…", ja: "アプリを検索…", pt: "Pesquisar apps…", zh: "搜索应用…", es: "Buscar aplicaciones…", de: "Apps durchsuchen…", fr: "Rechercher des applications…", tr: "Uygulama ara…", tw: "搜尋應用程式…", ko: "앱 검색…"),
                q_rect,
                p.dim,
                DT_LEFT,
            );
        } else {
            let shown = format!("{}|", s.query);
            text(dc, &shown, q_rect, p.text, DT_LEFT);
            SelectObject(dc, f_glyph);
            let clear_col = if s.hover == Hit::ClearSearch { p.text } else { p.dim };
            text(dc, "\u{E711}", l.clear, clear_col, DT_CENTER);
        }

        // 2. Filter tabs
        let tab_names = [
            (Tab::All, t!("Все приложения", "All apps", ja: "すべてのアプリ", pt: "Todos os apps", zh: "所有应用", es: "Todas las apps", de: "Alle Apps", fr: "Toutes les apps", tr: "Tüm uygulamalar", tw: "所有應用程式", ko: "모든 앱")),
            (Tab::Pinned, t!("Закреплённые", "Pinned", ja: "ピン留め", pt: "Fixados", zh: "已固定", es: "Fijadas", de: "Angeheftet", fr: "Épinglées", tr: "Sabitlenenler", tw: "已釘選", ko: "고정됨")),
            (Tab::Recent, t!("Недавние", "Recent", ja: "最近", pt: "Recentes", zh: "最近", es: "Recientes", de: "Zuletzt", fr: "Récents", tr: "Son kullanılanlar", tw: "最近", ko: "최근 항목")),
        ];
        SelectObject(dc, f_bold);
        for (i, (tab_k, tr)) in l.tabs.iter().enumerate() {
            let active = !searching && s.tab == *tab_k;
            let hot = s.hover == Hit::Tab(*tab_k);
            let bg_c = if active {
                p.accent
            } else if hot {
                mix(p.bg, p.text, 0.14)
            } else {
                mix(p.bg, p.text, 0.06)
            };
            let fg_c = if active { 0x0012_0E0B } else { p.text };
            fill(dc, *tr, bg_c, sc(16));
            text(dc, tab_names[i].1, *tr, fg_c, DT_CENTER);
        }

        // 3. Main apps grid (or Recent full grid)
        let icon_sz = sc(36);
        if s.tab != Tab::Recent || searching {
            let per_page = l.cols * l.rows;
            let start = s.page * per_page;
            let end = (start + per_page).min(s.filtered.len());
            if s.filtered.is_empty() {
                SelectObject(dc, f_search);
                text(
                    dc,
                    t!("Ничего не найдено", "No apps found", ja: "見つかりません", pt: "Nada encontrado", zh: "未找到应用", es: "No se encontraron apps", de: "Keine Apps gefunden", fr: "Aucune application trouvée", tr: "Uygulama bulunamadı", tw: "找不到應用程式", ko: "앱을 찾을 수 없음"),
                    RECT { left: l.grid_x, top: l.grid_y + sc(40), right: l.grid_x + l.cols as i32 * l.cell_w, bottom: l.grid_y + sc(80) },
                    p.dim,
                    DT_CENTER,
                );
            } else {
                for slot in 0..(end.saturating_sub(start)) {
                    let idx = start + slot;
                    let app = &s.apps[s.filtered[idx]];
                    let col = (slot % l.cols) as i32;
                    let row = (slot / l.cols) as i32;
                    let card = RECT {
                        left: l.grid_x + col * l.cell_w + sc(5),
                        top: l.grid_y + row * l.cell_h + sc(4),
                        right: l.grid_x + (col + 1) * l.cell_w - sc(5),
                        bottom: l.grid_y + (row + 1) * l.cell_h - sc(4),
                    };
                    let selected = idx == s.sel;
                    let hot = s.hover == Hit::App(idx);
                    if selected || hot {
                        let fill_c = if selected { mix(p.bg, p.accent, 0.22) } else { mix(p.bg, p.text, 0.11) };
                        fill(dc, card, fill_c, sc(12));
                        if selected {
                            outline(dc, card, mix(p.accent, p.text, 0.2), sc(12));
                        }
                    }

                    // 36x36 crisp app icon
                    let ix = (card.left + card.right - icon_sz) / 2;
                    let iy = card.top + sc(12);
                    if let Some(&ic) = s.icons.get(&app.path) {
                        if !ic.is_null() {
                            DrawIconEx(dc, ix, iy, ic, icon_sz, icon_sz, 0, null_mut(), DI_NORMAL);
                        } else {
                            draw_app_placeholder(dc, ix, iy, icon_sz, &app.name, p.bg, p.accent, p.text, f_bold);
                        }
                    } else {
                        draw_app_placeholder(dc, ix, iy, icon_sz, &app.name, p.bg, p.accent, p.text, f_bold);
                        enqueue_full_icon(app.path.clone(), icon_sz);
                    }

                    // Small pin indicator dot when pinned
                    if fly::start_pinned(&app.path_str) {
                        fill(
                            dc,
                            RECT { left: card.right - sc(13), top: card.top + sc(8), right: card.right - sc(8), bottom: card.top + sc(13) },
                            p.accent,
                            sc(3),
                        );
                    }

                    // App title (up to 2 lines, centered)
                    SelectObject(dc, f_ui);
                    SetTextColor(dc, p.text);
                    let mut tr = RECT {
                        left: card.left + sc(6),
                        top: iy + icon_sz + sc(7),
                        right: card.right - sc(6),
                        bottom: card.bottom - sc(4),
                    };
                    let tw = wide(&app.name);
                    DrawTextW(dc, tw.as_ptr(), -1, &mut tr, DT_CENTER | DT_WORDBREAK | DT_END_ELLIPSIS | DT_NOPREFIX);
                }

                // Page dots
                let pages = pages_count(s.filtered.len(), per_page);
                if pages > 1 {
                    let dot_sp = sc(18);
                    let dx0 = (w - (pages as i32) * dot_sp) / 2;
                    for pg in 0..pages {
                        let active = pg == s.page;
                        let r_d = if active { sc(4) } else { sc(3) };
                        let dcx = dx0 + pg as i32 * dot_sp + dot_sp / 2;
                        let dcy = l.dots_y + sc(6);
                        let col = if active { p.accent } else if s.hover == Hit::Page(pg) { p.text } else { mix(p.bg, p.text, 0.35) };
                        fill(dc, RECT { left: dcx - r_d, top: dcy - r_d, right: dcx + r_d, bottom: dcy + r_d }, col, r_d);
                    }
                }
            }
        }

        // 4. Recent files cards (compact strip on Tab::All or full grid on Tab::Recent)
        if !l.recent_rects.is_empty() {
            if l.recent_label_y > 0 {
                SelectObject(dc, f_sm);
                text(
                    dc,
                    t!("Недавние файлы", "Recent files", ja: "最近のファイル", pt: "Arquivos recentes", zh: "最近的文件", es: "Archivos recientes", de: "Zuletzt verwendet", fr: "Fichiers récents", tr: "Son dosyalar", tw: "最近的檔案", ko: "최근 파일"),
                    RECT { left: l.footer.left + sc(4), top: l.recent_label_y, right: l.footer.right, bottom: l.recent_label_y + sc(18) },
                    p.dim,
                    DT_LEFT,
                );
            }
            for (i, &rc) in l.recent_rects.iter().enumerate() {
                let Some(item) = s.recent.get(i) else { break };
                let hot = s.hover == Hit::Recent(i);
                fill(dc, rc, mix(p.bg, p.text, if hot { 0.14 } else { 0.06 }), sc(10));
                if hot {
                    outline(dc, rc, mix(p.line, p.text, 0.25), sc(10));
                }
                let badge = RECT { left: rc.left + sc(8), top: rc.top + sc(10), right: rc.left + sc(44), bottom: rc.bottom - sc(10) };
                fill(dc, badge, mix(p.bg, item.badge_col, 0.28), sc(6));
                SelectObject(dc, f_sm);
                text(dc, item.tag, badge, item.badge_col, DT_CENTER);

                let tx = badge.right + sc(9);
                let mid = (rc.top + rc.bottom) / 2;
                SelectObject(dc, f_bold);
                text(dc, &item.name, RECT { left: tx, top: rc.top + sc(6), right: rc.right - sc(8), bottom: mid + sc(2) }, p.text, DT_LEFT);
                SelectObject(dc, f_sm);
                text(dc, &item.parent, RECT { left: tx, top: mid - sc(1), right: rc.right - sc(8), bottom: rc.bottom - sc(5) }, p.dim, DT_LEFT);
            }
        } else if s.tab == Tab::Recent && !searching {
            SelectObject(dc, f_search);
            text(
                dc,
                t!("Недавних файлов пока нет", "No recent files yet", ja: "最近のファイルはありません", pt: "Nenhum arquivo recente", zh: "暂无最近文件", es: "Sin archivos recientes", de: "Noch keine aktuellen Dateien", fr: "Aucun fichier récent", tr: "Henüz son dosya yok", tw: "尚無最近檔案", ko: "최근 파일 없음"),
                RECT { left: l.footer.left, top: l.grid_y + sc(40), right: l.footer.right, bottom: l.grid_y + sc(80) },
                p.dim,
                DT_CENTER,
            );
        }

        // 5. Footer bar (user badge on left, utility + power buttons on right)
        fill(dc, l.footer, mix(p.bg, p.text, 0.06), sc(14));
        outline(dc, l.footer, mix(p.line, p.bg, 0.35), sc(14));
        let av = RECT { left: l.footer.left + sc(10), top: l.footer.top + sc(10), right: l.footer.left + sc(40), bottom: l.footer.bottom - sc(10) };
        fill(dc, av, mix(p.bg, p.accent, 0.35), sc(15));
        let initial = s.user.chars().next().unwrap_or('U').to_uppercase().to_string();
        SelectObject(dc, f_bold);
        text(dc, &initial, av, p.text, DT_CENTER);
        text(
            dc,
            &s.user,
            RECT { left: av.right + sc(10), top: l.footer.top, right: l.footer.left + sc(260), bottom: l.footer.bottom },
            p.text,
            DT_LEFT,
        );

        let glyphs = ["\u{E8B7}", "\u{E756}", "\u{E713}", "\u{E72E}", "\u{E708}", "\u{E777}", "\u{E7E8}"];
        SelectObject(dc, f_glyph);
        for (idx, &(hk, br)) in l.foot_btns.iter().enumerate() {
            let armed = matches!(hk, Hit::Power(k) if k >= 2 && s.confirm_power == k as i32);
            let hot = s.hover == hk;
            if armed || hot {
                let c = if armed { BAD } else { mix(p.bg, p.text, 0.14) };
                fill(dc, br, c, sc(8));
            }
            let fg = if armed { 0x00FF_FFFF } else if hot { p.text } else { p.dim };
            text(dc, glyphs[idx], br, fg, DT_CENTER);
        }
    });

    SelectObject(dc, of);
    for f in [f_search, f_ui, f_bold, f_sm, f_glyph] {
        DeleteObject(f);
    }

    // Porter-Duff unmix onto DWM Acrylic glass
    GdiFlush();
    if !bits.is_null() {
        let px = std::slice::from_raw_parts_mut(bits, bg.len());
        px.iter_mut().zip(&bg).for_each(|(p_px, &b)| *p_px = unmix_pixel(b, *p_px));
    }
    BitBlt(wdc, 0, 0, w, h, dc, 0, 0, SRCCOPY);

    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
    EndPaint(hw, &ps);
}

unsafe fn outline(dc: HDC, r: RECT, col: u32, rad: i32) {
    let pen = CreatePen(PS_SOLID, 1, col);
    let op = SelectObject(dc, pen);
    let ob = SelectObject(dc, GetStockObject(NULL_BRUSH));
    let d = rad * 2;
    RoundRect(dc, r.left, r.top, r.right, r.bottom, d, d);
    SelectObject(dc, op);
    SelectObject(dc, ob);
    DeleteObject(pen);
}

unsafe fn draw_app_placeholder(dc: HDC, x: i32, y: i32, sz: i32, name: &str, bg: u32, accent: u32, fg: u32, f: HFONT) {
    let r = RECT { left: x, top: y, right: x + sz, bottom: y + sz };
    fill(dc, r, mix(bg, accent, 0.25), sc(9));
    SelectObject(dc, f);
    let ch = name.chars().next().unwrap_or('?').to_uppercase().to_string();
    text(dc, &ch, r, fg, DT_CENTER);
}

unsafe fn activate_hit(hw: HWND, hit: Hit) {
    match hit {
        Hit::None => close(),
        Hit::Search => {}
        Hit::ClearSearch => {
            ST.with_borrow_mut(|s| {
                s.query.clear();
                refilter(s);
            });
            InvalidateRect(hw, null(), 0);
        }
        Hit::Tab(t) => {
            ST.with_borrow_mut(|s| {
                s.tab = t;
                s.confirm_power = -1;
                refilter(s);
            });
            InvalidateRect(hw, null(), 0);
        }
        Hit::Page(pg) => {
            ST.with_borrow_mut(|s| s.page = pg);
            InvalidateRect(hw, null(), 0);
        }
        Hit::App(idx) => {
            let path = ST.with_borrow(|s| s.filtered.get(idx).and_then(|&ai| s.apps.get(ai)).map(|a| a.path.clone()));
            if let Some(p) = path {
                close();
                open(&p);
            }
        }
        Hit::Recent(idx) => {
            let path = ST.with_borrow(|s| s.recent.get(idx).map(|r| wide(&r.path)));
            if let Some(p) = path {
                close();
                open(&p);
            }
        }
        Hit::Explorer => {
            close();
            if let Some(handler) = custom_folder_handler() {
                if winrust_common::launch::program_with_args(&handler, "", None) {
                    return;
                }
            }
            if let Some(exe) = file_manager::replacement() {
                let _ = winrust_common::launch::program(&exe.to_string_lossy());
                return;
            }
            open(&wide("explorer.exe"));
        }
        Hit::RunBox => {
            close();
            run_box();
        }
        Hit::Settings => {
            close();
            crate::bar_settings();
        }
        Hit::Power(k) => {
            if k >= 2 {
                let armed = ST.with_borrow_mut(|s| {
                    if s.confirm_power == k as i32 {
                        true
                    } else {
                        s.confirm_power = k as i32;
                        false
                    }
                });
                if !armed {
                    InvalidateRect(hw, null(), 0);
                    return;
                }
            }
            close();
            use std::os::windows::process::CommandExt;
            const NO_WINDOW: u32 = 0x0800_0000;
            match k {
                0 => { let _ = Command::new("rundll32.exe").args(["user32.dll,LockWorkStation"]).creation_flags(NO_WINDOW).spawn(); }
                1 => { std::thread::spawn(|| fly::sleep_now()); }
                2 => { let _ = Command::new("shutdown").args(["/r", "/t", "0"]).creation_flags(NO_WINDOW).spawn(); }
                _ => { let _ = Command::new("shutdown").args(["/s", "/t", "0"]).creation_flags(NO_WINDOW).spawn(); }
            }
        }
    }
}

unsafe extern "system" fn proc(hw: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint(hw);
            0
        }
        WM_FS_ICON => {
            drain_full_icons();
            if is_open() {
                InvalidateRect(hw, null(), 0);
            }
            0
        }
        WM_FS_RECENT => {
            let items = RECENT_CACHE.lock().unwrap().clone();
            ST.with_borrow_mut(|s| s.recent = items);
            if is_open() {
                InvalidateRect(hw, null(), 0);
            }
            0
        }
        WM_ACTIVATE => {
            // Ignore transient WA_INACTIVE fired during the first 200 ms of ShowWindow/force_fg/Win-key release
            if (wp & 0xFFFF) == 0 && is_open() && now_ms().saturating_sub(OPENED_AT.load(Relaxed)) >= 200 {
                fly::record_start_deact();
                close();
            }
            0
        }
        WM_MOUSEMOVE => {
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut cr: RECT = zeroed();
            GetClientRect(hw, &mut cr);
            let changed = ST.with_borrow_mut(|s| {
                let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
                let h = hit_test(&l, s, x, y);
                if h != s.hover {
                    s.hover = h;
                    true
                } else {
                    false
                }
            });
            if changed {
                InvalidateRect(hw, null(), 0);
            }
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut cr: RECT = zeroed();
            GetClientRect(hw, &mut cr);
            let hit = ST.with_borrow(|s| {
                let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
                hit_test(&l, s, x, y)
            });
            activate_hit(hw, hit);
            0
        }
        WM_RBUTTONDOWN => {
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut cr: RECT = zeroed();
            GetClientRect(hw, &mut cr);
            let app_path = ST.with_borrow(|s| {
                let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
                match hit_test(&l, s, x, y) {
                    Hit::App(idx) => s.filtered.get(idx).and_then(|&ai| s.apps.get(ai)).map(|a| a.path_str.clone()),
                    _ => None,
                }
            });
            if let Some(p) = app_path {
                fly::start_toggle(&p);
                ST.with_borrow_mut(|s| refilter(s));
                InvalidateRect(hw, null(), 0);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp >> 16) & 0xFFFF) as i16;
            let mut cr: RECT = zeroed();
            GetClientRect(hw, &mut cr);
            let changed = ST.with_borrow_mut(|s| {
                let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
                let per_page = l.cols * l.rows;
                let pages = pages_count(s.filtered.len(), per_page);
                if pages <= 1 {
                    return false;
                }
                let next = if delta < 0 { (s.page + 1).min(pages - 1) } else { s.page.saturating_sub(1) };
                if next != s.page {
                    s.page = next;
                    s.sel = (s.page * per_page).min(s.filtered.len().saturating_sub(1));
                    true
                } else {
                    false
                }
            });
            if changed {
                InvalidateRect(hw, null(), 0);
            }
            0
        }
        WM_KEYDOWN => {
            let mut cr: RECT = zeroed();
            GetClientRect(hw, &mut cr);
            match wp as u16 {
                VK_ESCAPE => {
                    let had_q = ST.with_borrow_mut(|s| {
                        if !s.query.is_empty() {
                            s.query.clear();
                            refilter(s);
                            true
                        } else {
                            false
                        }
                    });
                    if had_q {
                        InvalidateRect(hw, null(), 0);
                    } else {
                        close();
                    }
                }
                VK_RETURN => {
                    let sel = ST.with_borrow(|s| s.sel);
                    activate_hit(hw, Hit::App(sel));
                }
                VK_TAB => {
                    ST.with_borrow_mut(|s| {
                        s.tab = match s.tab { Tab::All => Tab::Pinned, Tab::Pinned => Tab::Recent, Tab::Recent => Tab::All };
                        refilter(s);
                    });
                    InvalidateRect(hw, null(), 0);
                }
                VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT => {
                    let vk = wp as u16;
                    ST.with_borrow_mut(|s| {
                        let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
                        let total = s.filtered.len();
                        let per_page = (l.cols * l.rows).max(1);
                        if total == 0 {
                            return;
                        }
                        s.sel = match vk {
                            VK_LEFT => s.sel.saturating_sub(1),
                            VK_RIGHT => (s.sel + 1).min(total - 1),
                            VK_UP => s.sel.saturating_sub(l.cols),
                            VK_DOWN => (s.sel + l.cols).min(total - 1),
                            VK_PRIOR => s.sel.saturating_sub(per_page),
                            VK_NEXT => (s.sel + per_page).min(total - 1),
                            _ => s.sel,
                        };
                        s.page = s.sel / per_page;
                    });
                    InvalidateRect(hw, null(), 0);
                }
                VK_BACK => {
                    let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                    ST.with_borrow_mut(|s| {
                        if ctrl {
                            s.query.clear();
                        } else {
                            s.query.pop();
                        }
                        refilter(s);
                    });
                    InvalidateRect(hw, null(), 0);
                }
                _ => {}
            }
            0
        }
        WM_CHAR => {
            let ch = wp as u32;
            if ch >= 0x20 && ch != 0x7F {
                if let Some(c) = char::from_u32(ch) {
                    ST.with_borrow_mut(|s| {
                        if s.query.chars().count() < 64 {
                            s.query.push(c);
                            refilter(s);
                        }
                    });
                    InvalidateRect(hw, null(), 0);
                }
            }
            0
        }
        _ => DefWindowProcW(hw, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_centers_grid_and_fits_on_1080p() {
        let l = compute_layout(1920, 1080, Tab::All, false, 4);
        assert!(l.cols >= 6 && l.rows >= 3, "cols={} rows={}", l.cols, l.rows);
        assert!(l.search.bottom < l.grid_y);
        assert!(l.dots_y < l.footer.top);
        assert_eq!(l.recent_rects.len(), 4);
        assert!(l.recent_rects[0].bottom < l.footer.top);
    }

    #[test]
    fn recent_classification_labels_common_types() {
        assert_eq!(classify_recent(r"C:\Projects", true).0, "DIR");
        assert_eq!(classify_recent("shot.png", false).0, "IMG");
        assert_eq!(classify_recent("clip.mp4", false).0, "VID");
        assert_eq!(classify_recent("spec.pdf", false).0, "PDF");
        assert_eq!(classify_recent("main.rs", false).0, "CODE");
    }
}
