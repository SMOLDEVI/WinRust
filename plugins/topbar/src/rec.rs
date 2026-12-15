//! Win+Shift+R: native short region video recorder (30 fps H.264 `.mp4` via Windows Media Foundation).
//! Zero external binaries (no ffmpeg). Draws a click-through 2 px red frame *outside* the capture region
//! plus a tiny floating `● 00:00  ■` stop pill. Press Win+Shift+R again or click `■` to stop (auto-stops at 60 s).
//! Saves to `Videos\Captures\Recording YYYY-MM-DD HH-MM-SS.mp4` and puts the file on the clipboard (CF_HDROP)
//! so Ctrl+V pastes the video directly into Telegram, Discord, Explorer, or GitHub.
use std::{
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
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
const KEY_COLOR: u32 = 0x00FF_00FF; // magenta colorkey for click-through hollow border

/// File name of the last saved recording, read by `rec_notice` on the bar thread.
pub static DONE: Mutex<Option<String>> = Mutex::new(None);
static RECORDING: AtomicBool = AtomicBool::new(false);
static STOP_REQ: AtomicBool = AtomicBool::new(false);
static ELAPSED_SECS: AtomicU32 = AtomicU32::new(0);

pub fn is_recording() -> bool {
    RECORDING.load(Relaxed)
}

/// Hotkey entry point: starts region selection when idle, or stops active recording immediately.
pub fn toggle() {
    if RECORDING.load(Relaxed) {
        STOP_REQ.store(true, Relaxed);
    } else {
        super::clip::start_record();
    }
}

/// Aligns capture dimensions to even numbers (required by H.264) with a safe minimum.
fn even_dims(r: RECT) -> Option<(i32, i32, i32, i32)> {
    let w = (r.right - r.left) & !1;
    let h = (r.bottom - r.top) & !1;
    (w >= 16 && h >= 16).then_some((r.left, r.top, w, h))
}

fn format_mmss(secs: u32) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

/// Starts recording the given physical-pixel screen rectangle on a worker thread.
pub fn begin(r: RECT) {
    let Some((rx, ry, rw, rh)) = even_dims(r) else { return };
    if RECORDING.swap(true, Relaxed) {
        return;
    }
    STOP_REQ.store(false, Relaxed);
    ELAPSED_SECS.store(0, Relaxed);

    // Spawn overlay UI thread (hollow red border outside capture rect + tiny stop pill)
    let ui_thread = std::thread::spawn(move || unsafe { run_overlay(rx, ry, rw, rh) });

    // Spawn capture + Media Foundation H.264 encoding thread
    std::thread::spawn(move || {
        let saved = unsafe { capture_mp4(rx, ry, rw, rh) };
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
    // Scale bitrate gently with frame area (2.5–6 Mbps) so small clips stay light and crisp
    let pixels = (w as u64) * (h as u64);
    let bitrate = ((pixels * 6).clamp(2_000_000, 6_000_000)) as u32;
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

unsafe fn capture_mp4(rx: i32, ry: i32, rw: i32, rh: i32) -> Option<(PathBuf, String)> {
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
    let mut frames_written = 0u32;
    let frame_period = Duration::from_nanos(1_000_000_000 / FPS as u64);

    if !bmp.is_null() && !bits.is_null() {
        while !STOP_REQ.load(Relaxed) {
            let elapsed = started.elapsed();
            if elapsed.as_secs() >= MAX_SECS {
                break;
            }
            ELAPSED_SECS.store(elapsed.as_secs() as u32, Relaxed);

            BitBlt(mem, 0, 0, rw, rh, scr, rx, ry, SRCCOPY | 0x4000_0000); // CAPTUREBLT: includes Acrylic & overlays
            draw_cursor(mem, rx, ry);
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

/// Overlay thread: draws a click-through 2 px red frame *outside* the capture region and a small floating `● 00:00  ■` pill.
unsafe fn run_overlay(rx: i32, ry: i32, rw: i32, rh: i32) {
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
        SetLayeredWindowAttributes(bhw, KEY_COLOR, 255, LWA_COLORKEY);
        InvalidateRect(bhw, null(), 0);
    }

    // 2. Small floating stop pill positioned just outside the recording rectangle
    let pcls = super::wide("WinRustRecPill");
    let pwc = WNDCLASSW {
        lpfnWndProc: Some(pill_proc),
        hInstance: hi,
        hCursor: LoadCursorW(null_mut(), IDC_HAND),
        lpszClassName: pcls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&pwc);
    let (pw, ph) = (112, 28);
    let sh = GetSystemMetrics(SM_CYSCREEN);
    let py = if by - ph - 6 >= 4 { by - ph - 6 } else if by + bh + 6 + ph <= sh { by + bh + 6 } else { 8 };
    let px = (rx + rw - pw).max(8);
    let phw = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        pcls.as_ptr(),
        null(),
        WS_POPUP | WS_VISIBLE,
        px,
        py,
        pw,
        ph,
        null_mut(),
        null_mut(),
        hi,
        null(),
    );
    if !phw.is_null() {
        let corner: i32 = 2; // DWMWCP_ROUND
        let _ = windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(phw, 33, &corner as *const i32 as _, 4);
        SetTimer(phw, 1, 150, None);
    }

    let mut m: MSG = std::mem::zeroed();
    while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
        TranslateMessage(&m);
        DispatchMessageW(&m);
    }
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
            } else {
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
            let mut tr = RECT { left: 26, top: 0, right: r.right - 28, bottom: r.bottom };
            DrawTextW(dc, txt.as_ptr(), -1, &mut tr, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            SelectObject(dc, of);
            DeleteObject(f);

            // White stop square ■ on the right
            let stop_b = CreateSolidBrush(0x00F4_F4F5);
            FillRect(dc, &RECT { left: r.right - 20, top: 9, right: r.right - 10, bottom: 19 }, stop_b);
            DeleteObject(stop_b);

            EndPaint(hw, &ps);
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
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
    fn even_dims_aligns_and_rejects_tiny() {
        assert_eq!(even_dims(RECT { left: 10, top: 20, right: 211, bottom: 121 }), Some((10, 20, 200, 100)));
        assert_eq!(even_dims(RECT { left: 0, top: 0, right: 10, bottom: 10 }), None);
    }

    #[test]
    fn formats_timer_mmss() {
        assert_eq!(format_mmss(0), "00:00");
        assert_eq!(format_mmss(5), "00:05");
        assert_eq!(format_mmss(65), "01:05");
    }
}
