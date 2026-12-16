//! Instant fullscreen Start launcher (Launchpad style) on native Windows 11 GPU DWM Acrylic.
//! Opt-in via `Opt::FullStart` ("Полноэкранное меню Пуск").
//!
//! Visual design & performance:
//!   - Borderless 52 px app icons in an 8-column grid, fetched at 128 px via `IShellItemImageFactory`,
//!     stripped of Windows' 1 px legacy thumbnail frame, auto-cropped, and drawn via GDI+
//!     `InterpolationModeHighQualityBicubic` with sub-pixel `f32` coordinates (52 -> 62 px hover zoom).
//!   - Dirty-rect (`ps.rcPaint`) rendering onto a reusable surface (freed on hide -> 0 MB idle RAM):
//!     hover animations only unmix & blit the ~128x128 tile rect (< 0.3 ms/frame -> locked 60 FPS).
//!   - Rounded search capsule with `[Alt] [Space]` keycap hints, pastel-accent tab pills, elongated
//!     active page dot, Recent files strip with `Показать все ›`, and a compact centered footer capsule.
use super::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Condvar, OnceLock};
use windows_sys::Win32::Graphics::GdiPlus::{
    GdipCreateBitmapFromScan0, GdipCreateFromHDC, GdipDeleteGraphics, GdipDisposeImage,
    GdipDrawImageRect, GdipSetInterpolationMode, GdipSetPixelOffsetMode, GdipSetSmoothingMode,
    GpBitmap, GpGraphics, GpImage, InterpolationModeHighQualityBicubic, PixelOffsetModeHalf,
    SmoothingModeAntiAlias,
};

const WM_FS_ICON: u32 = WM_APP + 31;
const WM_FS_RECENT: u32 = WM_APP + 32;
const ANIM_TIMER: usize = 9;
const PIXEL_FORMAT_32BPP_PARGB: i32 = 0x000E_200B;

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
    OpenRsSearch,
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
    rs_keycaps: RECT,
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

/// Raw top-down 32-bit premultiplied BGRA bitmap loaded on the background worker thread.
struct RawIcon {
    w: i32,
    h: i32,
    pixels: Box<[u32]>,
}

/// UI-thread GDI+ bitmap wrapping owned `pixels` (disposed before `pixels` drops).
struct CachedIcon {
    gp: *mut GpBitmap,
    _pixels: Box<[u32]>,
}

impl Drop for CachedIcon {
    fn drop(&mut self) {
        if !self.gp.is_null() {
            unsafe { GdipDisposeImage(self.gp as *mut GpImage) };
            self.gp = null_mut();
        }
    }
}

/// Reusable off-screen DIB surface so partial `ps.rcPaint` repaints do zero allocations and
/// only unmix the dirty rectangle (~15k pixels instead of 2M pixels on 1080p).
struct Canvas {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    w: i32,
    h: i32,
}

impl Default for Canvas {
    fn default() -> Self {
        Self { dc: null_mut(), bmp: null_mut(), old: null_mut(), bits: null_mut(), w: 0, h: 0 }
    }
}

impl Canvas {
    unsafe fn ensure(&mut self, wdc: HDC, w: i32, h: i32) {
        let (w, h) = (w.max(1), h.max(1));
        if !self.dc.is_null() && self.w == w && self.h == h {
            return;
        }
        self.free();
        let dc = CreateCompatibleDC(wdc);
        let (bmp, bits) = back_buffer(wdc, w, h, true);
        let old = SelectObject(dc, bmp);
        self.dc = dc;
        self.bmp = bmp;
        self.old = old;
        self.bits = bits;
        self.w = w;
        self.h = h;
    }

    unsafe fn free(&mut self) {
        if !self.dc.is_null() {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
            self.dc = null_mut();
            self.bmp = null_mut();
            self.old = null_mut();
            self.bits = null_mut();
            self.w = 0;
            self.h = 0;
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe { self.free() };
    }
}

static RECENT_CACHE: Mutex<Vec<RecentItem>> = Mutex::new(Vec::new());
static RECENT_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RECENT_LOADING: AtomicBool = AtomicBool::new(false);
static FULL_HW: AtomicIsize = AtomicIsize::new(0);
static FULL_OPEN: AtomicBool = AtomicBool::new(false);
static OPENED_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MENU_OPEN: AtomicBool = AtomicBool::new(false);

struct FullIconQueue {
    fifo: VecDeque<(Vec<u16>, i32)>,
    queued: HashSet<Vec<u16>>,
}

static FULL_ICON_WORK: OnceLock<(Mutex<FullIconQueue>, Condvar)> = OnceLock::new();
static FULL_ICON_DONE: Mutex<Vec<(Vec<u16>, Option<RawIcon>)>> = Mutex::new(Vec::new());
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
    anim_ms: u64,
    confirm_power: i32,
    apps: Vec<FullApp>,
    filtered: Vec<usize>,
    recent: Vec<RecentItem>,
    hidden: HashSet<String>,
    icons: HashMap<Vec<u16>, (Option<CachedIcon>, u64)>,
    icon_tick: u64,
    canvas: Canvas,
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
            anim_ms: 0,
            confirm_power: -1,
            apps: Vec::new(),
            filtered: Vec::new(),
            recent: Vec::new(),
            hidden: HashSet::new(),
            icons: HashMap::new(),
            icon_tick: 0,
            canvas: Canvas::default(),
            backdrop_key: 0,
        }
    }
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

/// Detects and strips the thin gray 1 px thumbnail box that Windows' `IShellItemImageFactory`
/// draws around legacy 32x32/48x48 icons when requested at 64-128 px, then tightly crops excessive
/// transparent padding around smaller icons so every tile fills its 52 px slot cleanly.
fn strip_shell_frame_and_crop(px: &mut Vec<u32>, w: &mut i32, h: &mut i32) {
    let (wi, hi) = (*w as usize, *h as usize);
    if wi < 16 || hi < 16 || px.len() != wi * hi {
        return;
    }
    let alpha = |p: u32| (p >> 24) & 255;

    // 1. Detect an isolated outer shell frame: outer 2 px border has visible pixels on all 4 edges,
    //    separated from the real icon inside by an almost-empty transparent moat at inset `m` (2..=8).
    let mut edge_hits = [0usize; 4];
    for x in 0..wi {
        if alpha(px[x]) >= 8 || alpha(px[wi + x]) >= 8 { edge_hits[0] += 1; }
        if alpha(px[(hi - 1) * wi + x]) >= 8 || alpha(px[(hi - 2) * wi + x]) >= 8 { edge_hits[1] += 1; }
    }
    for y in 0..hi {
        if alpha(px[y * wi]) >= 8 || alpha(px[y * wi + 1]) >= 8 { edge_hits[2] += 1; }
        if alpha(px[y * wi + wi - 1]) >= 8 || alpha(px[y * wi + wi - 2]) >= 8 { edge_hits[3] += 1; }
    }
    let has_outer_edges = edge_hits[0] > wi / 2 && edge_hits[1] > wi / 2 && edge_hits[2] > hi / 2 && edge_hits[3] > hi / 2;

    if has_outer_edges {
        let mut moat_inset = None;
        for m in 2..=8usize.min(wi / 6).min(hi / 6) {
            let mut moat_solid = 0usize;
            let mut moat_total = 0usize;
            for x in m..(wi - m) {
                moat_total += 2;
                if alpha(px[m * wi + x]) >= 10 { moat_solid += 1; }
                if alpha(px[(hi - 1 - m) * wi + x]) >= 10 { moat_solid += 1; }
            }
            for y in (m + 1)..(hi - 1 - m) {
                moat_total += 2;
                if alpha(px[y * wi + m]) >= 10 { moat_solid += 1; }
                if alpha(px[y * wi + (wi - 1 - m)]) >= 10 { moat_solid += 1; }
            }
            if moat_total > 0 && moat_solid * 20 <= moat_total {
                moat_inset = Some(m);
                break;
            }
        }
        if let Some(m) = moat_inset {
            for y in 0..hi {
                for x in 0..wi {
                    if x < m || x >= wi - m || y < m || y >= hi - m {
                        px[y * wi + x] = 0;
                    }
                }
            }
        }
    }

    // 2. Tight square crop if the real icon occupies < 82% of the canvas (e.g. 48 px inside 128 px).
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (wi, hi, 0usize, 0usize);
    for y in 0..hi {
        let row = y * wi;
        for x in 0..wi {
            if alpha(px[row + x]) >= 10 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if max_x < min_x || max_y < min_y {
        return;
    }
    let bw = max_x - min_x + 1;
    let bh = max_y - min_y + 1;
    let bmax = bw.max(bh);
    let canvas_max = wi.max(hi);
    if bmax >= canvas_max * 82 / 100 || bmax < 8 {
        return;
    }

    // Center the cropped icon in a clean square with a subtle 4% margin so edges don't clip on bicubic resample.
    let pad = (bmax / 24).max(1);
    let side = bmax + pad * 2;
    let ox = (side - bw) / 2;
    let oy = (side - bh) / 2;
    let mut cropped = vec![0u32; side * side];
    for y in 0..bh {
        let src_row = (min_y + y) * wi + min_x;
        let dst_row = (oy + y) * side + ox;
        cropped[dst_row..dst_row + bw].copy_from_slice(&px[src_row..src_row + bw]);
    }
    *px = cropped;
    *w = side as i32;
    *h = side as i32;
}

/// Extracts top-down 32-bit premultiplied BGRA pixels from an HBITMAP, fixing legacy 0-alpha icons
/// and running `strip_shell_frame_and_crop`.
unsafe fn hbitmap_to_raw_icon(hbm: HBITMAP) -> Option<RawIcon> {
    if hbm.is_null() {
        return None;
    }
    let mut bm: BITMAP = zeroed();
    if GetObjectW(hbm as _, size_of::<BITMAP>() as i32, &mut bm as *mut _ as _) == 0 {
        return None;
    }
    let (mut w, mut h) = (bm.bmWidth, bm.bmHeight.abs());
    if w <= 0 || h <= 0 || w > 512 || h > 512 {
        return None;
    }
    let mut bmi: BITMAPINFO = zeroed();
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biHeight = -h; // top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let mut px = vec![0u32; (w * h) as usize];
    let dc = CreateCompatibleDC(null_mut());
    let ok = GetDIBits(dc, hbm, 0, h as u32, px.as_mut_ptr() as _, &mut bmi, DIB_RGB_COLORS);
    DeleteDC(dc);
    if ok == 0 {
        return None;
    }

    // Legacy 24-bit icons sometimes come back with alpha=0 on every pixel; restore opaque alpha on non-black pixels.
    let any_alpha = px.iter().any(|&p| (p >> 24) != 0);
    if !any_alpha {
        for p in &mut px {
            if (*p & 0x00FF_FFFF) != 0 {
                *p |= 0xFF00_0000;
            }
        }
    } else {
        // Ensure valid premultiplication (R,G,B <= A) so GDI+ PARGB never produces dark halos.
        let needs_premul = px.iter().any(|&p| {
            let a = p >> 24;
            ((p >> 16) & 255) > a || ((p >> 8) & 255) > a || (p & 255) > a
        });
        if needs_premul {
            for p in &mut px {
                let a = *p >> 24;
                if a == 0 {
                    *p = 0;
                } else if a < 255 {
                    let r = (((*p >> 16) & 255) * a + 127) / 255;
                    let g = (((*p >> 8) & 255) * a + 127) / 255;
                    let b = ((*p & 255) * a + 127) / 255;
                    *p = (a << 24) | (r << 16) | (g << 8) | b;
                }
            }
        }
    }

    strip_shell_frame_and_crop(&mut px, &mut w, &mut h);
    Some(RawIcon { w, h, pixels: px.into_boxed_slice() })
}

/// Fetches a crisp 128 px icon bitmap on the worker thread (preferring `IShellItemImageFactory`,
/// falling back to `HICON` rasterized into a clean 32-bit DIB).
unsafe fn load_crisp_icon(lnk: &[u16], req_px: i32) -> Option<RawIcon> {
    use windows::Win32::{
        Foundation::SIZE as WSIZE,
        UI::Shell::{IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY},
    };
    let resolved = resolve_cmd(&wstr_of(lnk));
    if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide(&resolved).as_ptr()), None) {
        if let Ok(f) = item.cast::<IShellItemImageFactory>() {
            if let Ok(bmp) = f.GetImage(WSIZE { cx: req_px, cy: req_px }, SIIGBF_ICONONLY) {
                let hbm = bmp.0 as HBITMAP;
                let res = hbitmap_to_raw_icon(hbm);
                DeleteObject(hbm as _);
                if res.is_some() {
                    return res;
                }
            }
        }
    }

    // Fallback: extract large HICON and render into a clean 32-bit DIB
    let target = lnk_target(lnk);
    let mut ic: HICON = null_mut();
    if !target.is_empty() {
        ExtractIconExW(wide(&target).as_ptr(), 0, &mut ic, null_mut(), 1);
    }
    if ic.is_null() {
        let mut sfi: SHFILEINFOW = zeroed();
        SHGetFileInfoW(lnk.as_ptr(), 0, &mut sfi, size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_LARGEICON);
        ic = sfi.hIcon;
    }
    if ic.is_null() {
        return None;
    }
    let sz = 48;
    let scr = GetDC(null_mut());
    let dc = CreateCompatibleDC(scr);
    let (bmp, bits) = back_buffer(scr, sz, sz, true);
    let old = SelectObject(dc, bmp);
    if !bits.is_null() {
        std::ptr::write_bytes(bits, 0, (sz * sz) as usize);
    }
    DrawIconEx(dc, 0, 0, ic, sz, sz, 0, null_mut(), DI_NORMAL);
    GdiFlush();
    let res = hbitmap_to_raw_icon(bmp);
    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
    ReleaseDC(null_mut(), scr);
    DestroyIcon(ic);
    res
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
                let raw = load_crisp_icon(&item.0, item.1);
                FULL_ICON_DONE.lock().unwrap().push((item.0, raw));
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
        s.anim_ms = 0;
        unsafe { s.canvas.free() }; // release 8 MB off-screen DIB immediately on hide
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

fn hidden_apps_file() -> PathBuf {
    appdata_file("topbar-hidden-apps.txt")
}

fn load_hidden_apps() -> HashSet<String> {
    std::fs::read_to_string(hidden_apps_file())
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect()
}

fn save_hidden_apps(hidden: &HashSet<String>) {
    let mut lines: Vec<&str> = hidden.iter().map(String::as_str).collect();
    lines.sort_unstable();
    let _ = std::fs::write(hidden_apps_file(), lines.join("\n"));
}

fn is_wsl_app(name: &str, path_str: &str) -> bool {
    let nl = name.to_lowercase();
    let pl = path_str.to_lowercase();
    nl.ends_with("(ubuntu)")
        || nl.ends_with("(debian)")
        || nl.ends_with("(kali)")
        || nl.ends_with("(arch)")
        || nl.ends_with("(fedora)")
        || nl.ends_with("(wsl)")
        || nl.contains("(ubuntu")
        || pl.contains("\\wslg\\")
        || pl.contains("\\ubuntu\\")
}

fn filter_app_indices(
    apps: &[FullApp],
    hidden: &HashSet<String>,
    tab: Tab,
    query: &str,
    hide_wsl: bool,
    dedupe: bool,
) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    let mut scored: Vec<(u8, bool, usize)> = Vec::new();
    for (i, a) in apps.iter().enumerate() {
        if hidden.contains(&a.path_str.to_lowercase()) {
            continue;
        }
        if hide_wsl && is_wsl_app(&a.name, &a.path_str) {
            continue;
        }
        let pinned = fly::start_pinned(&a.path_str);
        if tab == Tab::Pinned && q.is_empty() && !pinned {
            continue;
        }
        if let Some(sc_rank) = match_score(a, &q) {
            scored.push((sc_rank, !pinned, i));
        }
    }
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(apps[a.2].lower.cmp(&apps[b.2].lower)));
    if !dedupe {
        return scored.into_iter().map(|x| x.2).collect();
    }
    let mut seen_names = HashSet::new();
    let mut out = Vec::with_capacity(scored.len());
    for (_, _, idx) in scored {
        if seen_names.insert(apps[idx].lower.clone()) {
            out.push(idx);
        }
    }
    out
}

fn refilter(s: &mut State) {
    s.filtered = filter_app_indices(
        &s.apps,
        &s.hidden,
        s.tab,
        &s.query,
        opt(Opt::HideWslApps) != 0,
        opt(Opt::DedupeApps) != 0,
    );
    s.page = 0;
    s.sel = 0;
    s.zoom.clear();
}

unsafe fn drain_full_icons() {
    FULL_ICON_POSTED.store(false, Relaxed);
    let ready: Vec<(Vec<u16>, Option<RawIcon>)> = FULL_ICON_DONE.lock().unwrap().drain(..).collect();
    if ready.is_empty() {
        return;
    }
    ST.with_borrow_mut(|s| {
        for (path, raw) in ready {
            s.icon_tick = s.icon_tick.wrapping_add(1);
            let stamp = s.icon_tick;
            let cached = raw.and_then(|r| {
                let mut gp: *mut GpBitmap = null_mut();
                let st = GdipCreateBitmapFromScan0(
                    r.w,
                    r.h,
                    r.w * 4,
                    PIXEL_FORMAT_32BPP_PARGB,
                    r.pixels.as_ptr() as *const u8,
                    &mut gp,
                );
                if st == 0 && !gp.is_null() {
                    Some(CachedIcon { gp, _pixels: r.pixels })
                } else {
                    None
                }
            });
            s.icons.insert(path, (cached, stamp));
        }
        const MAX_ICON_CACHE: usize = 64;
        if s.icons.len() > MAX_ICON_CACHE {
            let mut cr: RECT = zeroed();
            if !s.hwnd.is_null() {
                GetClientRect(s.hwnd, &mut cr);
            }
            let per_page = if cr.right > 0 && cr.bottom > 0 {
                let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
                (l.cols * l.rows).max(1)
            } else {
                24
            };
            let start = s.page * per_page;
            let end = (start + per_page).min(s.filtered.len());
            let mut visible = HashSet::with_capacity(per_page);
            for &idx in &s.filtered[start..end] {
                if let Some(a) = s.apps.get(idx) {
                    visible.insert(a.path.clone());
                }
            }
            while s.icons.len() > MAX_ICON_CACHE {
                let victim = s
                    .icons
                    .iter()
                    .filter(|(k, _)| !visible.contains(*k))
                    .min_by_key(|(_, (_, stamp))| *stamp)
                    .map(|(k, _)| k.clone());
                match victim {
                    Some(k) => { s.icons.remove(&k); }
                    None => break,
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
        let hidden = load_hidden_apps();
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
            s.anim_ms = 0;
            s.confirm_power = -1;
            s.apps = apps;
            s.recent = recent;
            s.hidden = hidden;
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
    let cw = sc(1320).min(w - sc(64)).max(sc(560));
    let cx = (w - cw) / 2;

    let top_pad = sc(52).min((h / 14).max(sc(20)));

    // Wide rounded search capsule (~1.4x larger)
    let sw = sc(860).min(cw);
    let sh = sc(64);
    let sx = (w - sw) / 2;
    let search = RECT { left: sx, top: top_pad, right: sx + sw, bottom: top_pad + sh };
    let clear = RECT { left: search.right - sc(54), top: search.top + sc(8), right: search.right - sc(8), bottom: search.bottom - sc(8) };
    let ky0 = (search.top + search.bottom) / 2 - sc(14);
    let rs_keycaps = RECT { left: search.right - sc(135), top: ky0 - sc(2), right: search.right - sc(16), bottom: ky0 + sc(30) };

    // Filter tab pills under search
    let tab_y = search.bottom + sc(24);
    let tab_h = sc(46);
    let tab_w = [sc(204), sc(180), sc(156)];
    let gap = sc(14);
    let total_tw = tab_w.iter().sum::<i32>() + gap * 2;
    let mut tx = (w - total_tw) / 2;
    let tabs = [
        (Tab::All, { let r = RECT { left: tx, top: tab_y, right: tx + tab_w[0], bottom: tab_y + tab_h }; tx += tab_w[0] + gap; r }),
        (Tab::Pinned, { let r = RECT { left: tx, top: tab_y, right: tx + tab_w[1], bottom: tab_y + tab_h }; tx += tab_w[1] + gap; r }),
        (Tab::Recent, RECT { left: tx, top: tab_y, right: tx + tab_w[2], bottom: tab_y + tab_h }),
    ];

    // Compact centered floating pill footer (~1.4x larger)
    let foot_h = sc(60);
    let foot_y = h - foot_h - sc(26);
    let bw = sc(52);
    let bh = sc(44);
    let bgap = sc(8);
    let sep_gap = sc(20);
    let pad_x = sc(16);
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

    // 8-column borderless app grid (78 px icons, zooming smoothly to 92 px on hover)
    let show_recent_strip = tab == Tab::All && !searching && recent_count > 0 && h >= sc(680);
    let grid_y = tab_y + tab_h + sc(32);
    let cell_h = sc(154);
    let cols = ((cw / sc(160)) as usize).clamp(4, 8);
    let cell_w = cw / cols as i32;
    let grid_x = cx + (cw - cell_w * cols as i32) / 2;

    let mut show_all_recent = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    let (rows, dots_y, recent_label_y, recent_rects) = if tab == Tab::Recent && !searching {
        let r_cols = if cw >= sc(980) { 3 } else { 2 };
        let r_gap = sc(16);
        let card_w = (cw - r_gap * (r_cols - 1)) / r_cols;
        let card_h = sc(80);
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
        let recent_block_h = if show_recent_strip { sc(126) } else { 0 };
        let dots_h = sc(34);
        let avail_grid = (footer.top - sc(24) - recent_block_h - dots_h - grid_y).max(cell_h);
        let rows = ((avail_grid / cell_h) as usize).clamp(1, 3);
        let dots_y = grid_y + rows as i32 * cell_h + sc(10);
        let recent_label_y = dots_y + sc(34);
        let mut rects = Vec::new();
        if show_recent_strip {
            let r_w = sc(1220).min(cw);
            let r_x = (w - r_w) / 2;
            show_all_recent = RECT {
                left: r_x + r_w - sc(160),
                top: recent_label_y - sc(2),
                right: r_x + r_w,
                bottom: recent_label_y + sc(26),
            };
            let n = recent_count.min(4);
            let r_gap = sc(16);
            let card_w = (r_w - r_gap * 3) / 4;
            let card_h = sc(76);
            let ry = recent_label_y + sc(32);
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
        rs_keycaps,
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

fn rects_intersect(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn app_cell_dirty_rect(l: &Layout, page: usize, idx: usize) -> Option<RECT> {
    let per_page = l.cols * l.rows;
    if per_page == 0 {
        return None;
    }
    let start = page * per_page;
    if idx < start || idx >= start + per_page {
        return None;
    }
    let slot = idx - start;
    let col = (slot % l.cols) as i32;
    let row = (slot / l.cols) as i32;
    let pad = sc(18);
    Some(RECT {
        left: l.grid_x + col * l.cell_w - pad,
        top: l.grid_y + row * l.cell_h - pad,
        right: l.grid_x + (col + 1) * l.cell_w + pad,
        bottom: l.grid_y + (row + 1) * l.cell_h + pad,
    })
}

fn hit_rect(l: &Layout, page: usize, hit: Hit) -> Option<RECT> {
    let pad = sc(4);
    let expand = |r: RECT| RECT { left: r.left - pad, top: r.top - pad, right: r.right + pad, bottom: r.bottom + pad };
    match hit {
        Hit::None => None,
        Hit::Search | Hit::ClearSearch | Hit::OpenRsSearch => Some(expand(l.search)),
        Hit::Tab(t) => l.tabs.iter().find(|(k, _)| *k == t).map(|(_, r)| expand(*r)),
        Hit::App(i) => app_cell_dirty_rect(l, page, i),
        Hit::Page(_) => Some(RECT { left: l.grid_x, top: l.dots_y - sc(8), right: l.grid_x + l.cols as i32 * l.cell_w, bottom: l.dots_y + sc(24) }),
        Hit::ShowAllRecent => Some(expand(l.show_all_recent)),
        Hit::Recent(i) => l.recent_rects.get(i).map(|&r| expand(r)),
        Hit::Explorer | Hit::RunBox | Hit::Settings | Hit::Power(_) => Some(expand(l.footer)),
    }
}

fn hit_test(l: &Layout, s: &State, x: i32, y: i32) -> Hit {
    let inside = |r: RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
    if !s.query.is_empty() && inside(l.clear) {
        return Hit::ClearSearch;
    }
    if s.query.is_empty() && inside(l.rs_keycaps) {
        return Hit::OpenRsSearch;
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
            let pill_w = sc(30);
            let dot_w = sc(9);
            let sp = sc(12);
            let total_dw = (pages as i32 - 1) * (dot_w + sp) + pill_w;
            let mut dx = (l.w - total_dw) / 2;
            if y >= l.dots_y - sc(8) && y <= l.dots_y + sc(22) {
                for pg in 0..pages {
                    let w_pg = if pg == s.page { pill_w } else { dot_w };
                    if x >= dx - sc(4) && x < dx + w_pg + sc(4) {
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
    let mut cr: RECT = zeroed();
    GetClientRect(hw, &mut cr);
    let now = now_ms();
    let (still_moving, dirty_rects) = ST.with_borrow_mut(|s| {
        let dt = if s.anim_ms == 0 {
            0.016
        } else {
            (now.saturating_sub(s.anim_ms) as f32 / 1000.0).clamp(0.004, 0.05)
        };
        s.anim_ms = now;
        // Snappy exponential ease-out (~100 ms settle time, frame-rate independent)
        let k = 1.0 - (-26.0 * dt).exp();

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

        let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
        let mut moving = false;
        let mut drop_keys = Vec::new();
        let mut dirty = Vec::new();
        for (&idx, val) in s.zoom.iter_mut() {
            let target = if hot_idx == Some(idx) || sel_idx == Some(idx) { 1.0 } else { 0.0 };
            let diff = target - *val;
            if diff.abs() < 0.015 {
                if (*val - target).abs() > 0.0001 {
                    *val = target;
                    if let Some(r) = app_cell_dirty_rect(&l, s.page, idx) {
                        dirty.push(r);
                    }
                }
                if target == 0.0 {
                    drop_keys.push(idx);
                }
            } else {
                *val += diff * k;
                moving = true;
                if let Some(r) = app_cell_dirty_rect(&l, s.page, idx) {
                    dirty.push(r);
                }
            }
        }
        for k in drop_keys {
            s.zoom.remove(&k);
        }
        if !moving {
            s.anim_ms = 0;
        }
        (moving, dirty)
    });
    for r in dirty_rects {
        InvalidateRect(hw, &r, 0);
    }
    if !still_moving {
        KillTimer(hw, ANIM_TIMER);
    }
}

unsafe fn draw_gp_icon(g: *mut GpGraphics, gp: *mut GpBitmap, x: f32, y: f32, sz: f32) {
    if !g.is_null() && !gp.is_null() {
        GdipDrawImageRect(g, gp as *mut GpImage, x, y, sz, sz);
    }
}

unsafe fn paint(hw: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let wdc = BeginPaint(hw, &mut ps);
    let mut cr: RECT = zeroed();
    GetClientRect(hw, &mut cr);
    let (w, h) = (cr.right.max(1), cr.bottom.max(1));

    // Clamp dirty paint rect to client area; when hovering a tile this is only ~128x128 px!
    let pr = RECT {
        left: ps.rcPaint.left.clamp(0, w),
        top: ps.rcPaint.top.clamp(0, h),
        right: ps.rcPaint.right.clamp(0, w),
        bottom: ps.rcPaint.bottom.clamp(0, h),
    };
    let (pw, ph) = (pr.right - pr.left, pr.bottom - pr.top);
    if pw <= 0 || ph <= 0 {
        EndPaint(hw, &ps);
        return;
    }

    let (dc, bits) = ST.with_borrow_mut(|s| {
        s.canvas.ensure(wdc, w, h);
        (s.canvas.dc, s.canvas.bits)
    });

    let p = pal();
    let saved = SaveDC(dc);
    IntersectClipRect(dc, pr.left, pr.top, pr.right, pr.bottom);
    fill(dc, pr, p.bg, 0);

    // Record flat bg pixel value (0x00RRGGBB in DIB memory layout = COLORREF byte-swapped)
    let bg_bgr = ((p.bg & 0xFF) << 16) | (p.bg & 0xFF00) | ((p.bg >> 16) & 0xFF);

    SetBkMode(dc, TRANSPARENT as i32);
    let ui = wide(ui_face());
    let mono = wide(winrust_common::style::mono_ui_face());
    let gf = wide(winrust_common::style::icon_face());
    let mk = |f: &[u16], px: i32, wt: i32| CreateFontW(-sc(px), 0, 0, 0, wt, 0, 0, 0, 1, 0, 0, 5 /* CLEARTYPE_QUALITY */, 0, f.as_ptr());
    let f_search = mk(&ui, 20, 400);
    let f_ui = mk(&ui, 16, 400);
    let f_bold = mk(&ui, 16, 600);
    let f_sm = mk(&ui, 14, 400);
    let f_key = mk(&mono, 13, 500);
    let f_glyph = mk(&gf, 21, 400);
    let of = SelectObject(dc, f_ui);

    ST.with_borrow_mut(|s| {
        let searching = !s.query.trim().is_empty();
        let l = compute_layout(w, h, s.tab, searching, s.recent.len());

        // 1. Search capsule with subtle rim, accent search icon, and [Alt] [Space] keycap badges
        if rects_intersect(l.search, pr) {
            let search_bg = mix(p.bg, p.text, 0.06);
            let search_rad = l.search.bottom - l.search.top;
            fill(dc, l.search, search_bg, search_rad);
            stroke(dc, l.search, mix(p.bg, p.text, if searching { 0.26 } else { 0.14 }), search_rad);
            SelectObject(dc, f_glyph);
            text(
                dc,
                "\u{E721}",
                RECT { left: l.search.left + sc(22), top: l.search.top, right: l.search.left + sc(56), bottom: l.search.bottom },
                mix(p.accent, p.text, 0.25),
                DT_CENTER,
            );
            SelectObject(dc, f_search);
            let q_right = if s.query.is_empty() { l.search.right - sc(142) } else { l.search.right - sc(58) };
            let q_rect = RECT { left: l.search.left + sc(62), top: l.search.top, right: q_right, bottom: l.search.bottom };
            if s.query.is_empty() {
                text(
                    dc,
                    t!("Поиск приложений, файлов, параметров", "Search apps, files, settings", ja: "アプリ、ファイル、設定を検索", pt: "Pesquisar apps, arquivos, configurações", zh: "搜索应用、文件、设置", es: "Buscar apps, archivos, configuración", de: "Apps, Dateien, Einstellungen suchen", fr: "Rechercher des apps, fichiers, paramètres", tr: "Uygulama, dosya, ayar ara", tw: "搜尋應用程式、檔案、設定", ko: "앱, 파일, 설정 검색"),
                    q_rect,
                    p.dim,
                    DT_LEFT,
                );
                let ky0 = (l.search.top + l.search.bottom) / 2 - sc(14);
                let ky1 = ky0 + sc(28);
                let k_space = RECT { left: l.search.right - sc(82), top: ky0, right: l.search.right - sc(18), bottom: ky1 };
                let k_alt = RECT { left: k_space.left - sc(46), top: ky0, right: k_space.left - sc(7), bottom: ky1 };
                let k_hot = s.hover == Hit::OpenRsSearch;
                SelectObject(dc, f_key);
                for (kr, kl) in [(k_alt, "Alt"), (k_space, "Space")] {
                    fill(dc, kr, if k_hot { mix(p.bg, p.accent, 0.24) } else { mix(p.bg, p.text, 0.08) }, sc(10));
                    stroke(dc, kr, if k_hot { mix(p.bg, p.accent, 0.55) } else { mix(p.bg, p.text, 0.16) }, sc(10));
                    text(dc, kl, kr, if k_hot { p.text } else { p.dim }, DT_CENTER);
                }
            } else {
                let shown = format!("{}|", s.query);
                text(dc, &shown, q_rect, p.text, DT_LEFT);
                SelectObject(dc, f_glyph);
                let clear_col = if s.hover == Hit::ClearSearch { p.text } else { p.dim };
                text(dc, "\u{E711}", l.clear, clear_col, DT_CENTER);
            }
        }

        // 2. Filter tab pills
        let tab_names = [
            (Tab::All, t!("Все приложения", "All apps", ja: "すべてのアプリ", pt: "Todos os apps", zh: "所有应用", es: "Todas las apps", de: "Alle Apps", fr: "Toutes les apps", tr: "Tüm uygulamalar", tw: "所有應用程式", ko: "모든 앱")),
            (Tab::Pinned, t!("Закреплённые", "Pinned", ja: "ピン留め", pt: "Fixados", zh: "已固定", es: "Fijadas", de: "Angeheftet", fr: "Épinglées", tr: "Sabitlenenler", tw: "已釘選", ko: "고정됨")),
            (Tab::Recent, t!("Недавние", "Recent", ja: "最近", pt: "Recentes", zh: "最近", es: "Recientes", de: "Zuletzt", fr: "Récents", tr: "Son kullanılanlar", tw: "最近", ko: "최근 항목")),
        ];
        SelectObject(dc, f_bold);
        for (i, (tab_k, tr)) in l.tabs.iter().enumerate() {
            if !rects_intersect(*tr, pr) {
                continue;
            }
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

        // 3. Borderless 78 px app grid with high-quality GDI+ bicubic zoom (78 -> 92 px, zero background boxes)
        let base_icon = sc(78) as f32;
        let req_icon = sc(96).clamp(96, 128);
        if s.tab != Tab::Recent || searching {
            let per_page = l.cols * l.rows;
            let start = s.page * per_page;
            let end = (start + per_page).min(s.filtered.len());
            if s.filtered.is_empty() {
                let empty_r = RECT { left: l.grid_x, top: l.grid_y + sc(48), right: l.grid_x + l.cols as i32 * l.cell_w, bottom: l.grid_y + sc(96) };
                if rects_intersect(empty_r, pr) {
                    SelectObject(dc, f_search);
                    text(
                        dc,
                        t!("Ничего не найдено", "No apps found", ja: "見つかりません", pt: "Nada encontrado", zh: "未找到应用", es: "No se encontraron apps", de: "Keine Apps gefunden", fr: "Aucune application trouvée", tr: "Uygulama bulunamadı", tw: "找不到應用程式", ko: "앱을 찾을 수 없음"),
                        empty_r,
                        p.dim,
                        DT_CENTER,
                    );
                }
            } else {
                // Single GDI+ graphics context for all bicubic icons drawn in this dirty rect
                let mut gp_g: *mut GpGraphics = null_mut();
                if GdipCreateFromHDC(dc, &mut gp_g) == 0 && !gp_g.is_null() {
                    GdipSetSmoothingMode(gp_g, SmoothingModeAntiAlias);
                    GdipSetPixelOffsetMode(gp_g, PixelOffsetModeHalf);
                    GdipSetInterpolationMode(gp_g, InterpolationModeHighQualityBicubic);
                }

                for slot in 0..(end.saturating_sub(start)) {
                    let idx = start + slot;
                    let col = (slot % l.cols) as i32;
                    let row = (slot / l.cols) as i32;
                    let cell = RECT {
                        left: l.grid_x + col * l.cell_w,
                        top: l.grid_y + row * l.cell_h,
                        right: l.grid_x + (col + 1) * l.cell_w,
                        bottom: l.grid_y + (row + 1) * l.cell_h,
                    };
                    let dirty_bounds = RECT {
                        left: cell.left - sc(18),
                        top: cell.top - sc(18),
                        right: cell.right + sc(18),
                        bottom: cell.bottom + sc(18),
                    };
                    if !rects_intersect(dirty_bounds, pr) {
                        continue;
                    }

                    let app = &s.apps[s.filtered[idx]];
                    let z = s.zoom.get(&idx).copied().unwrap_or(0.0);
                    let icon_sz = base_icon + z * sc(14) as f32;
                    let lift = z * sc(4) as f32;
                    let cx_i = (cell.left + cell.right) as f32 * 0.5;
                    let cy_i = cell.top as f32 + sc(14) as f32 + base_icon * 0.5 - lift;
                    let ix_f = cx_i - icon_sz * 0.5;
                    let iy_f = cy_i - icon_sz * 0.5;
                    let (ix, iy, isz) = (ix_f.round() as i32, iy_f.round() as i32, icon_sz.round() as i32);

                    // Subtle keyboard-focus halo around the icon only when navigating with arrow keys
                    if s.kbd_nav && idx == s.sel {
                        let ring = RECT { left: ix - sc(7), top: iy - sc(7), right: ix + isz + sc(7), bottom: iy + isz + sc(7) };
                        fill(dc, ring, mix(p.bg, p.accent, 0.18), sc(32));
                        stroke(dc, ring, mix(p.bg, p.accent, 0.55), sc(32));
                    }

                    s.icon_tick = s.icon_tick.wrapping_add(1);
                    let stamp = s.icon_tick;
                    match s.icons.get_mut(&app.path) {
                        Some((Some(cached), t)) => {
                            *t = stamp;
                            draw_gp_icon(gp_g, cached.gp, ix_f, iy_f, icon_sz);
                        }
                        Some((None, t)) => {
                            *t = stamp;
                            draw_app_placeholder(dc, ix, iy, isz, &app.name, p.bg, p.accent, p.text, f_bold);
                        }
                        None => {
                            draw_app_placeholder(dc, ix, iy, isz, &app.name, p.bg, p.accent, p.text, f_bold);
                            enqueue_full_icon(app.path.clone(), req_icon);
                        }
                    }

                    // Tiny pin pip at top-right of icon when pinned
                    if fly::start_pinned(&app.path_str) {
                        fill(
                            dc,
                            RECT { left: ix + isz - sc(5), top: iy - sc(3), right: ix + isz + sc(3), bottom: iy + sc(5) },
                            p.accent,
                            sc(8),
                        );
                    }

                    // Crisp single-line app name centered under the floating icon
                    SelectObject(dc, f_ui);
                    let lbl_col = if z > 0.25 { p.text } else { mix(p.dim, p.text, 0.65) };
                    let tr = RECT {
                        left: cell.left + sc(8),
                        top: cell.top + sc(14) + sc(78) + sc(14),
                        right: cell.right - sc(8),
                        bottom: cell.bottom - sc(6),
                    };
                    text(dc, &app.name, tr, lbl_col, DT_CENTER);
                }

                if !gp_g.is_null() {
                    GdipDeleteGraphics(gp_g);
                }

                // Elongated accent active page pill + subtle circular dots
                let pages = pages_count(s.filtered.len(), per_page);
                let dots_r = RECT { left: 0, top: l.dots_y, right: w, bottom: l.dots_y + sc(22) };
                if pages > 1 && rects_intersect(dots_r, pr) {
                    let pill_w = sc(30);
                    let dot_w = sc(9);
                    let dot_h = sc(9);
                    let sp = sc(12);
                    let total_dw = (pages as i32 - 1) * (dot_w + sp) + pill_w;
                    let mut dx = (w - total_dw) / 2;
                    let dy = l.dots_y + sc(6);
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
                let hdr_r = RECT { left: l.recent_rects[0].left, top: l.recent_label_y - sc(4), right: l.show_all_recent.right + sc(4), bottom: l.recent_label_y + sc(28) };
                if rects_intersect(hdr_r, pr) {
                    SelectObject(dc, f_bold);
                    text(
                        dc,
                        t!("Недавние", "Recent", ja: "最近", pt: "Recentes", zh: "最近", es: "Recientes", de: "Zuletzt", fr: "Récents", tr: "Son kullanılanlar", tw: "最近", ko: "최근 항목"),
                        RECT { left: l.recent_rects[0].left + sc(2), top: l.recent_label_y, right: l.show_all_recent.left, bottom: l.recent_label_y + sc(24) },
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
            }
            for (i, &rc) in l.recent_rects.iter().enumerate() {
                if !rects_intersect(rc, pr) {
                    continue;
                }
                let Some(item) = s.recent.get(i) else { break };
                let hot = s.hover == Hit::Recent(i);
                fill(dc, rc, mix(p.bg, p.text, if hot { 0.11 } else { 0.05 }), sc(28));
                stroke(dc, rc, mix(p.bg, p.text, if hot { 0.22 } else { 0.11 }), sc(28));

                let badge = RECT { left: rc.left + sc(14), top: rc.top + sc(14), right: rc.left + sc(60), bottom: rc.bottom - sc(14) };
                fill(dc, badge, mix(p.bg, item.badge_col, 0.22), sc(18));
                SelectObject(dc, f_key);
                text(dc, item.tag, badge, item.badge_col, DT_CENTER);

                let tx = badge.right + sc(14);
                let mid = (rc.top + rc.bottom) / 2;
                SelectObject(dc, f_bold);
                text(dc, &item.name, RECT { left: tx, top: rc.top + sc(11), right: rc.right - sc(14), bottom: mid + sc(1) }, p.text, DT_LEFT);
                SelectObject(dc, f_sm);
                text(dc, &item.sub, RECT { left: tx, top: mid, right: rc.right - sc(14), bottom: rc.bottom - sc(10) }, p.dim, DT_LEFT);
            }
        } else if s.tab == Tab::Recent && !searching {
            let empty_r = RECT { left: l.search.left, top: l.grid_y + sc(48), right: l.search.right, bottom: l.grid_y + sc(96) };
            if rects_intersect(empty_r, pr) {
                SelectObject(dc, f_search);
                text(
                    dc,
                    t!("Недавних файлов пока нет", "No recent files yet", ja: "最近のファイルはありません", pt: "Nenhum arquivo recente", zh: "暂无最近文件", es: "Sin archivos recientes", de: "Noch keine aktuellen Dateien", fr: "Aucun fichier récent", tr: "Henüz son dosya yok", tw: "尚無最近檔案", ko: "최근 파일 없음"),
                    empty_r,
                    p.dim,
                    DT_CENTER,
                );
            }
        }

        // 5. Compact centered floating pill footer (utility buttons | 1 px divider | power buttons)
        if rects_intersect(l.footer, pr) {
            let foot_rad = l.footer.bottom - l.footer.top;
            fill(dc, l.footer, mix(p.bg, p.text, 0.05), foot_rad);
            stroke(dc, l.footer, mix(p.bg, p.text, 0.12), foot_rad);

            let sep_x = (l.foot_btns[2].1.right + l.foot_btns[3].1.left) / 2;
            fill(
                dc,
                RECT { left: sep_x, top: l.footer.top + sc(14), right: sep_x + 1, bottom: l.footer.bottom - sc(14) },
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
                    fill(dc, br, c, sc(22));
                    if armed {
                        stroke(dc, br, BAD, sc(22));
                    }
                }
                let fg = if armed { 0x00FF_FFFF } else if hot { p.text } else { p.dim };
                text(dc, glyphs[idx], br, fg, DT_CENTER);
            }
        }
    });

    SelectObject(dc, of);
    for f in [f_search, f_ui, f_bold, f_sm, f_key, f_glyph] {
        DeleteObject(f);
    }

    // Porter-Duff unmix ONLY inside the dirty rectangle `pr` -> < 0.2 ms per hover frame!
    GdiFlush();
    if !bits.is_null() {
        let stride = w as usize;
        let full_slice = std::slice::from_raw_parts_mut(bits, stride * h as usize);
        for y in pr.top as usize..pr.bottom as usize {
            let row = &mut full_slice[y * stride + pr.left as usize..y * stride + pr.right as usize];
            for px in row {
                *px = unmix_pixel(bg_bgr, *px);
            }
        }
    }
    RestoreDC(dc, saved);
    BitBlt(wdc, pr.left, pr.top, pw, ph, dc, pr.left, pr.top, SRCCOPY);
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
        Hit::OpenRsSearch => {
            close();
            let rs_win = FindWindowW(wide("rs_launcher").as_ptr(), null());
            if !rs_win.is_null() {
                let mut pid = 0;
                GetWindowThreadProcessId(rs_win, &mut pid);
                AllowSetForegroundWindow(pid);
                PostMessageW(rs_win, WM_HOTKEY, 1, 0);
            } else {
                let _ = winrust_common::launch::program(r"C:\Program Files\rs-search\rs-launcher.exe");
            }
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
            // Ignore transient WA_INACTIVE fired during the first 200 ms of ShowWindow/force_fg/Win-key release or while context menu is open
            if (wp & 0xFFFF) == 0 && !MENU_OPEN.load(Relaxed) && is_open() && now_ms().saturating_sub(OPENED_AT.load(Relaxed)) >= 200 {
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
            let (animate, dirty) = ST.with_borrow_mut(|s| {
                let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
                let h = hit_test(&l, s, x, y);
                if h != s.hover {
                    let prev = s.hover;
                    let was_app = matches!(prev, Hit::App(_));
                    let is_app = matches!(h, Hit::App(_));
                    s.hover = h;
                    if is_app {
                        s.kbd_nav = false;
                    }
                    let mut d = Vec::new();
                    if let Some(r) = hit_rect(&l, s.page, prev) {
                        d.push(r);
                    }
                    if let Some(r) = hit_rect(&l, s.page, h) {
                        d.push(r);
                    }
                    (was_app || is_app, d)
                } else {
                    (false, Vec::new())
                }
            });
            for r in dirty {
                InvalidateRect(hw, &r, 0);
            }
            if animate {
                SetTimer(hw, ANIM_TIMER, 12, None);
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
            let (app_path, hidden_count) = ST.with_borrow(|s| {
                let l = compute_layout(cr.right, cr.bottom, s.tab, !s.query.trim().is_empty(), s.recent.len());
                let p = match hit_test(&l, s, x, y) {
                    Hit::App(idx) => s.filtered.get(idx).and_then(|&ai| s.apps.get(ai)).map(|a| a.path_str.clone()),
                    _ => None,
                };
                (p, s.hidden.len())
            });
            if let Some(p) = app_path {
                let hmenu = CreatePopupMenu();
                if !hmenu.is_null() {
                    let pin_lbl = if fly::start_pinned(&p) {
                        t!("Открепить", "Unpin")
                    } else {
                        t!("Закрепить", "Pin")
                    };
                    let hide_lbl = t!("Скрыть из Launchpad", "Hide from Launchpad");
                    AppendMenuW(hmenu, MF_STRING, 1, wide(pin_lbl).as_ptr());
                    AppendMenuW(hmenu, MF_STRING, 2, wide(hide_lbl).as_ptr());
                    if hidden_count > 0 {
                        let show_lbl = tf!("Показать скрытые ({hidden_count})", "Show hidden ({hidden_count})");
                        AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
                        AppendMenuW(hmenu, MF_STRING, 3, wide(&show_lbl).as_ptr());
                    }
                    let mut pt = POINT { x, y };
                    ClientToScreen(hw, &mut pt);
                    MENU_OPEN.store(true, Relaxed);
                    let cmd = TrackPopupMenu(hmenu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hw, null());
                    MENU_OPEN.store(false, Relaxed);
                    DestroyMenu(hmenu);
                    match cmd {
                        1 => {
                            fly::start_toggle(&p);
                            ST.with_borrow_mut(|s| refilter(s));
                            InvalidateRect(hw, null(), 0);
                        }
                        2 => {
                            ST.with_borrow_mut(|s| {
                                s.hidden.insert(p.to_lowercase());
                                save_hidden_apps(&s.hidden);
                                refilter(s);
                            });
                            InvalidateRect(hw, null(), 0);
                        }
                        3 => {
                            ST.with_borrow_mut(|s| {
                                s.hidden.clear();
                                save_hidden_apps(&s.hidden);
                                refilter(s);
                            });
                            InvalidateRect(hw, null(), 0);
                        }
                        _ => {}
                    }
                }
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
                    SetTimer(hw, ANIM_TIMER, 12, None);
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

    #[test]
    fn strips_windows_shell_thumbnail_frame_and_crops_legacy_icon() {
        let (mut w, mut h) = (128, 128);
        let mut px = vec![0u32; (w * h) as usize];
        // Draw 1 px Windows thumbnail gray box around the outer edge
        for x in 0..128 {
            px[x] = 0x6080_8080;
            px[127 * 128 + x] = 0x6080_8080;
        }
        for y in 0..128 {
            px[y * 128] = 0x6080_8080;
            px[y * 128 + 127] = 0x6080_8080;
        }
        // Draw a 48x48 icon in the center (40..88)
        for y in 40..88 {
            for x in 40..88 {
                px[y * 128 + x] = 0xFFFF_5500;
            }
        }
        strip_shell_frame_and_crop(&mut px, &mut w, &mut h);
        // Outer frame stripped & tightly cropped to ~52x52 instead of 128x128!
        assert!(w <= 56 && h <= 56 && w == h, "expected tight crop, got {w}x{h}");
        assert_eq!(px[0], 0, "outer corner should be transparent, not shell frame");
        assert_eq!(px[(h as usize / 2) * w as usize + (w as usize / 2)], 0xFFFF_5500);
    }

    #[test]
    fn preserves_full_bleed_square_app_icons() {
        let (mut w, mut h) = (128, 128);
        let mut px = vec![0xFFDD_0022u32; (w * h) as usize]; // solid AMD-style square tile
        strip_shell_frame_and_crop(&mut px, &mut w, &mut h);
        assert_eq!((w, h), (128, 128));
        assert_eq!(px[0], 0xFFDD_0022);
    }

    #[test]
    fn detects_wsl_and_deduplicates_hidden_apps() {
        assert!(is_wsl_app("Alacritty (Ubuntu)", r"C:\Apps\alacritty.lnk"));
        assert!(is_wsl_app("Gedit", r"C:\ProgramData\Microsoft\Windows\Start Menu\wslg\gedit.lnk"));
        assert!(!is_wsl_app("Brave", r"C:\ProgramData\Brave.lnk"));

        let mk = |name: &str, path: &str| FullApp {
            name: name.into(),
            lower: name.to_lowercase(),
            initials: String::new(),
            path: Vec::new(),
            path_str: path.into(),
        };
        let apps = vec![
            mk("1C Предприятие", r"C:\1c_a.lnk"),
            mk("1C Предприятие", r"C:\1c_b.lnk"),
            mk("2048 (Ubuntu)", r"C:\2048.lnk"),
            mk("Brave", r"C:\brave.lnk"),
        ];
        let mut hidden = HashSet::new();
        hidden.insert(r"c:\brave.lnk".into());
        let res = filter_app_indices(&apps, &hidden, Tab::All, "", true, true);
        assert_eq!(res, vec![0]); // deduped 1C to 1, filtered Ubuntu WSL and hidden Brave
    }
}
