//! topbar: status (split out of main.rs; shares its items through `super::*`).
use super::*;

thread_local! {
    static AUDIO_EN: RefCell<Option<IMMDeviceEnumerator>> = const { RefCell::new(None) }; // created once
    pub(crate) static OUTPUT_NAME: RefCell<String> = const { RefCell::new(String::new()) };
    static EP_ID: RefCell<String> = const { RefCell::new(String::new()) }; // id of the device EP belongs to
}

/// The volume control of the device that plays now. The default device changes after logon (Bluetooth headphones
/// connect, HDMI audio wakes up): a cached endpoint of the old one keeps answering, so the bar showed and changed the
/// speakers' volume while the sound came from the headset. The default's id is compared on every call (cheap).
pub(crate) unsafe fn endpoint() -> Option<IAudioEndpointVolume> {
    let en = AUDIO_EN.with_borrow_mut(|en| {
        if en.is_none() {
            *en = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok();
        }
        en.clone()
    })?;
    let Ok(dev) = en.GetDefaultAudioEndpoint(eRender, eConsole) else {
        AUDIO_EN.set(None); // audio service restarted: a new enumerator next time
        EP.set(None);
        OUTPUT_NAME.set(String::new());
        return None;
    };
    let id = winrust_common::audio::dev_id(&dev)?;
    if EP_ID.with_borrow(|cur| *cur != id) || EP.with_borrow(Option::is_none) {
        EP.set(dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok());
        OUTPUT_NAME.set(winrust_common::audio::dev_name(&dev));
        EP_ID.set(id);
    }
    EP.with_borrow(Clone::clone)
}

pub(crate) unsafe fn read_volume() {
    let v = endpoint().and_then(|e| Some(((e.GetMasterVolumeLevelScalar().ok()? * 100.0).round() as i32, e.GetMute().ok()?.as_bool())));
    if v.is_none() {
        EP.set(None); // device gone: look the endpoint up again next time
    }
    VOL.set(v.unwrap_or((-1, false)));
}

pub(crate) unsafe fn set_volume(v: i32) {
    if let Some(e) = endpoint() {
        let _ = e.SetMasterVolumeLevelScalar(v.clamp(0, 100) as f32 / 100.0, null());
        let _ = e.SetMute(v <= 0, null()); // some drivers still play at 0 (#340)
        read_volume();
    }
}

pub(crate) unsafe fn add_volume(delta: i32) {
    if let Some(e) = endpoint() {
        // from the device itself, not the last poll: it may be up to a second old or from the previous device
        let now = e.GetMasterVolumeLevelScalar().map(|f| (f * 100.0).round() as i32).unwrap_or(VOL.get().0);
        let v = (now.max(0) + delta).clamp(0, 100);
        let _ = e.SetMasterVolumeLevelScalar(v as f32 / 100.0, null());
        let _ = e.SetMute(v == 0, null());
        read_volume();
    }
}

pub(crate) unsafe fn toggle_mute() {
    if let Some(e) = endpoint() {
        let muted = e.GetMute().map(|m| m.as_bool()).unwrap_or(VOL.get().1);
        let _ = e.SetMute(!muted, null());
        read_volume();
    }
}

static WIFI_Q: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static INET_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static WIFI_TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<()>> = std::sync::OnceLock::new();

pub(crate) fn sync_wifi_cache() {
    WIFI.set(WIFI_Q.load(Relaxed));
    INET.set(INET_OK.load(Relaxed));
}

fn wifi_worker() -> &'static std::sync::mpsc::SyncSender<()> {
    WIFI_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        thread::spawn(move || unsafe {
            let mut h: HANDLE = null_mut();
            while rx.recv().is_ok() {
                let mut q = -1;
                if h.is_null() {
                    let mut ver = 0u32;
                    if !winrust_common::wlan_api() || WlanOpenHandle(2, null(), &mut ver, &mut h) != 0 {
                        h = null_mut();
                    }
                }
                if !h.is_null() {
                    let mut list: *mut WLAN_INTERFACE_INFO_LIST = null_mut();
                    if WlanEnumInterfaces(h, null(), &mut list) != 0 {
                        WlanCloseHandle(h, null()); // stale handle (service restarted): reopen next time
                        h = null_mut();
                    } else {
                        let l = &*list;
                        for i in 0..l.dwNumberOfItems as usize {
                            let ifc = &*l.InterfaceInfo.as_ptr().add(i);
                            let (mut size, mut data) = (0u32, null_mut());
                            if ifc.isState != wlan_interface_state_connected {
                                continue;
                            }
                            if WlanQueryInterface(h, &ifc.InterfaceGuid, wlan_intf_opcode_current_connection, null(), &mut size, &mut data, null_mut()) == 0 {
                                q = (*(data as *const WLAN_CONNECTION_ATTRIBUTES)).wlanAssociationAttributes.wlanSignalQuality as i32;
                                WlanFreeMemory(data);
                            } else {
                                // the details need the location permission (Windows 11 24H2): still Wi-Fi, never "cable" (#174)
                                q = q.max(100);
                            }
                        }
                        WlanFreeMemory(list as *const _);
                    }
                }
                // Windows' own verdict (the same one its tray icon shows): a connection without internet is not "online"
                use windows_sys::Win32::{Foundation::FARPROC, Networking::WinSock::{NL_NETWORK_CONNECTIVITY_HINT, NetworkConnectivityLevelHintConstrainedInternetAccess, NetworkConnectivityLevelHintInternetAccess}};
                type Hint = unsafe extern "system" fn(*mut NL_NETWORK_CONNECTIVITY_HINT) -> u32;
                // looked up at run time: before Windows 10 2004 a static import stops the whole bar from loading (#318)
                static HINT: std::sync::OnceLock<FARPROC> = std::sync::OnceLock::new();
                let get = *HINT.get_or_init(|| GetProcAddress(LoadLibraryW(wide("iphlpapi.dll").as_ptr()), c"GetNetworkConnectivityHint".as_ptr().cast()));
                let mut hint: NL_NETWORK_CONNECTIVITY_HINT = zeroed();
                // a failed call (old Windows) counts as online: never show "no internet" on a guess
                let online = get.is_none_or(|f| std::mem::transmute::<_, Hint>(f)(&mut hint) != 0) || {
                    let lvl = hint.ConnectivityLevel;
                    lvl == NetworkConnectivityLevelHintInternetAccess || lvl == NetworkConnectivityLevelHintConstrainedInternetAccess
                };
                let prev_q = WIFI_Q.swap(q, Relaxed);
                let prev_ok = INET_OK.swap(online, Relaxed);
                if prev_q != q || prev_ok != online {
                    let bar = BAR.load(Relaxed) as HWND;
                    if !bar.is_null() {
                        PostMessageW(bar, crate::WIFI_READY, 0, 0);
                    }
                }
            }
        });
        tx
    })
}

pub(crate) unsafe fn read_wifi() {
    sync_wifi_cache();
    let _ = wifi_worker().try_send(());
}

/// What the network icon shows.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Link {
    Wifi(i32),      // on wifi with internet, signal 0..100
    NoInternet(i32), // on wifi, but no way out
    Cable,          // internet over ethernet
    Offline,        // no connection at all
}

pub(crate) fn net() -> Link {
    match (WIFI.get(), INET.get()) {
        (q, true) if q >= 0 => Link::Wifi(q),
        (q, false) if q >= 0 => Link::NoInternet(q),
        (_, true) => Link::Cable,
        _ => Link::Offline,
    }
}

/// Wi-Fi arcs lit for a signal of `q` percent: 1..3.
pub(crate) fn arcs_lit(q: i32) -> i32 {
    if q >= 67 { 3 } else if q >= 34 { 2 } else { 1 }
}

/// The Wi-Fi symbol drawn with anti-aliased arcs: `lit` of the 3 arcs in `on`, the rest in `off`, centered on (cx, cy),
/// `s` px tall. `mark`: 0 none, 1 a cross (not connected), 2 an exclamation mark (connected, no internet).
pub(crate) unsafe fn wifi_glyph(dc: HDC, cx: i32, cy: i32, s: i32, lit: i32, on: u32, off: u32, mark: u8) {
    let mut g: *mut GpGraphics = null_mut();
    if GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    let argb = |c: u32| 0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255);
    let pen = |c: u32, w: f32| {
        let mut p: *mut GpPen = null_mut();
        GdipCreatePen1(argb(c), w, UnitPixel, &mut p);
        GdipSetPenStartCap(p, LineCapRound);
        GdipSetPenEndCap(p, LineCapRound);
        p
    };
    let (sf, w) = (s as f32, (s as f32 * 0.12).max(1.6));
    let (bx, by) = (cx as f32, cy as f32 + sf * 0.36); // the point the arcs radiate from
    for i in 0..3 {
        let r = sf * (0.30 + 0.25 * i as f32);
        let p = pen(if i < lit { on } else { off }, w);
        GdipDrawArc(g, p, bx - r, by - r, 2.0 * r, 2.0 * r, 225.0, 90.0);
        GdipDeletePen(p);
    }
    let mut br: *mut GpSolidFill = null_mut();
    GdipCreateSolidFill(argb(if lit > 0 { on } else { off }), &mut br);
    GdipFillEllipse(g, br as *mut GpBrush, bx - w * 0.9, by - w * 0.9, w * 1.8, w * 1.8);
    GdipDeleteBrush(br as *mut GpBrush);
    // the mark sits at the lower right, on a cut-out of the background so it stays readable over the arcs
    let (mx, my, mr) = (bx + sf * 0.42, by - sf * 0.08, sf * 0.26);
    if mark > 0 {
        let mut bg: *mut GpSolidFill = null_mut();
        GdipCreateSolidFill(argb(pal().bg), &mut bg);
        GdipFillEllipse(g, bg as *mut GpBrush, mx - mr, my - mr, 2.0 * mr, 2.0 * mr);
        GdipDeleteBrush(bg as *mut GpBrush);
        let c = if mark == 1 { on } else { WARN };
        let p = pen(c, (w * 0.8).max(1.4));
        let d = mr * 0.5;
        if mark == 1 {
            GdipDrawLine(g, p, mx - d, my - d, mx + d, my + d);
            GdipDrawLine(g, p, mx + d, my - d, mx - d, my + d);
        } else {
            GdipDrawLine(g, p, mx, my - d * 1.2, mx, my + d * 0.2);
            GdipDrawLine(g, p, mx, my + d * 0.95, mx, my + d * 1.0);
        }
        GdipDeletePen(p);
    }
    GdipDeleteGraphics(g);
}

/// Hover key of the tray chevron's turn.
pub(crate) const TF_KEY: i32 = -13;

/// A chevron of half-width `s` around (cx, cy), drawn with round line ends; `deg` 0 points up, 180 down.
pub(crate) unsafe fn chevron(dc: HDC, cx: i32, cy: i32, s: i32, deg: f32, c: u32) {
    let mut g: *mut GpGraphics = null_mut();
    if GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    let mut p: *mut GpPen = null_mut();
    GdipCreatePen1(0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255), (s as f32 * 0.32).max(1.4), UnitPixel, &mut p);
    GdipSetPenStartCap(p, LineCapRound);
    GdipSetPenEndCap(p, LineCapRound);
    let (sn, cs) = deg.to_radians().sin_cos();
    let pt = |x: f32, y: f32| (cx as f32 + x * cs - y * sn, cy as f32 + x * sn + y * cs);
    let (sf, h) = (s as f32, s as f32 * 0.5);
    let (a, b, d) = (pt(-sf, h), pt(0.0, -h), pt(sf, h));
    GdipDrawLine(g, p, a.0, a.1, b.0, b.1);
    GdipDrawLine(g, p, b.0, b.1, d.0, d.1);
    GdipDeletePen(p);
    GdipDeleteGraphics(g);
}

/// The network icon of the bar and the panels, for the current state.
pub(crate) unsafe fn net_icon(dc: HDC, cx: i32, cy: i32, s: i32, f_glyph: HFONT) {
    let (on, off) = (pal().text, mix(pal().dim, pal().bg, 0.45));
    match net() {
        Link::Wifi(q) => wifi_glyph(dc, cx, cy, s, arcs_lit(q), on, off, 0),
        Link::NoInternet(q) => wifi_glyph(dc, cx, cy, s, arcs_lit(q), mix(on, pal().bg, 0.3), off, 2),
        Link::Offline => wifi_glyph(dc, cx, cy, s, 0, on, mix(pal().dim, pal().bg, 0.2), 1),
        Link::Cable => {
            SelectObject(dc, f_glyph);
            text(dc, "\u{E839}", RECT { left: cx - s, top: cy - s, right: cx + s, bottom: cy + s }, on, DT_CENTER);
        }
    }
}
