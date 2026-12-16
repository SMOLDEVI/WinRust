//! Instant fullscreen Start launcher (Launchpad style) on native Windows 11 GPU DWM Acrylic.
//! Opt-in via `Opt::FullStart` ("Полноэкранное меню Пуск").
//!
//! Visual design:
//!   - Borderless 52 px app icons in an 8-column grid that smoothly zoom up to 60 px on hover (60 FPS).
//!   - Rounded search capsule with `[Alt] [Space]` keycap hints, pastel-accent tab pills, elongated
//!     active page dot, Recent files strip with `Показать все ›`, and a compact centered footer capsule.
//!   - Opens in < 15 ms: window is reused (`SW_SHOW` / `SW_HIDE`), blur is hardware GPU DWM Acrylic,
//!     and apps / 64 px icons / Recent files are warmed strictly on background threads.
use super::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Condvar, OnceLock};

const WM_FS_ICON: u32 = WM_APP + 31;
const WM_FS_RECENT: u32 = WM_APP + 32;
const ANIM_TIMER: usize = 9;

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
    sub: String,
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
    ShowAllRecent,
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
    show_all_recent: RECT,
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
    kbd_nav: bool,
    hover: Hit,
    zoom: HashMap<usize, f32>, // smooth per-slot hover/focus zoom in [0.0..=1.0]
    confirm_power: i32,
    apps: Vec<FullApp>,
    filtered: Vec<usize>,
    recent: Vec<RecentItem>,
    icons: HashMap<Vec<u16>, HICON>,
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
            kbd_nav: false,
            hover: Hit::None,
            zoom: HashMap::new(),
            confirm_power: -1,
            apps: Vec::new(),
            filtered: Vec::new(),
            recent: Vec::new(),
            icons: HashMap::new(),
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
        return ("DIR", 0x0046_B5F5); // warm folder gold in COLORREF (BBGGRR)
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
            let parent = tp.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
            let kind_lbl = if is_dir { t!("Папка", "Folder") } else { t!("Файл", "File") };
            let sub = if parent.is_empty() { kind_lbl.to_string() } else { format!("{kind_lbl} · {parent}") };
            let (tag, badge_col) = classify_recent(&d.target, is_dir);
            out.push(RecentItem { name, sub, path: d.target, tag, badge_col });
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
        s.zoom.clear();
        if !s.hwnd.is_null() {
            unsafe {
                KillTimer(s.hwnd, ANIM_TIMER);
                ShowWindow(s.hwnd, SW_HIDE);
            }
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
    let bh = bar_h() + dock_gap();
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
    let corner: i32 = 1; // DWMWCP_DONOTROUND
    let _ = DwmSetWindowAttribute(hw, 33, &corner as *const i32 as _, 4);
    let no_border: u32 = 0xFFFF_FFFE;
    let _ = DwmSetWindowAttribute(hw, 34, &no_border as *const u32 as _, 4);
    // Deep frosted Windows 11 DWM Acrylic veil (0 ms GPU blur)
    set_acrylic(hw, true, p.bg, if dark { 78 } else { 84 });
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
    s.zoom.clear();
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
            s.kbd_nav = false;
            s.hover = Hit::None;
            s.zoom.clear();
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
    let cw = sc(920).min(w - sc(64)).max(sc(480));
    let cx = (w - cw) / 2;

    let top_pad = sc(56).min((h / 11).max(sc(22)));

    // Wide rounded search capsule (matching reference)
    let sw = sc(620).min(cw);
    let sh = sc(48);
    let sx = (w - sw) / 2;
    let search = RECT { left: sx, top: top_pad, right: sx + sw, bottom: top_pad + sh };
    let clear = RECT { left: search.right - sc(40), top: search.top + sc(6), right: search.right - sc(6), bottom: search.bottom - sc(6) };

    // Filter tab pills under search
    let tab_y = search.bottom + sc(20);
    let tab_h = sc(34);
    let tab_w = [sc(142), sc(126), sc(110)];
    let gap = sc(10);
    let total_tw = tab_w.iter().sum::<i32>() + gap * 2;
    let mut tx = (w - total_tw) / 2;
    let tabs = [
        (Tab::All, { let r = RECT { left: tx, top: tab_y, right: tx + tab_w[0], bottom: tab_y + tab_h }; tx += tab_w[0] + gap; r }),
        (Tab::Pinned, { let r = RECT { left: tx, top: tab_y, right: tx + tab_w[1], bottom: tab_y + tab_h }; tx += tab_w[1] + gap; r }),
        (Tab::Recent, RECT { left: tx, top: tab_y, right: tx + tab_w[2], bottom: tab_y + tab_h }),
    ];

    // Compact centered floating pill footer
    let foot_h = sc(44);
    let foot_y = h - foot_h - sc(24);
    let bw = sc(38);
    let bh = sc(32);
    let bgap = sc(6);
    let sep_gap = sc(14);
    let pad_x = sc(12);
    let foot_w = 2 * pad_x + 7 * bw + 5 * bgap + sep_gap;
    let fx = (w - foot_w) / 2;
    let footer = RECT { left: fx, top: foot_y, right: fx + foot_w, bottom: foot_y + foot_h };
    let by = footer.top + (foot_h - bh) / 2;
    let right_kinds = [Hit::Explorer, Hit::RunBox, Hit::Settings, Hit::Power(0), Hit::Power(1), Hit::Power(2), Hit::Power(3)];
    let mut rx = footer.left + pad_x;
    let mut foot_btns = [(Hit::None, RECT { left: 0, top: 0, right: 0, bottom: 0 }); 7];
    for (idx, &hk) in right_kinds.iter().enumerate() {
        if idx == 3 {
            rx += sep_gap - bgap;
        }
        foot_btns[idx] = (hk, RECT { left: rx, top: by, right: rx + bw, bottom: by + bh });
        rx += bw + bgap;
    }

    // 8-column borderless app grid (52 px icons, zooming to 60 px on hover)
    let show_recent_strip = tab == Tab::All && !searching && recent_count > 0 && h >= sc(620);
    let grid_y = tab_y + tab_h + sc(28);
    let cell_h = sc(106);
    let cols = ((cw / sc(112)) as usize).clamp(4, 8);
    let cell_w = cw / cols as i32;
    let grid_x = cx + (cw - cell_w * cols as i32) / 2;

    let mut show_all_recent = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    let (rows, dots_y, recent_label_y, recent_rects) = if tab == Tab::Recent && !searching {
        let r_cols = if cw >= sc(780) { 3 } else { 2 };
        let r_gap = sc(12);
        let card_w = (cw - r_gap * (r_cols - 1)) / r_cols;
        let card_h = sc(58);
        let mut rects = Vec::new();
        for i in 0..recent_count.min(12) {
            let col = i as i32 % r_cols;
            let row = i as i32 / r_cols;
            let y = grid_y + row * (card_h + r_gap);
            if y + card_h > footer.top - sc(24) {
                break;
            }
            let x = cx + col * (card_w + r_gap);
            rects.push(RECT { left: x, top: y, right: x + card_w, bottom: y + card_h });
        }
        (0, 0, 0, rects)
    } else {
        let recent_block_h = if show_recent_strip { sc(98) } else { 0 };
        let dots_h = sc(28);
        let avail_grid = (footer.top - sc(24) - recent_block_h - dots_h - grid_y).max(cell_h);
        let rows = ((avail_grid / cell_h) as usize).clamp(1, 4);
        let dots_y = grid_y + rows as i32 * cell_h + sc(8);
        let recent_label_y = dots_y + sc(26);
        let mut rects = Vec::new();
        if show_recent_strip {
            let r_w = sc(840).min(cw);
            let r_x = (w - r_w) / 2;
            show_all_recent = RECT {
                left: r_x + r_w - sc(112),
                top: recent_label_y - sc(2),
                right: r_x + r_w,
                bottom: recent_label_y + sc(20),
            };
            let n = recent_count.min(4);
            let r_gap = sc(12);
            let card_w = (r_w - r_gap * 3) / 4;
            let card_h = sc(54);
            let ry = recent_label_y + sc(24);
            for i in 0..n {
                let x = r_x + i as i32 * (card_w + r_gap);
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
        show_all_recent,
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
    if l.show_all_recent.right > l.show_all_recent.left && inside(l.show_all_recent) {
        return Hit::ShowAllRecent;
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
                left: l.grid_x + col * l.cell_w + sc(6),
                top: l.grid_y + row * l.cell_h + sc(4),
                right: l.grid_x + (col + 1) * l.cell_w - sc(6),
                bottom: l.grid_y + (row + 1) * l.cell_h - sc(4),
            };
            if inside(r) {
                return Hit::App(start + slot);
            }
        }
        let pages = pages_count(s.filtered.len(), per_page);
        if pages > 1 {
            let pill_w = sc(20);
            let dot_w = sc(6);
            let sp = sc(8);
            let total_dw = (pages as i32 - 1) * (dot_w + sp) + pill_w;
            let mut dx = (l.w - total_dw) / 2;
            if y >= l.dots_y - sc(6) && y <= l.dots_y + sc(16) {
                for pg in 0..pages {
                    let w_pg = if pg == s.page { pill_w } else { dot_w };
                    if x >= dx - sc(3) && x < dx + w_pg + sc(3) {
                        return Hit::Page(pg);
                    }
                    dx += w_pg + sp;
                }
            }
        }
    }
    Hit::None
}

unsafe fn step_zoom(hw: HWND) {
    let still_moving = ST.with_borrow_mut(|s| {
        let hot_idx = match s.hover {
            Hit::App(i) => Some(i),
            _ => None,
        };
        let sel_idx = s.kbd_nav.then_some(s.sel);
        if let Some(i) = hot_idx {
            s.zoom.entry(i).or_insert(0.0);
        }
        if let Some(i) = sel_idx {
            s.zoom.entry(i).or_insert(0.0);
        }
        let mut moving = false;
        let mut drop_keys = Vec::new();
        for (&idx, val) in s.zoom.iter_mut() {
            let target = if hot_idx == Some(idx) || sel_idx == Some(idx) { 1.0 } else { 0.0 };
            let diff = target - *val;
            if diff.abs() < 0.02 {
                *val = target;
                if target == 0.0 {
                    drop_keys.push(idx);
                }
            } else {
                *val += diff * 0.28;
                moving = true;
            }
        }
        for k in drop_keys {
            s.zoom.remove(&k);
        }
        moving
    });
    InvalidateRect(hw, null(), 0);
    if !still_moving {
        KillTimer(hw, ANIM_TIMER);
    }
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
    let mono = wide(winrust_common::style::mono_ui_face());
    let gf = wide(winrust_common::style::icon_face());
    let mk = |f: &[u16], px: i32, wt: i32| CreateFontW(-sc(px), 0, 0, 0, wt, 0, 0, 0, 1, 0, 0, 5 /* CLEARTYPE_QUALITY */, 0, f.as_ptr());
    let f_search = mk(&ui, 15, 400);
    let f_ui = mk(&ui, 12, 400);
    let f_bold = mk(&ui, 12, 600);
    let f_sm = mk(&ui, 11, 400);
    let f_key = mk(&mono, 10, 500);
    let f_glyph = mk(&gf, 15, 400);
    let of = SelectObject(dc, f_ui);

    ST.with_borrow(|s| {
        let searching = !s.query.trim().is_empty();
        let l = compute_layout(w, h, s.tab, searching, s.recent.len());

        // 1. Search capsule with subtle rim, accent search icon, and [Alt] [Space] keycap badges
        let search_bg = mix(p.bg, p.text, 0.06);
        let search_rad = l.search.bottom - l.search.top;
        fill(dc, l.search, search_bg, search_rad);
        stroke(dc, l.search, mix(p.bg, p.text, if searching { 0.26 } else { 0.14 }), search_rad);
        SelectObject(dc, f_glyph);
        text(
            dc,
            "\u{E721}",
            RECT { left: l.search.left + sc(16), top: l.search.top, right: l.search.left + sc(42), bottom: l.search.bottom },
            mix(p.accent, p.text, 0.25),
            DT_CENTER,
        );
        SelectObject(dc, f_search);
        let q_right = if s.query.is_empty() { l.search.right - sc(98) } else { l.search.right - sc(44) };
        let q_rect = RECT { left: l.search.left + sc(46), top: l.search.top, right: q_right, bottom: l.search.bottom };
        if s.query.is_empty() {
            text(
                dc,
                t!("Поиск приложений, файлов, параметров", "Search apps, files, settings", ja: "アプリ、ファイル、設定を検索", pt: "Pesquisar apps, arquivos, configurações", zh: "搜索应用、文件、设置", es: "Buscar apps, archivos, configuración", de: "Apps, Dateien, Einstellungen suchen", fr: "Rechercher des apps, fichiers, paramètres", tr: "Uygulama, dosya, ayar ara", tw: "搜尋應用程式、檔案、設定", ko: "앱, 파일, 설정 검색"),
                q_rect,
                p.dim,
                DT_LEFT,
            );
            // Keycap hints [Alt] [Space] on the right side of the search bar
            let ky0 = (l.search.top + l.search.bottom) / 2 - sc(10);
            let ky1 = ky0 + sc(20);
            let k_space = RECT { left: l.search.right - sc(56), top: ky0, right: l.search.right - sc(14), bottom: ky1 };
            let k_alt = RECT { left: k_space.left - sc(32), top: ky0, right: k_space.left - sc(5), bottom: ky1 };
            SelectObject(dc, f_key);
            for (kr, kl) in [(k_alt, "Alt"), (k_space, "Space")] {
                fill(dc, kr, mix(p.bg, p.text, 0.08), sc(8));
                stroke(dc, kr, mix(p.bg, p.text, 0.16), sc(8));
                text(dc, kl, kr, p.dim, DT_CENTER);
            }
        } else {
            let shown = format!("{}|", s.query);
            text(dc, &shown, q_rect, p.text, DT_LEFT);
            SelectObject(dc, f_glyph);
            let clear_col = if s.hover == Hit::ClearSearch { p.text } else { p.dim };
            text(dc, "\u{E711}", l.clear, clear_col, DT_CENTER);
        }

        // 2. Filter tab pills
        let tab_names = [
            (Tab::All, t!("Все приложения", "All apps", ja: "すべてのアプリ", pt: "Todos os apps", zh: "所有应用", es: "Todas las apps", de: "Alle Apps", fr: "Toutes les apps", tr: "Tüm uygulamalar", tw: "所有應用程式", ko: "모든 앱")),
            (Tab::Pinned, t!("Закреплённые", "Pinned", ja: "ピン留め", pt: "Fixados", zh: "已固定", es: "Fijadas", de: "Angeheftet", fr: "Épinglées", tr: "Sabitlenenler", tw: "已釘選", ko: "고정됨")),
            (Tab::Recent, t!("Недавние", "Recent", ja: "最近", pt: "Recentes", zh: "最近", es: "Recientes", de: "Zuletzt", fr: "Récents", tr: "Son kullanılanlar", tw: "最近", ko: "최근 항목")),
        ];
        SelectObject(dc, f_bold);
        for (i, (tab_k, tr)) in l.tabs.iter().enumerate() {
            let active = !searching && s.tab == *tab_k;
            let hot = s.hover == Hit::Tab(*tab_k);
            let pill_rad = tr.bottom - tr.top;
            if active {
                fill(dc, *tr, mix(p.bg, p.accent, 0.28), pill_rad);
                stroke(dc, *tr, mix(p.bg, p.accent, 0.58), pill_rad);
                text(dc, tab_names[i].1, *tr, p.text, DT_CENTER);
            } else {
                fill(dc, *tr, mix(p.bg, p.text, if hot { 0.11 } else { 0.05 }), pill_rad);
                stroke(dc, *tr, mix(p.bg, p.text, if hot { 0.20 } else { 0.11 }), pill_rad);
                text(dc, tab_names[i].1, *tr, if hot { p.text } else { p.dim }, DT_CENTER);
            }
        }

        // 3. Borderless 52 px app grid with smooth hover/focus zoom (52 -> 60 px, NO background boxes!)
        let base_icon = sc(52);
        let req_icon = sc(64);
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
                    let cell = RECT {
                        left: l.grid_x + col * l.cell_w,
                        top: l.grid_y + row * l.cell_h,
                        right: l.grid_x + (col + 1) * l.cell_w,
                        bottom: l.grid_y + (row + 1) * l.cell_h,
                    };
                    let z = s.zoom.get(&idx).copied().unwrap_or(0.0);
                    let grow = (z * sc(8) as f32).round() as i32;
                    let icon_sz = base_icon + grow;
                    let lift = (z * sc(2) as f32).round() as i32;
                    let cx_i = (cell.left + cell.right) / 2;
                    let cy_i = cell.top + sc(10) + base_icon / 2 - lift;
                    let ix = cx_i - icon_sz / 2;
                    let iy = cy_i - icon_sz / 2;

                    // Subtle keyboard-focus halo around the icon only when navigating with arrow keys
                    if s.kbd_nav && idx == s.sel {
                        let ring = RECT { left: ix - sc(5), top: iy - sc(5), right: ix + icon_sz + sc(5), bottom: iy + icon_sz + sc(5) };
                        fill(dc, ring, mix(p.bg, p.accent, 0.18), sc(24));
                        stroke(dc, ring, mix(p.bg, p.accent, 0.55), sc(24));
                    }

                    if let Some(&ic) = s.icons.get(&app.path) {
                        if !ic.is_null() {
                            DrawIconEx(dc, ix, iy, ic, icon_sz, icon_sz, 0, null_mut(), DI_NORMAL);
                        } else {
                            draw_app_placeholder(dc, ix, iy, icon_sz, &app.name, p.bg, p.accent, p.text, f_bold);
                        }
                    } else {
                        draw_app_placeholder(dc, ix, iy, icon_sz, &app.name, p.bg, p.accent, p.text, f_bold);
                        enqueue_full_icon(app.path.clone(), req_icon);
                    }

                    // Tiny pin pip at top-right of icon when pinned
                    if fly::start_pinned(&app.path_str) {
                        fill(
                            dc,
                            RECT { left: ix + icon_sz - sc(4), top: iy - sc(2), right: ix + icon_sz + sc(2), bottom: iy + sc(4) },
                            p.accent,
                            sc(6),
                        );
                    }

                    // Crisp single-line app name centered under the floating icon
                    SelectObject(dc, f_ui);
                    let lbl_col = if z > 0.25 { p.text } else { mix(p.dim, p.text, 0.65) };
                    let tr = RECT {
                        left: cell.left + sc(6),
                        top: cell.top + sc(10) + base_icon + sc(10),
                        right: cell.right - sc(6),
                        bottom: cell.bottom - sc(4),
                    };
                    text(dc, &app.name, tr, lbl_col, DT_CENTER);
                }

                // Elongated accent active page pill + subtle circular dots (matching reference)
                let pages = pages_count(s.filtered.len(), per_page);
                if pages > 1 {
                    let pill_w = sc(20);
                    let dot_w = sc(6);
                    let dot_h = sc(6);
                    let sp = sc(8);
                    let total_dw = (pages as i32 - 1) * (dot_w + sp) + pill_w;
                    let mut dx = (w - total_dw) / 2;
                    let dy = l.dots_y + sc(4);
                    for pg in 0..pages {
                        let active = pg == s.page;
                        let w_pg = if active { pill_w } else { dot_w };
                        let col = if active {
                            p.accent
                        } else if s.hover == Hit::Page(pg) {
                            mix(p.bg, p.text, 0.65)
                        } else {
                            mix(p.bg, p.text, 0.24)
                        };
                        fill(dc, RECT { left: dx, top: dy, right: dx + w_pg, bottom: dy + dot_h }, col, dot_h);
                        dx += w_pg + sp;
                    }
                }
            }
        }

        // 4. Recent files cards (header "Недавние" + "Показать все ›", 4 sleek glass cards)
        if !l.recent_rects.is_empty() {
            if l.recent_label_y > 0 {
                SelectObject(dc, f_bold);
                text(
                    dc,
                    t!("Недавние", "Recent", ja: "最近", pt: "Recentes", zh: "最近", es: "Recientes", de: "Zuletzt", fr: "Récents", tr: "Son kullanılanlar", tw: "最近", ko: "최근 항목"),
                    RECT { left: l.recent_rects[0].left + sc(2), top: l.recent_label_y, right: l.show_all_recent.left, bottom: l.recent_label_y + sc(18) },
                    mix(p.dim, p.text, 0.65),
                    DT_LEFT,
                );
                SelectObject(dc, f_sm);
                let sa_col = if s.hover == Hit::ShowAllRecent { p.text } else { p.dim };
                text(
                    dc,
                    t!("Показать все ›", "Show all ›", ja: "すべて表示 ›", pt: "Mostrar tudo ›", zh: "显示全部 ›", es: "Mostrar todo ›", de: "Alle anzeigen ›", fr: "Tout afficher ›", tr: "Tümünü göster ›", tw: "顯示全部 ›", ko: "모두 보기 ›"),
                    l.show_all_recent,
                    sa_col,
                    DT_RIGHT,
                );
            }
            for (i, &rc) in l.recent_rects.iter().enumerate() {
                let Some(item) = s.recent.get(i) else { break };
                let hot = s.hover == Hit::Recent(i);
                fill(dc, rc, mix(p.bg, p.text, if hot { 0.11 } else { 0.05 }), sc(22));
                stroke(dc, rc, mix(p.bg, p.text, if hot { 0.22 } else { 0.11 }), sc(22));

                let badge = RECT { left: rc.left + sc(10), top: rc.top + sc(11), right: rc.left + sc(42), bottom: rc.bottom - sc(11) };
                fill(dc, badge, mix(p.bg, item.badge_col, 0.22), sc(14));
                SelectObject(dc, f_key);
                text(dc, item.tag, badge, item.badge_col, DT_CENTER);

                let tx = badge.right + sc(10);
                let mid = (rc.top + rc.bottom) / 2;
                SelectObject(dc, f_bold);
                text(dc, &item.name, RECT { left: tx, top: rc.top + sc(8), right: rc.right - sc(10), bottom: mid + sc(1) }, p.text, DT_LEFT);
                SelectObject(dc, f_sm);
                text(dc, &item.sub, RECT { left: tx, top: mid, right: rc.right - sc(10), bottom: rc.bottom - sc(7) }, p.dim, DT_LEFT);
            }
        } else if s.tab == Tab::Recent && !searching {
            SelectObject(dc, f_search);
            text(
                dc,
                t!("Недавних файлов пока нет", "No recent files yet", ja: "最近のファイルはありません", pt: "Nenhum arquivo recente", zh: "暂无最近文件", es: "Sin archivos recientes", de: "Noch keine aktuellen Dateien", fr: "Aucun fichier récent", tr: "Henüz son dosya yok", tw: "尚無最近檔案", ko: "최근 파일 없음"),
                RECT { left: l.search.left, top: l.grid_y + sc(40), right: l.search.right, bottom: l.grid_y + sc(80) },
                p.dim,
                DT_CENTER,
            );
        }

        // 5. Compact centered floating pill footer (utility buttons | 1 px divider | power buttons)
        let foot_rad = l.footer.bottom - l.footer.top;
        fill(dc, l.footer, mix(p.bg, p.text, 0.05), foot_rad);
        stroke(dc, l.footer, mix(p.bg, p.text, 0.12), foot_rad);

        let sep_x = (l.foot_btns[2].1.right + l.foot_btns[3].1.left) / 2;
        fill(
            dc,
            RECT { left: sep_x, top: l.footer.top + sc(11), right: sep_x + 1, bottom: l.footer.bottom - sc(11) },
            mix(p.bg, p.text, 0.14),
            0,
        );

        let glyphs = ["\u{E8B7}", "\u{E756}", "\u{E713}", "\u{E72E}", "\u{E708}", "\u{E777}", "\u{E7E8}"];
        SelectObject(dc, f_glyph);
        for (idx, &(hk, br)) in l.foot_btns.iter().enumerate() {
            let armed = matches!(hk, Hit::Power(k) if k >= 2 && s.confirm_power == k as i32);
            let hot = s.hover == hk;
            if armed || hot {
                let c = if armed { mix(p.bg, BAD, 0.35) } else { mix(p.bg, p.text, 0.12) };
                fill(dc, br, c, sc(16));
                if armed {
                    stroke(dc, br, BAD, sc(16));
                }
            }
            let fg = if armed { 0x00FF_FFFF } else if hot { p.text } else { p.dim };
            text(dc, glyphs[idx], br, fg, DT_CENTER);
        }
    });

    SelectObject(dc, of);
    for f in [f_search, f_ui, f_bold, f_sm, f_key, f_glyph] {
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

unsafe fn draw_app_placeholder(dc: HDC, x: i32, y: i32, sz: i32, name: &str, bg: u32, accent: u32, fg: u32, f: HFONT) {
    let r = RECT { left: x, top: y, right: x + sz, bottom: y + sz };
    let rad = (sz / 2).max(sc(20));
    fill(dc, r, mix(bg, accent, 0.28), rad);
    stroke(dc, r, mix(bg, accent, 0.50), rad);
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
        Hit::ShowAllRecent => {
            ST.with_borrow_mut(|s| {
                s.tab = Tab::Recent;
                s.confirm_power = -1;
            });
            InvalidateRect(hw, null(), 0);
        }
        Hit::Page(pg) => {
            ST.with_borrow_mut(|s| {
                s.page = pg;
                s.zoom.clear();
            });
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
        WM_TIMER if wp == ANIM_TIMER => {
            step_zoom(hw);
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
            let (changed, animate) = ST.with_borrow_mut(|s| {
                let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
                let h = hit_test(&l, s, x, y);
                if h != s.hover {
                    let was_app = matches!(s.hover, Hit::App(_));
                    let is_app = matches!(h, Hit::App(_));
                    s.hover = h;
                    if is_app {
                        s.kbd_nav = false;
                    }
                    (true, was_app || is_app)
                } else {
                    (false, false)
                }
            });
            if animate {
                SetTimer(hw, ANIM_TIMER, 16, None);
            }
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
                    s.zoom.clear();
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
                        s.kbd_nav = true;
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
                    SetTimer(hw, ANIM_TIMER, 16, None);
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
        assert!(l.cols == 8 && l.rows >= 3, "cols={} rows={}", l.cols, l.rows);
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
