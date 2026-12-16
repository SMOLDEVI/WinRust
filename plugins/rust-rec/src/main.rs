//! `rust-rec` — standalone WinRust region video recorder plugin (30 fps H.264 `.mp4` via Windows Media Foundation).
//! Zero external binaries (no ffmpeg), 0 MB idle RAM (launched on demand by Win+Shift+R or directly).
//! Launching `rust-rec.exe` a second time while recording cleanly stops and saves the active recording.
//! Features:
//!   - Dimmed multi-monitor region selector (Esc / right-click cancels).
//!   - Click-through 2 px red frame + floating `● 00:00 | ◎ | ■` pill, both hidden from capture via `WDA_EXCLUDEFROMCAPTURE`.
//!   - Optional smooth cursor-follow camera recentering when the cursor leaves the capture region (synced with topbar settings).
//!   - Saves to `Videos\Captures\Recording YYYY-MM-DD HH-MM-SS.mp4` and puts the file on the clipboard (`CF_HDROP`).
#![windows_subsystem = "windows"]
#![allow(unsafe_op_in_unsafe_fn)]

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::Relaxed},
    time::{Duration, Instant},
};

use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSinkWriter, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_VERSION,
    MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
    MFVideoFormat_H264, MFVideoFormat_RGB32, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::PCWSTR;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        SystemInformation::GetLocalTime,
    },
    UI::{HiDpi::SetThreadDpiAwarenessContext, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

const FPS: u32 = 30;
const MAX_SECS: u64 = 60;
const FRAME_DUR_100NS: i64 = 10_000_000 / FPS as i64;
const BORDER_PX: i32 = 2;
/// Minimum width/height for Media Foundation H.264 encoder (smaller frames crash `mfh264enc.dll` on Win11).
const MIN_REC_DIM: i32 = 64;
const KEY_COLOR: u32 = 0x00FF_00FF;
const PILL_W: i32 = 138;
const PILL_H: i32 = 28;
const FOLLOW_BTN_L: i32 = 79;
const FOLLOW_BTN_R: i32 = 109;
const WM_REC_STOP: u32 = WM_APP + 1;
const TOPBAR_SNIP_MSG: u32 = WM_APP + 13;

static STOP_REQ: AtomicBool = AtomicBool::new(false);
static ELAPSED_SECS: AtomicU32 = AtomicU32::new(0);
static FOLLOW_ON: AtomicBool = AtomicBool::new(false);
static SPEED_OVERRIDE: AtomicU32 = AtomicU32::new(u32::MAX);
static CUR_X: AtomicI32 = AtomicI32::new(0);
static CUR_Y: AtomicI32 = AtomicI32::new(0);
static PILL_L: AtomicI32 = AtomicI32::new(i32::MIN);
static PILL_T: AtomicI32 = AtomicI32::new(i32::MIN);
static PILL_R: AtomicI32 = AtomicI32::new(i32::MIN);
static PILL_B: AtomicI32 = AtomicI32::new(i32::MIN);

thread_local! {
    static BORDER_HWND: Cell<HWND> = const { Cell::new(null_mut()) };
    static LAST_BORDER_POS: Cell<(i32, i32)> = const { Cell::new((i32::MIN, i32::MIN)) };
    static LAST_PILL_STATE: Cell<(u32, bool)> = const { Cell::new((u32::MAX, false)) };
    static SEL_ST: RefCell<Option<SelectState>> = const { RefCell::new(None) };
    static SEL_RESULT: Cell<Option<RECT>> = const { Cell::new(None) };
}

struct SelectState {
    orig: HBITMAP,
    dim: HBITMAP,
    vx: i32,
    vy: i32,
    w: i32,
    h: i32,
    from: Option<(i32, i32)>,
    to: (i32, i32),
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn appdata_opt(file: &str) -> u32 {
    let dir = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::read_to_string(dir.join(file))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

fn follow_speed_setting() -> u32 {
    let ov = SPEED_OVERRIDE.load(Relaxed);
    if ov <= 2 { ov } else { appdata_opt("topbar-rec-follow-speed.txt").min(2) }
}

fn follow_speed_k(mode: u32) -> f32 {
    match mode {
        1 => 11.0,
        2 => 18.0,
        _ => 6.5,
    }
}

fn format_mmss(secs: u32) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

unsafe fn virtual_bounds() -> (i32, i32, i32, i32) {
    (
        GetSystemMetrics(SM_XVIRTUALSCREEN),
        GetSystemMetrics(SM_YVIRTUALSCREEN),
        GetSystemMetrics(SM_CXVIRTUALSCREEN).max(MIN_REC_DIM),
        GetSystemMetrics(SM_CYVIRTUALSCREEN).max(MIN_REC_DIM),
    )
}

/// Aligns capture dimensions to even numbers (required by H.264), expanding tiny selections up to
/// `MIN_REC_DIM` (64×64) centered on the selection and clamped to virtual screen bounds so Media
/// Foundation's H.264 MFT never crashes on tiny frames.
fn normalize_rect(r: RECT, vbounds: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let raw_w = r.right - r.left;
    let raw_h = r.bottom - r.top;
    if raw_w < 16 || raw_h < 16 {
        return None;
    }
    let (vx, vy, vw, vh) = vbounds;
    let max_w = (vw & !1).max(MIN_REC_DIM);
    let max_h = (vh & !1).max(MIN_REC_DIM);
    let w = (raw_w.max(MIN_REC_DIM) & !1).clamp(MIN_REC_DIM, max_w);
    let h = (raw_h.max(MIN_REC_DIM) & !1).clamp(MIN_REC_DIM, max_h);
    let cx = r.left + raw_w / 2;
    let cy = r.top + raw_h / 2;
    let x = (cx - w / 2).clamp(vx, (vx + vw - w).max(vx));
    let y = (cy - h / 2).clamp(vy, (vy + vh - h).max(vy));
    Some((x, y, w, h))
}

/// Smoothly re-centers the capture viewport on the cursor once it leaves `[cam_x..cam_x+rw, cam_y..cam_y+rh]`.
/// Inside the frame while idle (`*recentering == false`), the camera stays completely still.
/// Once the cursor exits the frame, `*recentering` latches `true` and the camera glides until
/// the cursor sits at the center of the frame (or hits screen bounds), then locks still again.
fn pan_step(
    cam: (f32, f32),
    size: (i32, i32),
    cursor: (i32, i32),
    cam_bounds: (i32, i32, i32, i32),
    speed_k: f32,
    dt: f32,
    recentering: &mut bool,
) -> (f32, f32) {
    let (cx, cy) = cam;
    let (rw, rh) = (size.0 as f32, size.1 as f32);
    let (mx, my) = (cursor.0 as f32, cursor.1 as f32);
    let (min_x, min_y, max_x, max_y) = (
        cam_bounds.0 as f32,
        cam_bounds.1 as f32,
        cam_bounds.2.max(cam_bounds.0) as f32,
        cam_bounds.3.max(cam_bounds.1) as f32,
    );

    let outside = mx < cx || mx > cx + rw || my < cy || my > cy + rh;
    if outside {
        *recentering = true;
    }
    if !*recentering {
        return (cx.clamp(min_x, max_x), cy.clamp(min_y, max_y));
    }

    let tx = (mx - rw * 0.5).clamp(min_x, max_x);
    let ty = (my - rh * 0.5).clamp(min_y, max_y);

    let alpha = 1.0 - (-speed_k * dt.clamp(0.0, 0.25)).exp();
    let nx = if (tx - cx).abs() < 0.75 { tx } else { cx + (tx - cx) * alpha };
    let ny = if (ty - cy).abs() < 0.75 { ty } else { cy + (ty - cy) * alpha };

    if (tx - nx).abs() < 1.0 && (ty - ny).abs() < 1.0 {
        *recentering = false;
    }
    (nx.clamp(min_x, max_x), ny.clamp(min_y, max_y))
}

fn main() {
    unsafe { SetThreadDpiAwarenessContext(-4isize as _) };

    // Single-instance toggle: if already recording, stop cleanly; if selecting, cancel selection.
    unsafe {
        let pill = FindWindowW(wide("WinRustRecPill").as_ptr(), null());
        if !pill.is_null() {
            PostMessageW(pill, WM_REC_STOP, 0, 0);
            return;
        }
        let sel = FindWindowW(wide("WinRustRecSelect").as_ptr(), null());
        if !sel.is_null() {
            PostMessageW(sel, WM_CLOSE, 0, 0);
            return;
        }
    }

    // Parse optional CLI overrides (`--follow`, `--no-follow`, `--speed=0|1|2`)
    let mut follow_init = appdata_opt("topbar-rec-follow.txt") != 0;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--follow" => follow_init = true,
            "--no-follow" => follow_init = false,
            s if s.starts_with("--speed=") => {
                if let Ok(v) = s["--speed=".len()..].parse::<u32>() {
                    SPEED_OVERRIDE.store(v.min(2), Relaxed);
                }
            }
            _ => {}
        }
    }

    let Some(rect) = (unsafe { select_region() }) else {
        return;
    };
    let vbounds = unsafe { virtual_bounds() };
    let Some((rx, ry, rw, rh)) = normalize_rect(rect, vbounds) else {
        return;
    };

    STOP_REQ.store(false, Relaxed);
    ELAPSED_SECS.store(0, Relaxed);
    FOLLOW_ON.store(follow_init, Relaxed);
    CUR_X.store(rx, Relaxed);
    CUR_Y.store(ry, Relaxed);

    let ui_thread = std::thread::spawn(move || unsafe { run_overlay(rx, ry, rw, rh, vbounds) });
    let saved = unsafe { capture_mp4(rx, ry, rw, rh, vbounds) };
    STOP_REQ.store(true, Relaxed);
    let _ = ui_thread.join();

    if let Some((path, name)) = saved {
        unsafe { copy_file_to_clipboard(&path) };
        notify_saved(&name);
    }
}

// ---------------------------------------------------------------------------
// 1. Multi-monitor dimmed region selector
// ---------------------------------------------------------------------------

fn norm_box(a: (i32, i32), b: (i32, i32)) -> RECT {
    RECT { left: a.0.min(b.0), top: a.1.min(b.1), right: a.0.max(b.0), bottom: a.1.max(b.1) }
}

fn cur_sel() -> Option<RECT> {
    SEL_ST.with_borrow(|s| s.as_ref().and_then(|s| s.from.map(|f| norm_box(f, s.to))))
}

unsafe fn select_region() -> Option<RECT> {
    SEL_RESULT.set(None);
    let (vx, vy, w, h) = (
        GetSystemMetrics(SM_XVIRTUALSCREEN),
        GetSystemMetrics(SM_YVIRTUALSCREEN),
        GetSystemMetrics(SM_CXVIRTUALSCREEN),
        GetSystemMetrics(SM_CYVIRTUALSCREEN),
    );
    if w <= 0 || h <= 0 {
        return None;
    }
    let scr = GetDC(null_mut());
    let (mem, dd, one) = (CreateCompatibleDC(scr), CreateCompatibleDC(scr), CreateCompatibleDC(scr));
    let (orig, dim, black) = (
        CreateCompatibleBitmap(scr, w, h),
        CreateCompatibleBitmap(scr, w, h),
        CreateCompatibleBitmap(scr, 1, 1),
    );
    let (o1, o2, o3) = (SelectObject(mem, orig), SelectObject(dd, dim), SelectObject(one, black));
    BitBlt(mem, 0, 0, w, h, scr, vx, vy, SRCCOPY | 0x4000_0000);
    BitBlt(dd, 0, 0, w, h, mem, 0, 0, SRCCOPY);
    PatBlt(one, 0, 0, 1, 1, BLACKNESS);
    AlphaBlend(
        dd,
        0,
        0,
        w,
        h,
        one,
        0,
        0,
        1,
        1,
        BLENDFUNCTION { BlendOp: 0, BlendFlags: 0, SourceConstantAlpha: 110, AlphaFormat: 0 },
    );
    SelectObject(mem, o1);
    SelectObject(dd, o2);
    SelectObject(one, o3);
    for d in [mem, dd, one] {
        DeleteDC(d);
    }
    DeleteObject(black);
    ReleaseDC(null_mut(), scr);

    SEL_ST.set(Some(SelectState { orig, dim, vx, vy, w, h, from: None, to: (0, 0) }));
    let (cls, hi) = (wide("WinRustRecSelect"), GetModuleHandleW(null()));
    let wc = WNDCLASSW {
        lpfnWndProc: Some(select_proc),
        hInstance: hi,
        hCursor: LoadCursorW(null_mut(), IDC_CROSS),
        lpszClassName: cls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&wc);
    let hw = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        cls.as_ptr(),
        null(),
        WS_POPUP | WS_VISIBLE,
        vx,
        vy,
        w,
        h,
        null_mut(),
        null_mut(),
        hi,
        null(),
    );
    if !hw.is_null() {
        let _ = SetForegroundWindow(hw);
        let mut m: MSG = std::mem::zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    DeleteObject(orig);
    DeleteObject(dim);
    SEL_ST.set(None);
    SEL_RESULT.get()
}

unsafe fn paint_select(hw: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let wdc = BeginPaint(hw, &mut ps);
    let p = ps.rcPaint;
    let (hdc, back) = (
        CreateCompatibleDC(wdc),
        CreateCompatibleBitmap(wdc, (p.right - p.left).max(1), (p.bottom - p.top).max(1)),
    );
    let old_back = SelectObject(hdc, back);
    SetWindowOrgEx(hdc, p.left, p.top, null_mut());
    let mem = CreateCompatibleDC(hdc);
    let (dim, orig) = SEL_ST.with_borrow(|s| s.as_ref().map(|s| (s.dim, s.orig))).unwrap_or((null_mut(), null_mut()));
    let old = SelectObject(mem, dim);
    BitBlt(hdc, p.left, p.top, p.right - p.left, p.bottom - p.top, mem, p.left, p.top, SRCCOPY);
    if let Some(r) = cur_sel() {
        let (l, t, rr, b) = (r.left.max(p.left), r.top.max(p.top), r.right.min(p.right), r.bottom.min(p.bottom));
        SelectObject(mem, orig);
        if rr > l && b > t {
            BitBlt(hdc, l, t, rr - l, b - t, mem, l, t, SRCCOPY);
        }
        let red = CreateSolidBrush(0x003A_3AE6);
        FrameRect(hdc, &RECT { left: r.left - 1, top: r.top - 1, right: r.right + 1, bottom: r.bottom + 1 }, red);
        DeleteObject(red);
    }
    SelectObject(mem, old);
    DeleteDC(mem);
    BitBlt(wdc, p.left, p.top, p.right - p.left, p.bottom - p.top, hdc, p.left, p.top, SRCCOPY);
    SelectObject(hdc, old_back);
    DeleteObject(back);
    DeleteDC(hdc);
    EndPaint(hw, &ps);
}

unsafe fn dirty_select(hw: HWND, before: Option<RECT>) {
    let now = cur_sel();
    let r = match (before, now) {
        (Some(a), Some(b)) => RECT {
            left: a.left.min(b.left),
            top: a.top.min(b.top),
            right: a.right.max(b.right),
            bottom: a.bottom.max(b.bottom),
        },
        (Some(a), None) | (None, Some(a)) => a,
        _ => return,
    };
    InvalidateRect(hw, &RECT { left: r.left - 3, top: r.top - 3, right: r.right + 3, bottom: r.bottom + 3 }, 0);
}

unsafe extern "system" fn select_proc(hw: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let pt = ((lp & 0xffff) as i16 as i32, ((lp >> 16) & 0xffff) as i16 as i32);
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_select(hw);
            0
        }
        WM_LBUTTONDOWN => {
            SEL_ST.with_borrow_mut(|s| {
                if let Some(s) = s {
                    s.from = Some(pt);
                    s.to = pt;
                }
            });
            SetCapture(hw);
            0
        }
        WM_MOUSEMOVE => {
            if wp & 1 != 0 && cur_sel().is_some() {
                let before = cur_sel();
                SEL_ST.with_borrow_mut(|s| {
                    if let Some(s) = s {
                        s.to = (pt.0.clamp(0, s.w), pt.1.clamp(0, s.h));
                    }
                });
                dirty_select(hw, before);
            }
            0
        }
        WM_LBUTTONUP => {
            ReleaseCapture();
            if let (Some(r), Some((vx, vy))) = (cur_sel(), SEL_ST.with_borrow(|s| s.as_ref().map(|s| (s.vx, s.vy)))) {
                if r.right - r.left >= 16 && r.bottom - r.top >= 16 {
                    SEL_RESULT.set(Some(RECT {
                        left: vx + r.left,
                        top: vy + r.top,
                        right: vx + r.right,
                        bottom: vy + r.bottom,
                    }));
                }
            }
            DestroyWindow(hw);
            0
        }
        WM_RBUTTONDOWN | WM_CLOSE => {
            DestroyWindow(hw);
            0
        }
        WM_KEYDOWN if wp == VK_ESCAPE as usize => {
            DestroyWindow(hw);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hw, msg, wp, lp),
    }
}

// ---------------------------------------------------------------------------
// 2. Media Foundation H.264 screen capture & smooth cursor-follow camera
// ---------------------------------------------------------------------------

fn output_path() -> (PathBuf, String) {
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    let name = format!(
        "Recording {:04}-{:02}-{:02} {:02}-{:02}-{:02}.mp4",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    let dir = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join(r"Videos\Captures");
    let _ = std::fs::create_dir_all(&dir);
    (dir.join(&name), name)
}

unsafe fn copy_file_to_clipboard(path: &std::path::Path) {
    #[repr(C)]
    struct DropFiles {
        p_files: u32,
        pt_x: i32,
        pt_y: i32,
        f_nc: i32,
        f_wide: i32,
    }
    let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain([0, 0]).collect();
    let header_sz = std::mem::size_of::<DropFiles>();
    let total = header_sz + wide.len() * 2;
    let hmem = GlobalAlloc(GMEM_MOVEABLE, total);
    if hmem.is_null() {
        return;
    }
    let ptr = GlobalLock(hmem) as *mut u8;
    if ptr.is_null() {
        return;
    }
    let hdr = DropFiles { p_files: header_sz as u32, pt_x: 0, pt_y: 0, f_nc: 0, f_wide: 1 };
    std::ptr::copy_nonoverlapping(&hdr as *const DropFiles as *const u8, ptr, header_sz);
    std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr.add(header_sz), wide.len() * 2);
    GlobalUnlock(hmem);

    if OpenClipboard(null_mut()) != 0 {
        EmptyClipboard();
        let _ = SetClipboardData(15 /* CF_HDROP */, hmem as _);
        CloseClipboard();
    }
}

unsafe fn draw_cursor(mem_dc: HDC, rx: i32, ry: i32) {
    let mut ci: CURSORINFO = std::mem::zeroed();
    ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
    if GetCursorInfo(&mut ci) == 0 || ci.flags & CURSOR_SHOWING == 0 || ci.hCursor.is_null() {
        return;
    }
    let mut ii: ICONINFO = std::mem::zeroed();
    if GetIconInfo(ci.hCursor, &mut ii) != 0 {
        let cx = ci.ptScreenPos.x - rx - ii.xHotspot as i32;
        let cy = ci.ptScreenPos.y - ry - ii.yHotspot as i32;
        let _ = DrawIconEx(mem_dc, cx, cy, ci.hCursor, 0, 0, 0, null_mut(), DI_NORMAL);
        if !ii.hbmMask.is_null() {
            DeleteObject(ii.hbmMask);
        }
        if !ii.hbmColor.is_null() {
            DeleteObject(ii.hbmColor);
        }
    }
}

unsafe fn setup_sink_writer_with(path_w: &[u16], w: u32, h: u32, hw: bool) -> windows::core::Result<(IMFSinkWriter, u32)> {
    let attrs: Option<IMFAttributes> = if hw {
        let mut a = None;
        if MFCreateAttributes(&mut a, 1).is_ok() {
            if let Some(ref at) = a {
                let _ = at.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
            }
            a
        } else {
            None
        }
    } else {
        None
    };
    let writer: IMFSinkWriter = MFCreateSinkWriterFromURL(PCWSTR(path_w.as_ptr()), None, attrs.as_ref())?;

    let out_type: IMFMediaType = MFCreateMediaType()?;
    out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    let pixels = (w as u64) * (h as u64);
    let bitrate = ((pixels * 8).clamp(350_000, 6_000_000)) as u32;
    out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
    out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    out_type.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | (h as u64))?;
    out_type.SetUINT64(&MF_MT_FRAME_RATE, ((FPS as u64) << 32) | 1)?;
    out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
    let stream_idx = writer.AddStream(&out_type)?;

    let in_type: IMFMediaType = MFCreateMediaType()?;
    in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
    in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    in_type.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | (h as u64))?;
    in_type.SetUINT64(&MF_MT_FRAME_RATE, ((FPS as u64) << 32) | 1)?;
    in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
    in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, w * 4)?;
    writer.SetInputMediaType(stream_idx, &in_type, None)?;

    writer.BeginWriting()?;
    Ok((writer, stream_idx))
}

unsafe fn setup_sink_writer(path_w: &[u16], w: u32, h: u32) -> windows::core::Result<(IMFSinkWriter, u32)> {
    match setup_sink_writer_with(path_w, w, h, true) {
        Ok(res) => Ok(res),
        Err(_) => {
            let end = path_w.iter().position(|&c| c == 0).unwrap_or(path_w.len());
            let _ = std::fs::remove_file(String::from_utf16_lossy(&path_w[..end]));
            setup_sink_writer_with(path_w, w, h, false)
        }
    }
}

unsafe fn capture_mp4(
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    vbounds: (i32, i32, i32, i32),
) -> Option<(PathBuf, String)> {
    SetThreadDpiAwarenessContext(-4isize as _);
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    if MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_err() {
        CoUninitialize();
        return None;
    }

    let (path, name) = output_path();
    let path_w: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();

    let (writer, stream_idx) = match setup_sink_writer(&path_w, rw as u32, rh as u32) {
        Ok(x) => x,
        Err(_) => {
            let _ = MFShutdown();
            CoUninitialize();
            return None;
        }
    };

    let scr = GetDC(null_mut());
    let mem = CreateCompatibleDC(scr);
    let mut bi: BITMAPINFO = std::mem::zeroed();
    bi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: rw,
        biHeight: -rh,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..std::mem::zeroed()
    };
    let mut bits: *mut core::ffi::c_void = null_mut();
    let bmp = CreateDIBSection(scr, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    let old = SelectObject(mem, bmp);

    let frame_bytes = (rw as usize) * (rh as usize) * 4;
    let started = Instant::now();
    let mut last_tick = started;
    let mut frames_written = 0u32;
    let frame_period = Duration::from_nanos(1_000_000_000 / FPS as u64);

    let (vx, vy, vw, vh) = vbounds;
    let cam_bounds = (vx, vy, (vx + vw - rw).max(vx), (vy + vh - rh).max(vy));
    let mut cam = (rx as f32, ry as f32);
    let mut cur_x = rx;
    let mut cur_y = ry;
    let mut recentering = false;
    let speed_k = follow_speed_k(follow_speed_setting());

    if !bmp.is_null() && !bits.is_null() {
        while !STOP_REQ.load(Relaxed) {
            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_secs_f32();
            last_tick = now;

            let elapsed = started.elapsed();
            if elapsed.as_secs() >= MAX_SECS {
                break;
            }
            ELAPSED_SECS.store(elapsed.as_secs() as u32, Relaxed);

            if FOLLOW_ON.load(Relaxed) {
                let mut pt = POINT { x: 0, y: 0 };
                if GetCursorPos(&mut pt) != 0 {
                    let over_pill = pt.x >= PILL_L.load(Relaxed) - 4
                        && pt.x <= PILL_R.load(Relaxed) + 4
                        && pt.y >= PILL_T.load(Relaxed) - 4
                        && pt.y <= PILL_B.load(Relaxed) + 4;
                    if !over_pill {
                        cam = pan_step(cam, (rw, rh), (pt.x, pt.y), cam_bounds, speed_k, dt, &mut recentering);
                        cur_x = (cam.0.round() as i32).clamp(cam_bounds.0, cam_bounds.2);
                        cur_y = (cam.1.round() as i32).clamp(cam_bounds.1, cam_bounds.3);
                        CUR_X.store(cur_x, Relaxed);
                        CUR_Y.store(cur_y, Relaxed);
                    }
                }
            } else {
                recentering = false;
            }

            BitBlt(mem, 0, 0, rw, rh, scr, cur_x, cur_y, SRCCOPY | 0x4000_0000);
            draw_cursor(mem, cur_x, cur_y);
            GdiFlush();

            let ts_100ns = (elapsed.as_nanos() / 100) as i64;
            if let (Ok(buf), Ok(sample)) = (MFCreateMemoryBuffer(frame_bytes as u32), MFCreateSample()) {
                let mut dst: *mut u8 = null_mut();
                if buf.Lock(&mut dst, None, None).is_ok() && !dst.is_null() {
                    std::ptr::copy_nonoverlapping(bits as *const u8, dst, frame_bytes);
                    let _ = buf.Unlock();
                    let _ = buf.SetCurrentLength(frame_bytes as u32);
                    if sample.AddBuffer(&buf).is_ok()
                        && sample.SetSampleTime(ts_100ns).is_ok()
                        && sample.SetSampleDuration(FRAME_DUR_100NS).is_ok()
                        && writer.WriteSample(stream_idx, &sample).is_ok()
                    {
                        frames_written += 1;
                    }
                }
            }

            let next_target = frame_period * (frames_written + 1);
            if let Some(wait) = next_target.checked_sub(started.elapsed()) {
                std::thread::sleep(wait);
            }
        }
    }

    SelectObject(mem, old);
    DeleteObject(bmp);
    DeleteDC(mem);
    ReleaseDC(null_mut(), scr);

    let finalized = frames_written > 0 && writer.Finalize().is_ok();
    drop(writer);
    let _ = MFShutdown();
    CoUninitialize();

    if finalized {
        Some((path, name))
    } else {
        let _ = std::fs::remove_file(&path);
        None
    }
}

// ---------------------------------------------------------------------------
// 3. Click-through red frame + floating `● 00:00 | ◎ | ■` pill (excluded from capture)
// ---------------------------------------------------------------------------

unsafe fn run_overlay(rx: i32, ry: i32, rw: i32, rh: i32, vbounds: (i32, i32, i32, i32)) {
    SetThreadDpiAwarenessContext(-4isize as _);
    let hi = GetModuleHandleW(null());

    let bcls = wide("WinRustRecBorder");
    let bwc = WNDCLASSW {
        lpfnWndProc: Some(border_proc),
        hInstance: hi,
        lpszClassName: bcls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&bwc);
    let bx = rx - BORDER_PX;
    let by = ry - BORDER_PX;
    let bw = rw + 2 * BORDER_PX;
    let bh = rh + 2 * BORDER_PX;
    let bhw = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
        bcls.as_ptr(),
        null(),
        WS_POPUP | WS_VISIBLE,
        bx,
        by,
        bw,
        bh,
        null_mut(),
        null_mut(),
        hi,
        null(),
    );
    if !bhw.is_null() {
        let _ = SetWindowDisplayAffinity(bhw, WDA_EXCLUDEFROMCAPTURE);
        SetLayeredWindowAttributes(bhw, KEY_COLOR, 255, LWA_COLORKEY);
        InvalidateRect(bhw, null(), 0);
    }
    BORDER_HWND.with(|c| c.set(bhw));
    LAST_BORDER_POS.with(|c| c.set((rx, ry)));
    LAST_PILL_STATE.with(|c| c.set((u32::MAX, !FOLLOW_ON.load(Relaxed))));

    let pcls = wide("WinRustRecPill");
    let pwc = WNDCLASSW {
        lpfnWndProc: Some(pill_proc),
        hInstance: hi,
        hCursor: LoadCursorW(null_mut(), IDC_HAND),
        lpszClassName: pcls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&pwc);
    let (vx, vy, vw, vh) = vbounds;
    let py = if by - PILL_H - 6 >= vy + 4 {
        by - PILL_H - 6
    } else if by + bh + 6 + PILL_H <= vy + vh - 4 {
        by + bh + 6
    } else {
        vy + 8
    };
    let px = (rx + rw - PILL_W).clamp(vx + 8, (vx + vw - PILL_W - 8).max(vx + 8));
    PILL_L.store(px, Relaxed);
    PILL_T.store(py, Relaxed);
    PILL_R.store(px + PILL_W, Relaxed);
    PILL_B.store(py + PILL_H, Relaxed);

    let phw = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        pcls.as_ptr(),
        null(),
        WS_POPUP | WS_VISIBLE,
        px,
        py,
        PILL_W,
        PILL_H,
        null_mut(),
        null_mut(),
        hi,
        null(),
    );
    if !phw.is_null() {
        let _ = SetWindowDisplayAffinity(phw, WDA_EXCLUDEFROMCAPTURE);
        let corner: i32 = 2; // DWMWCP_ROUND
        let _ = DwmSetWindowAttribute(phw, 33, &corner as *const i32 as _, 4);
        SetTimer(phw, 1, 16, None);

        let mut m: MSG = std::mem::zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    BORDER_HWND.with(|c| c.set(null_mut()));
    if !bhw.is_null() {
        DestroyWindow(bhw);
    }
}

unsafe extern "system" fn border_proc(hw: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(hw, &mut ps);
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(hw, &mut r);
            let red = CreateSolidBrush(0x003A_3AE6);
            FillRect(dc, &r, red);
            DeleteObject(red);
            let inner = RECT { left: BORDER_PX, top: BORDER_PX, right: r.right - BORDER_PX, bottom: r.bottom - BORDER_PX };
            let key = CreateSolidBrush(KEY_COLOR);
            FillRect(dc, &inner, key);
            DeleteObject(key);
            EndPaint(hw, &ps);
            0
        }
        _ => DefWindowProcW(hw, msg, wp, lp),
    }
}

unsafe extern "system" fn pill_proc(hw: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_REC_STOP => {
            STOP_REQ.store(true, Relaxed);
            DestroyWindow(hw);
            0
        }
        WM_TIMER => {
            if STOP_REQ.load(Relaxed) {
                DestroyWindow(hw);
                return 0;
            }
            let (cx, cy) = (CUR_X.load(Relaxed), CUR_Y.load(Relaxed));
            if LAST_BORDER_POS.with(|c| c.get()) != (cx, cy) {
                LAST_BORDER_POS.with(|c| c.set((cx, cy)));
                let bhw = BORDER_HWND.with(|c| c.get());
                if !bhw.is_null() {
                    SetWindowPos(
                        bhw,
                        null_mut(),
                        cx - BORDER_PX,
                        cy - BORDER_PX,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
            }
            let state = (ELAPSED_SECS.load(Relaxed), FOLLOW_ON.load(Relaxed));
            if LAST_PILL_STATE.with(|c| c.get()) != state {
                LAST_PILL_STATE.with(|c| c.set(state));
                InvalidateRect(hw, null(), 0);
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(hw, &mut ps);
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(hw, &mut r);
            let bg = CreateSolidBrush(0x001C_1A1A);
            FillRect(dc, &r, bg);
            DeleteObject(bg);

            // Red recording dot
            let dot_b = CreateSolidBrush(0x0044_44EF);
            let old_b = SelectObject(dc, dot_b);
            let old_p = SelectObject(dc, GetStockObject(NULL_PEN));
            Ellipse(dc, 10, 9, 20, 19);
            SelectObject(dc, old_b);
            SelectObject(dc, old_p);
            DeleteObject(dot_b);

            // Elapsed time MM:SS
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, 0x00F4_F4F5);
            let f = CreateFontW(-13, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
            let of = SelectObject(dc, f);
            let txt = wide(&format_mmss(ELAPSED_SECS.load(Relaxed)));
            let mut tr = RECT { left: 26, top: 0, right: FOLLOW_BTN_L - 2, bottom: r.bottom };
            DrawTextW(dc, txt.as_ptr(), -1, &mut tr, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            SelectObject(dc, of);
            DeleteObject(f);

            // Subtle 1 px dividers
            let sep_b = CreateSolidBrush(0x0033_3131);
            FillRect(dc, &RECT { left: FOLLOW_BTN_L - 1, top: 6, right: FOLLOW_BTN_L, bottom: r.bottom - 6 }, sep_b);
            FillRect(dc, &RECT { left: FOLLOW_BTN_R, top: 6, right: FOLLOW_BTN_R + 1, bottom: r.bottom - 6 }, sep_b);
            DeleteObject(sep_b);

            // Live cursor-follow target button [◎]
            let follow = FOLLOW_ON.load(Relaxed);
            if follow {
                let hi_b = CreateSolidBrush(0x003A_2A1F);
                FillRect(
                    dc,
                    &RECT { left: FOLLOW_BTN_L + 2, top: 3, right: FOLLOW_BTN_R - 2, bottom: r.bottom - 3 },
                    hi_b,
                );
                DeleteObject(hi_b);
            }
            let icon_col = if follow { 0x00FA_A560 } else { 0x008A_8A94 };
            let ring_p = CreatePen(PS_SOLID, 1, icon_col);
            let old_p = SelectObject(dc, ring_p);
            let old_b = SelectObject(dc, GetStockObject(NULL_BRUSH));
            Ellipse(dc, 88, 8, 100, 20);
            SelectObject(dc, old_p);
            SelectObject(dc, old_b);
            DeleteObject(ring_p);

            let center_b = CreateSolidBrush(icon_col);
            let old_b = SelectObject(dc, center_b);
            let old_p = SelectObject(dc, GetStockObject(NULL_PEN));
            Ellipse(dc, 92, 12, 97, 17);
            SelectObject(dc, old_b);
            SelectObject(dc, old_p);
            DeleteObject(center_b);

            // White stop square ■
            let stop_b = CreateSolidBrush(0x00F4_F4F5);
            FillRect(dc, &RECT { left: r.right - 20, top: 9, right: r.right - 10, bottom: 19 }, stop_b);
            DeleteObject(stop_b);

            EndPaint(hw, &ps);
            0
        }
        WM_LBUTTONDOWN => {
            let mx = (lp & 0xFFFF) as i16 as i32;
            if (FOLLOW_BTN_L..=FOLLOW_BTN_R).contains(&mx) {
                let next = !FOLLOW_ON.load(Relaxed);
                FOLLOW_ON.store(next, Relaxed);
                LAST_PILL_STATE.with(|c| c.set((ELAPSED_SECS.load(Relaxed), next)));
                InvalidateRect(hw, null(), 0);
            } else if mx > FOLLOW_BTN_R {
                STOP_REQ.store(true, Relaxed);
                DestroyWindow(hw);
            }
            0
        }
        WM_RBUTTONDOWN => {
            STOP_REQ.store(true, Relaxed);
            DestroyWindow(hw);
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hw, msg, wp, lp),
    }
}

// ---------------------------------------------------------------------------
// 4. Completion notice (delegates to running topbar, or shows standalone toast)
// ---------------------------------------------------------------------------

fn notify_saved(name: &str) {
    let last_path = std::env::temp_dir().join("winrust-rec-last.txt");
    let _ = std::fs::write(&last_path, name);
    unsafe {
        let bar = FindWindowW(wide("topbar").as_ptr(), null());
        if !bar.is_null() {
            PostMessageW(bar, TOPBAR_SNIP_MSG, 4, 0);
            return;
        }
        show_standalone_toast(name);
    }
}

thread_local! {
    static TOAST_TEXT: RefCell<String> = const { RefCell::new(String::new()) };
}

unsafe fn show_standalone_toast(name: &str) {
    let msg = winrust_common::tf!(
        "Запись сохранена: {name}\nи скопирована в буфер обмена",
        "Recording saved: {name}\nand copied to the clipboard",
        ja: "録画を保存しました: {name}\nクリップボードにもコピーしました",
        pt: "Gravação salva: {name}\ne copiada para a área de transferência",
        zh: "录屏已保存：{name}\n并已复制到剪贴板",
        es: "Grabación guardada: {name}\ny copiada al portapapeles",
        de: "Aufnahme gespeichert: {name}\nund in die Zwischenablage kopiert",
        fr: "Enregistrement sauvegardé : {name}\net copié dans le presse-papiers",
        tr: "Kayıt kaydedildi: {name}\nve panoya kopyalandı",
        tw: "錄影已儲存：{name}\n並已複製到剪貼簿",
        ko: "녹화가 저장되었습니다: {name}\n클립보드에도 복사되었습니다"
    );
    TOAST_TEXT.set(msg);
    let hi = GetModuleHandleW(null());
    let cls = wide("WinRustRecToast");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(toast_proc),
        hInstance: hi,
        lpszClassName: cls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&wc);
    let (tw, th) = (380, 56);
    let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    let hw = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        cls.as_ptr(),
        null(),
        WS_POPUP | WS_VISIBLE,
        (sw - tw) / 2,
        sh - th - 56,
        tw,
        th,
        null_mut(),
        null_mut(),
        hi,
        null(),
    );
    if !hw.is_null() {
        let corner: i32 = 2;
        let _ = DwmSetWindowAttribute(hw, 33, &corner as *const i32 as _, 4);
        SetTimer(hw, 1, 2600, None);
        let mut m: MSG = std::mem::zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

unsafe extern "system" fn toast_proc(hw: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_TIMER | WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            DestroyWindow(hw);
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(hw, &mut ps);
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(hw, &mut r);
            let bg = CreateSolidBrush(0x0022_2020);
            FillRect(dc, &r, bg);
            DeleteObject(bg);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, 0x00F4_F4F5);
            let f = CreateFontW(-13, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide("Segoe UI").as_ptr());
            let of = SelectObject(dc, f);
            let txt = TOAST_TEXT.with_borrow(|s| wide(s));
            let mut tr = RECT { left: 14, top: 8, right: r.right - 14, bottom: r.bottom - 8 };
            DrawTextW(dc, txt.as_ptr(), -1, &mut tr, DT_CENTER | DT_VCENTER | DT_WORDBREAK);
            SelectObject(dc, of);
            DeleteObject(f);
            EndPaint(hw, &ps);
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hw, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_rect_expands_tiny_and_clamps_to_screen() {
        let screen = (0, 0, 1920, 1080);
        assert_eq!(
            normalize_rect(RECT { left: 10, top: 20, right: 211, bottom: 121 }, screen),
            Some((10, 20, 200, 100))
        );
        assert_eq!(
            normalize_rect(RECT { left: 100, top: 100, right: 120, bottom: 120 }, screen),
            Some((78, 78, 64, 64))
        );
        assert_eq!(
            normalize_rect(RECT { left: 2, top: 2, right: 22, bottom: 22 }, screen),
            Some((0, 0, 64, 64))
        );
        assert_eq!(normalize_rect(RECT { left: 0, top: 0, right: 10, bottom: 10 }, screen), None);
    }

    #[test]
    fn pan_step_stays_still_inside_region() {
        let bounds = (0, 0, 1520, 780);
        let mut recentering = false;
        assert_eq!(pan_step((200.0, 150.0), (400, 300), (350, 280), bounds, 6.5, 1.0 / 30.0, &mut recentering), (200.0, 150.0));
        assert!(!recentering);
        assert_eq!(pan_step((200.0, 150.0), (400, 300), (200, 150), bounds, 6.5, 1.0 / 30.0, &mut recentering), (200.0, 150.0));
        assert_eq!(pan_step((200.0, 150.0), (400, 300), (600, 450), bounds, 6.5, 1.0 / 30.0, &mut recentering), (200.0, 150.0));
        assert!(!recentering);
    }

    #[test]
    fn pan_step_recenters_on_cursor_and_clamps() {
        let bounds = (0, 0, 1520, 780);
        let mut recentering = false;
        let mut cam = pan_step((200.0, 150.0), (400, 300), (640, 250), bounds, 6.5, 1.0 / 30.0, &mut recentering);
        assert!(recentering);
        assert!(cam.0 > 200.0 && cam.0 < 440.0, "expected smooth glide toward center, got {}", cam.0);
        assert!(cam.1 < 150.0 && cam.1 > 100.0, "expected smooth glide toward center y, got {}", cam.1);

        for _ in 0..90 {
            cam = pan_step(cam, (400, 300), (640, 250), bounds, 6.5, 1.0 / 30.0, &mut recentering);
        }
        assert!(!recentering, "should lock still once centered");
        assert!((cam.0 - 440.0).abs() < 1.0 && (cam.1 - 100.0).abs() < 1.0, "expected centered at (440, 100), got {cam:?}");

        let settled = cam;
        assert_eq!(pan_step(cam, (400, 300), (500, 200), bounds, 6.5, 1.0 / 30.0, &mut recentering), settled);
        assert!(!recentering);

        let mut edge_cam = (1400.0, 700.0);
        for _ in 0..60 {
            edge_cam = pan_step(edge_cam, (400, 300), (2500, 1500), bounds, 18.0, 1.0 / 30.0, &mut recentering);
        }
        assert_eq!(edge_cam, (1520.0, 780.0));
        assert!(!recentering);
    }

    #[test]
    fn mf_sink_writer_encodes_min_64x64_without_crash() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            assert!(MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok());
            let tmp = std::env::temp_dir().join("winrust_rec_plugin_64x64_test.mp4");
            let path_w: Vec<u16> = tmp.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
            let (writer, idx) = setup_sink_writer(&path_w, MIN_REC_DIM as u32, MIN_REC_DIM as u32)
                .expect("64x64 H.264 sink writer must initialize cleanly");
            let frame_bytes = (MIN_REC_DIM as usize) * (MIN_REC_DIM as usize) * 4;
            for i in 0..3i64 {
                let buf = MFCreateMemoryBuffer(frame_bytes as u32).unwrap();
                let mut dst: *mut u8 = null_mut();
                buf.Lock(&mut dst, None, None).unwrap();
                std::ptr::write_bytes(dst, 0x40, frame_bytes);
                buf.Unlock().unwrap();
                buf.SetCurrentLength(frame_bytes as u32).unwrap();
                let sample = MFCreateSample().unwrap();
                sample.AddBuffer(&buf).unwrap();
                sample.SetSampleTime(i * FRAME_DUR_100NS).unwrap();
                sample.SetSampleDuration(FRAME_DUR_100NS).unwrap();
                writer.WriteSample(idx, &sample).unwrap();
            }
            writer.Finalize().expect("64x64 H.264 finalize must succeed");
            drop(writer);
            let _ = MFShutdown();
            CoUninitialize();
            let sz = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
            let _ = std::fs::remove_file(&tmp);
            assert!(sz > 0, "expected non-empty mp4 file");
        }
    }

    #[test]
    fn formats_timer_mmss() {
        assert_eq!(format_mmss(0), "00:00");
        assert_eq!(format_mmss(5), "00:05");
        assert_eq!(format_mmss(65), "01:05");
    }
}
