//! Win+Shift+R: native short region video recorder (30 fps H.264 `.mp4` via Windows Media Foundation).
//! Zero external binaries (no ffmpeg). Draws a click-through 2 px red frame *outside* the capture region
//! plus a tiny floating `● 00:00 | ◎ | ■` pill (optional smooth cursor-follow camera pan when the cursor
//! leaves the capture region). Press Win+Shift+R again or click `■` to stop (auto-stops at 60 s).
//! Saves to `Videos\Captures\Recording YYYY-MM-DD HH-MM-SS.mp4` and puts the file on the clipboard (CF_HDROP)
//! so Ctrl+V pastes the video directly into Telegram, Discord, Explorer, or GitHub.
use std::{
    cell::Cell,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSinkWriter, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFCreateSinkWriterFromURL, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown,
    MFStartup, MFVideoFormat_H264, MFVideoFormat_RGB32, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::PCWSTR;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        SystemInformation::GetLocalTime,
    },
    UI::WindowsAndMessaging::*,
};

const FPS: u32 = 30;
const MAX_SECS: u64 = 60;
const FRAME_DUR_100NS: i64 = 10_000_000 / FPS as i64;
const BORDER_PX: i32 = 2;
/// Minimum width/height for Media Foundation H.264 encoder (smaller frames crash `mfh264enc.dll` on Win11).
const MIN_REC_DIM: i32 = 64;
const KEY_COLOR: u32 = 0x00FF_00FF; // magenta colorkey for click-through hollow border
const PILL_W: i32 = 138;
const PILL_H: i32 = 28;
const FOLLOW_BTN_L: i32 = 79;
const FOLLOW_BTN_R: i32 = 109;

/// File name of the last saved recording, read by `rec_notice` on the bar thread.
pub static DONE: Mutex<Option<String>> = Mutex::new(None);
static RECORDING: AtomicBool = AtomicBool::new(false);
static STOP_REQ: AtomicBool = AtomicBool::new(false);
static ELAPSED_SECS: AtomicU32 = AtomicU32::new(0);
static FOLLOW_ON: AtomicBool = AtomicBool::new(false);
static CUR_X: AtomicI32 = AtomicI32::new(0);
static CUR_Y: AtomicI32 = AtomicI32::new(0);
static PILL_L: AtomicI32 = AtomicI32::new(0);
static PILL_T: AtomicI32 = AtomicI32::new(0);
static PILL_R: AtomicI32 = AtomicI32::new(0);
static PILL_B: AtomicI32 = AtomicI32::new(0);

thread_local! {
    static BORDER_HWND: Cell<HWND> = const { Cell::new(null_mut()) };
    static LAST_BORDER_POS: Cell<(i32, i32)> = const { Cell::new((i32::MIN, i32::MIN)) };
    static LAST_PILL_STATE: Cell<(u32, bool)> = const { Cell::new((u32::MAX, false)) };
}

/// Hotkey entry point: starts region selection when idle, or stops active recording immediately.
pub fn toggle() {
    if RECORDING.load(Relaxed) {
        STOP_REQ.store(true, Relaxed);
    } else {
        super::clip::start_record();
    }
}

/// Returns physical virtual-screen bounds `(vx, vy, vw, vh)`.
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

fn follow_speed_k(mode: u32) -> f32 {
    match mode {
        1 => 11.0,
        2 => 18.0,
        _ => 6.5,
    }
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

fn format_mmss(secs: u32) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

/// Starts recording the given physical-pixel screen rectangle on a worker thread.
pub fn begin(r: RECT) {
    let vbounds = unsafe {
        windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(-4isize as _);
        virtual_bounds()
    };
    let Some((rx, ry, rw, rh)) = normalize_rect(r, vbounds) else { return };
    if RECORDING.swap(true, Relaxed) {
        return;
    }
    STOP_REQ.store(false, Relaxed);
    ELAPSED_SECS.store(0, Relaxed);
    FOLLOW_ON.store(super::opt(super::Opt::RecFollow) != 0, Relaxed);
    CUR_X.store(rx, Relaxed);
    CUR_Y.store(ry, Relaxed);
    PILL_L.store(i32::MIN, Relaxed);
    PILL_T.store(i32::MIN, Relaxed);
    PILL_R.store(i32::MIN, Relaxed);
    PILL_B.store(i32::MIN, Relaxed);

    // Spawn overlay UI thread (hollow red border outside capture rect + tiny stop/follow pill)
    let ui_thread = std::thread::spawn(move || unsafe { run_overlay(rx, ry, rw, rh, vbounds) });

    // Spawn capture + Media Foundation H.264 encoding thread
    std::thread::spawn(move || {
        let saved = unsafe { capture_mp4(rx, ry, rw, rh, vbounds) };
        STOP_REQ.store(true, Relaxed);
        let _ = ui_thread.join();
        RECORDING.store(false, Relaxed);
        if let Some((path, name)) = saved {
            unsafe { copy_file_to_clipboard(&path) };
            if let Ok(mut d) = DONE.lock() {
                *d = Some(name);
            }
            let bar = super::BAR.load(Relaxed) as HWND;
            if !bar.is_null() {
                unsafe { PostMessageW(bar, super::SNIP, 4, 0) };
            }
        }
    });
}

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

/// Copies a saved file path to the Windows clipboard as `CF_HDROP` so Ctrl+V pastes the file directly.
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

/// Draws the live mouse cursor onto the captured frame if it lies inside the recorded rectangle.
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

unsafe fn setup_sink_writer(path_w: &[u16], w: u32, h: u32) -> windows::core::Result<(IMFSinkWriter, u32)> {
    let writer: IMFSinkWriter = MFCreateSinkWriterFromURL(PCWSTR(path_w.as_ptr()), None, None)?;

    let out_type: IMFMediaType = MFCreateMediaType()?;
    out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    // Scale bitrate gently with frame area (350 kbps–6 Mbps) so tiny clips don't overflow H.264 rate control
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
    // Positive stride = top-down RGB32 matching biHeight = -h
    in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, w * 4)?;
    writer.SetInputMediaType(stream_idx, &in_type, None)?;

    writer.BeginWriting()?;
    Ok((writer, stream_idx))
}

unsafe fn capture_mp4(
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    vbounds: (i32, i32, i32, i32),
) -> Option<(PathBuf, String)> {
    windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(-4isize as _);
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
        biHeight: -rh, // top-down BGRA matching MF_MT_DEFAULT_STRIDE = +rw * 4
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
                    // Pause panning while cursor hovers the floating pill so clicking Stop/Follow never jerks the frame
                    let over_pill = pt.x >= PILL_L.load(Relaxed) - 4
                        && pt.x <= PILL_R.load(Relaxed) + 4
                        && pt.y >= PILL_T.load(Relaxed) - 4
                        && pt.y <= PILL_B.load(Relaxed) + 4;
                    if !over_pill {
                        let speed_k = follow_speed_k(super::opt(super::Opt::RecFollowSpeed));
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

            BitBlt(mem, 0, 0, rw, rh, scr, cur_x, cur_y, SRCCOPY | 0x4000_0000); // CAPTUREBLT: includes Acrylic & overlays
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

/// Overlay thread: draws a click-through 2 px red frame *outside* the capture region and a small floating `● 00:00 | ◎ | ■` pill.
unsafe fn run_overlay(rx: i32, ry: i32, rw: i32, rh: i32, vbounds: (i32, i32, i32, i32)) {
    windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(-4isize as _);
    let hi = GetModuleHandleW(null());

    // 1. Hollow click-through red border strictly outside [rx..rx+rw, ry..ry+rh]
    let bcls = super::wide("WinRustRecBorder");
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
        // Keep the red frame visible on screen while hiding it completely from BitBlt/DWM capture
        let _ = SetWindowDisplayAffinity(bhw, WDA_EXCLUDEFROMCAPTURE);
        SetLayeredWindowAttributes(bhw, KEY_COLOR, 255, LWA_COLORKEY);
        InvalidateRect(bhw, null(), 0);
    }
    BORDER_HWND.with(|c| c.set(bhw));
    LAST_BORDER_POS.with(|c| c.set((rx, ry)));
    LAST_PILL_STATE.with(|c| c.set((u32::MAX, !FOLLOW_ON.load(Relaxed))));

    // 2. Small floating control pill positioned just outside the recording rectangle
    let pcls = super::wide("WinRustRecPill");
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
        let _ = windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(phw, 33, &corner as *const i32 as _, 4);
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
            let red = CreateSolidBrush(0x003A_3AE6); // crisp crimson red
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
        WM_TIMER => {
            if STOP_REQ.load(Relaxed) {
                DestroyWindow(hw);
                return 0;
            }
            // Move hollow red border smoothly in lockstep with cursor-follow camera
            let (cx, cy) = (CUR_X.load(Relaxed), CUR_Y.load(Relaxed));
            let prev = LAST_BORDER_POS.with(|c| c.get());
            if prev != (cx, cy) {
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
            // Only repaint the pill when the displayed second or follow state changes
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
            let f = CreateFontW(-13, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, super::wide("Segoe UI").as_ptr());
            let of = SelectObject(dc, f);
            let txt = super::wide(&format_mmss(ELAPSED_SECS.load(Relaxed)));
            let mut tr = RECT { left: 26, top: 0, right: FOLLOW_BTN_L - 2, bottom: r.bottom };
            DrawTextW(dc, txt.as_ptr(), -1, &mut tr, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            SelectObject(dc, of);
            DeleteObject(f);

            // Subtle 1 px hairlines flanking the live cursor-follow toggle
            let sep_b = CreateSolidBrush(0x0033_3131);
            FillRect(dc, &RECT { left: FOLLOW_BTN_L - 1, top: 6, right: FOLLOW_BTN_L, bottom: r.bottom - 6 }, sep_b);
            FillRect(dc, &RECT { left: FOLLOW_BTN_R, top: 6, right: FOLLOW_BTN_R + 1, bottom: r.bottom - 6 }, sep_b);
            DeleteObject(sep_b);

            // Live cursor-follow target button [◎] (center at x = 94, y = 14)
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
            let icon_col = if follow { 0x00FA_A560 } else { 0x008A_8A94 }; // Win11 sky-blue when active, muted grey when off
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

            // White stop square ■ on the right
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

/// Shows a confirmation toast above the bar after a recording is saved.
pub(crate) unsafe fn notice(bar: HWND) {
    let name = DONE.lock().ok().and_then(|mut d| d.take()).unwrap_or_default();
    if name.is_empty() {
        return;
    }
    super::KillTimer(bar, 2);
    super::show_tip(
        tf!(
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
        ),
        GetSystemMetrics(SM_CXSCREEN) / 2,
    );
    super::SetTimer(bar, 6, 3000, None);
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
        // Very small selection (20x20) safely expands to 64x64 around its center so H.264 MFT never crashes
        assert_eq!(
            normalize_rect(RECT { left: 100, top: 100, right: 120, bottom: 120 }, screen),
            Some((78, 78, 64, 64))
        );
        // Tiny selection near screen edge stays inside screen bounds
        assert_eq!(
            normalize_rect(RECT { left: 2, top: 2, right: 22, bottom: 22 }, screen),
            Some((0, 0, 64, 64))
        );
        // Accidental micro-click (<16 px) is ignored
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
        // Cursor steps just outside [200..600, 150..450] to (640, 250) -> latches recentering toward center (440, 100)
        let mut cam = pan_step((200.0, 150.0), (400, 300), (640, 250), bounds, 6.5, 1.0 / 30.0, &mut recentering);
        assert!(recentering);
        assert!(cam.0 > 200.0 && cam.0 < 440.0, "expected smooth glide toward center, got {}", cam.0);
        assert!(cam.1 < 150.0 && cam.1 > 100.0, "expected smooth glide toward center y, got {}", cam.1);

        // Even once the cursor is back inside the moving box, camera keeps gliding until cursor sits in the center
        for _ in 0..90 {
            cam = pan_step(cam, (400, 300), (640, 250), bounds, 6.5, 1.0 / 30.0, &mut recentering);
        }
        assert!(!recentering, "should lock still once centered");
        assert!((cam.0 - 440.0).abs() < 1.0 && (cam.1 - 100.0).abs() < 1.0, "expected centered at (440, 100), got {cam:?}");

        // Moving cursor around inside the centered frame keeps camera locked still
        let settled = cam;
        assert_eq!(pan_step(cam, (400, 300), (500, 200), bounds, 6.5, 1.0 / 30.0, &mut recentering), settled);
        assert!(!recentering);

        // Cursor beyond screen edge -> clamped to bounds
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
            let tmp = std::env::temp_dir().join("winrust_rec_64x64_test.mp4");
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
