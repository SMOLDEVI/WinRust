//! Bringing our own popup (Start, the search card) to the front with the keyboard focus. Windows refuses the foreground to a
//! process that did not get the last input: the popup then shows, but typing goes to the old window (#72). Used by topbar
//! and rs-launcher; call it on the thread that owns `h`.
//!
//! The trick used to be synthetic input: tap Alt with `SendInput`, which makes Windows treat us as the last-input process and
//! let `SetForegroundWindow` through. That keystroke lands in whichever window is in front at that moment, and Chromium-based
//! apps (Edge, Chrome, installed web apps) switch into their menu / keyboard-capture state on it. Combined with the
//! asynchronous activation `SwitchToThisWindow` performs, the injected Alt arrived while the restored window was not ready for
//! input, and Edge hung. Nothing here injects keys any more: when sharing the input queue is not enough, the window asks for
//! the foreground from inside its own message loop (`WM_FORCE`), which Windows grants without any keystroke.
use windows_sys::Win32::{
    Foundation::HWND,
    System::Threading::{AttachThreadInput, GetCurrentThreadId},
    UI::{
        Input::KeyboardAndMouse::SetFocus,
        WindowsAndMessaging::{
            AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, HWND_TOP, IsHungAppWindow, SMTO_ABORTIFHUNG, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_RESTORE, SendMessageTimeoutW, SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync, SwitchToThisWindow,
        },
    },
};

/// Sent to a window of ours: take the foreground from inside its own message loop. Only our own windows understand it.
pub const WM_FORCE: u32 = 0x0400 + 0x51; // WM_APP + 0x51

pub fn force(h: HWND) {
    if h.is_null() {
        return;
    }
    unsafe {
        let me = GetCurrentThreadId();
        let same_thread = GetWindowThreadProcessId(h, std::ptr::null_mut()) == me;
        if !same_thread && IsHungAppWindow(h) != 0 {
            return;
        }
        // a click on our own window already gives us the right; attaching while its button is down would hand it back
        if SetForegroundWindow(h) != 0 && GetForegroundWindow() == h {
            if same_thread {
                SetFocus(h);
            }
            return;
        }
        // 1) share the input queue of the foreground thread for a moment: while attached we may set the foreground
        let fg = GetForegroundWindow();
        let ft = if !fg.is_null() && IsHungAppWindow(fg) == 0 {
            GetWindowThreadProcessId(fg, std::ptr::null_mut())
        } else {
            0
        };
        let attach = ft != 0 && ft != me && AttachThreadInput(me, ft, 1) != 0;
        if same_thread {
            BringWindowToTop(h);
        } else {
            SetWindowPos(h, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
        }
        SetForegroundWindow(h);
        if attach {
            AttachThreadInput(me, ft, 0);
        }
        if GetForegroundWindow() == h {
            if same_thread {
                SetFocus(h); // detaching drops this thread's keyboard focus; without it the window gets no typing
            }
            return;
        }
        // 2) still not in front (an elevated window, a fullscreen app): a window of ours asks for it itself
        if same_thread {
            let mut r: usize = 0;
            SendMessageTimeoutW(h, WM_FORCE, 0, 0, SMTO_ABORTIFHUNG, 60, &mut r);
            SetFocus(h);
        }
    }
}

/// Restores a minimized window and brings it to the front without blocking the caller's message loop.
/// When `topbar` owns `Shell_TrayWnd`/`TaskbandHWND`, synchronous `ShowWindow` or sleeping here deadlocks if the target
/// app sends a synchronous taskbar message (e.g. `ITaskbarList3`) while restoring.
pub fn force_restore(h: HWND) {
    if h.is_null() {
        return;
    }
    unsafe {
        let me = GetCurrentThreadId();
        let mut pid = 0u32;
        let tid = GetWindowThreadProcessId(h, &mut pid);
        if tid == me {
            ShowWindow(h, SW_RESTORE);
            force(h);
            return;
        }
        if IsHungAppWindow(h) != 0 {
            return;
        }
        ShowWindowAsync(h, SW_RESTORE);
        SwitchToThisWindow(h, 1);
        if pid != 0 {
            AllowSetForegroundWindow(pid);
        }
        if GetForegroundWindow() != h {
            force(h);
        }
    }
}

/// The receiving side of `WM_FORCE`, for a window proc: take the foreground, then let the caller continue.
pub fn take_foreground(h: HWND) {
    unsafe {
        SetForegroundWindow(h);
        BringWindowToTop(h);
        SetFocus(h);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wm_force_is_a_private_message() {
        assert_eq!(super::WM_FORCE, 0x0451);
    }
}
