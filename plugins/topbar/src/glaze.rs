//! Native GlazeWM v3 IPC integration (`ws://127.0.0.1:6123`) — lightweight Rust replacement for Zebar/Waybar.
//! Zero external crates: uses a tiny RFC 6455 WebSocket client over `std::net::TcpStream` + depth-aware JSON
//! extraction so nested window `hasFocus` fields inside `children` never pollute workspace state.
//!
//! Features:
//!   - Auto-detects running GlazeWM (0% idle CPU, event-driven WebSocket subscription).
//!   - Renders workspace pills (`1 2 3 ...`) with active (`hasFocus`) and secondary-monitor (`isDisplayed`) styling.
//!   - Renders tiling direction pill (`↔` / `↕`) and binding-mode / `PAUSED` badge.
//!   - Click workspace -> `command focus --workspace <name>`; wheel -> prev/next active workspace;
//!     click direction -> `command toggle-tiling-direction`; click PAUSED -> `command wm-toggle-pause`.
use super::*;
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

const GLAZE_ADDR: &str = "127.0.0.1:6123";
pub(crate) const GLAZE_DIR: i32 = -20;
pub(crate) const GLAZE_PAUSE: i32 = -21;
pub(crate) const GLAZE_WS0: i32 = -100; // workspace i uses key `GLAZE_WS0 - i as i32`

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Workspace {
    pub name: String,
    pub label: String,
    pub has_focus: bool,
    pub is_displayed: bool,
    pub mon_rect: Option<[i32; 4]>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GlazeState {
    pub connected: bool,
    pub workspaces: Vec<Workspace>,
    pub vertical: bool,
    pub paused: bool,
    pub binding_mode: String,
}

static STATE: Mutex<GlazeState> = Mutex::new(GlazeState {
    connected: false,
    workspaces: Vec::new(),
    vertical: false,
    paused: false,
    binding_mode: String::new(),
});
static STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn enabled() -> bool {
    opt(Opt::NoGlazeWm) == 0
}

pub(crate) fn state() -> GlazeState {
    if !enabled() {
        return GlazeState::default();
    }
    STATE.lock().unwrap().clone()
}

pub(crate) fn active() -> bool {
    enabled() && STATE.lock().unwrap().connected
}

/// Starts the background GlazeWM WebSocket subscriber thread once.
pub(crate) fn start() {
    if STARTED.swap(true, Relaxed) {
        return;
    }
    std::thread::spawn(ipc_loop);
}

fn repaint_bar_async() {
    let bar = BAR.load(Relaxed) as HWND;
    if !bar.is_null() {
        unsafe { InvalidateRect(bar, null(), 0) };
    }
    unsafe { second::invalidate() };
}

// ---------------------------------------------------------------------------
// Minimal RFC 6455 WebSocket client over std::net::TcpStream
// ---------------------------------------------------------------------------

fn ws_connect() -> Option<TcpStream> {
    let addr: SocketAddr = GLAZE_ADDR.parse().ok()?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let req = concat!(
        "GET / HTTP/1.1\r\n",
        "Host: 127.0.0.1:6123\r\n",
        "Upgrade: websocket\r\n",
        "Connection: Upgrade\r\n",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
        "Sec-WebSocket-Version: 13\r\n\r\n"
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut hdr = Vec::with_capacity(256);
    let mut b = [0u8; 1];
    while hdr.len() < 4096 {
        s.read_exact(&mut b).ok()?;
        hdr.push(b[0]);
        if hdr.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&hdr);
    if !head.contains("101") {
        return None;
    }
    Some(s)
}

fn ws_send_frame(s: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mask = [0x37u8, 0xFA, 0x21, 0x3D];
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len <= 65535 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[i & 3]);
    }
    s.write_all(&frame)
}

fn ws_send_text(s: &mut TcpStream, msg: &str) -> std::io::Result<()> {
    ws_send_frame(s, 0x1, msg.as_bytes())
}

enum WsEvent {
    Text(String),
    Timeout,
    Closed,
}

fn ws_read_message(s: &mut TcpStream) -> WsEvent {
    let mut acc: Vec<u8> = Vec::new();
    loop {
        let mut h = [0u8; 2];
        match s.read_exact(&mut h) {
            Ok(()) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                if acc.is_empty() {
                    return WsEvent::Timeout;
                }
                return WsEvent::Closed;
            }
            Err(_) => return WsEvent::Closed,
        }
        let fin = (h[0] & 0x80) != 0;
        let op = h[0] & 0x0F;
        let masked = (h[1] & 0x80) != 0;
        let mut len = (h[1] & 0x7F) as u64;
        if len == 126 {
            let mut ext = [0u8; 2];
            if s.read_exact(&mut ext).is_err() {
                return WsEvent::Closed;
            }
            len = u16::from_be_bytes(ext) as u64;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            if s.read_exact(&mut ext).is_err() {
                return WsEvent::Closed;
            }
            len = u64::from_be_bytes(ext);
        }
        if len > 4 * 1024 * 1024 {
            return WsEvent::Closed;
        }
        let mut mask = [0u8; 4];
        if masked && s.read_exact(&mut mask).is_err() {
            return WsEvent::Closed;
        }
        let mut buf = vec![0u8; len as usize];
        if len > 0 && s.read_exact(&mut buf).is_err() {
            return WsEvent::Closed;
        }
        if masked {
            for (i, b) in buf.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }
        match op {
            0x8 => return WsEvent::Closed,
            0x9 => {
                let _ = ws_send_frame(s, 0xA, &buf); // Pong
                continue;
            }
            0xA => continue,
            0x1 | 0x0 => {
                acc.extend_from_slice(&buf);
                if fin {
                    return WsEvent::Text(String::from_utf8_lossy(&acc).into_owned());
                }
            }
            _ => continue,
        }
    }
}

fn query_all(s: &mut TcpStream) -> std::io::Result<()> {
    ws_send_text(s, "query monitors")?;
    ws_send_text(s, "query tiling-direction")?;
    ws_send_text(s, "query binding-modes")?;
    ws_send_text(s, "query paused")
}

fn ipc_loop() {
    loop {
        if !enabled() {
            let was = {
                let mut g = STATE.lock().unwrap();
                let prev = g.connected;
                *g = GlazeState::default();
                prev
            };
            if was {
                repaint_bar_async();
            }
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        let Some(mut s) = ws_connect() else {
            let was = {
                let mut g = STATE.lock().unwrap();
                let prev = g.connected;
                if prev {
                    *g = GlazeState::default();
                }
                prev
            };
            if was {
                repaint_bar_async();
            }
            std::thread::sleep(Duration::from_secs(3));
            continue;
        };

        let sub = "sub -e workspace_activated workspace_deactivated workspace_updated focus_changed tiling_direction_changed binding_modes_changed pause_changed";
        if ws_send_text(&mut s, sub).is_err() || query_all(&mut s).is_err() {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        loop {
            if !enabled() {
                break;
            }
            match ws_read_message(&mut s) {
                WsEvent::Timeout => continue,
                WsEvent::Closed => break,
                WsEvent::Text(msg) => {
                    if msg.contains("\"event_subscription\"") {
                        if query_all(&mut s).is_err() {
                            break;
                        }
                    } else if apply_response(&msg) {
                        repaint_bar_async();
                    }
                }
            }
        }

        {
            let mut g = STATE.lock().unwrap();
            *g = GlazeState::default();
        }
        repaint_bar_async();
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn send_command(cmd: String) {
    std::thread::spawn(move || {
        if let Some(mut s) = ws_connect() {
            let _ = ws_send_text(&mut s, &cmd);
            let _ = ws_read_message(&mut s);
        }
    });
}

pub(crate) fn focus_workspace(name: &str) {
    send_command(format!("command focus --workspace {name}"));
}

pub(crate) fn toggle_tiling_direction() {
    send_command("command toggle-tiling-direction".to_string());
}

pub(crate) fn toggle_pause() {
    send_command("command wm-toggle-pause".to_string());
}

pub(crate) fn cycle_workspace(next: bool) {
    let cmd = if next {
        "command focus --next-active-workspace"
    } else {
        "command focus --prev-active-workspace"
    };
    send_command(cmd.to_string());
}

// ---------------------------------------------------------------------------
// Depth-aware minimal JSON extraction (zero external crates)
// ---------------------------------------------------------------------------

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Parses a JSON string starting at `b[i] == b'"'`, returning `(decoded, next_index)`.
fn read_json_str(b: &[u8], i: usize) -> Option<(String, usize)> {
    if i >= b.len() || b[i] != b'"' {
        return None;
    }
    let mut out = String::new();
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'"' => return Some((out, j + 1)),
            b'\\' if j + 1 < b.len() => {
                j += 1;
                match b[j] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'r' => out.push('\r'),
                    b'u' if j + 4 < b.len() => {
                        if let Ok(hex) = std::str::from_utf8(&b[j + 1..j + 5]) {
                            if let Ok(code) = u32::from_str_radix(hex, 16) {
                                if let Some(ch) = char::from_u32(code) {
                                    out.push(ch);
                                }
                            }
                        }
                        j += 4;
                    }
                    other => out.push(other as char),
                }
                j += 1;
            }
            _ => {
                let start = j;
                while j < b.len() && b[j] != b'"' && b[j] != b'\\' {
                    j += 1;
                }
                out.push_str(&String::from_utf8_lossy(&b[start..j]));
            }
        }
    }
    None
}

/// Skips any single JSON value (string, object, array, number, bool, null) starting at `i`.
fn skip_json_value(b: &[u8], i: usize) -> usize {
    let i = skip_ws(b, i);
    if i >= b.len() {
        return i;
    }
    match b[i] {
        b'"' => read_json_str(b, i).map_or(b.len(), |(_, n)| n),
        b'{' | b'[' => {
            let mut depth = 0i32;
            let mut j = i;
            let mut in_str = false;
            while j < b.len() {
                if in_str {
                    if b[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    if b[j] == b'"' {
                        in_str = false;
                    }
                } else {
                    match b[j] {
                        b'"' => in_str = true,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                return j + 1;
                            }
                        }
                        _ => {}
                    }
                }
                j += 1;
            }
            b.len()
        }
        _ => {
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                j += 1;
            }
            j
        }
    }
}

/// Extracts top-level key/raw-value slices from a JSON object slice `obj` (starting with `{`).
fn top_level_fields(obj: &str) -> Vec<(String, &str)> {
    let b = obj.as_bytes();
    let mut i = skip_ws(b, 0);
    if i >= b.len() || b[i] != b'{' {
        return Vec::new();
    }
    i += 1;
    let mut out = Vec::new();
    loop {
        i = skip_ws(b, i);
        if i >= b.len() || b[i] == b'}' {
            break;
        }
        if b[i] == b',' {
            i += 1;
            continue;
        }
        let Some((key, next)) = read_json_str(b, i) else { break };
        i = skip_ws(b, next);
        if i >= b.len() || b[i] != b':' {
            break;
        }
        i = skip_ws(b, i + 1);
        let val_start = i;
        let val_end = skip_json_value(b, i);
        if val_end > val_start && val_end <= obj.len() {
            out.push((key, &obj[val_start..val_end]));
        }
        i = val_end;
    }
    out
}

/// Splits top-level JSON objects inside an array starting at `arr` (`[...]`).
fn array_objects(arr: &str) -> Vec<&str> {
    let b = arr.as_bytes();
    let mut i = skip_ws(b, 0);
    if i >= b.len() || b[i] != b'[' {
        return Vec::new();
    }
    i += 1;
    let mut out = Vec::new();
    loop {
        i = skip_ws(b, i);
        if i >= b.len() || b[i] == b']' {
            break;
        }
        if b[i] == b',' {
            i += 1;
            continue;
        }
        let start = i;
        let end = skip_json_value(b, i);
        if end > start && b[start] == b'{' && end <= arr.len() {
            out.push(&arr[start..end]);
        }
        i = end;
    }
    out
}

fn unquote_json(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw == "null" {
        return None;
    }
    read_json_str(raw.as_bytes(), 0).map(|(s, _)| s)
}

fn find_array_after<'a>(json: &'a str, key_pat: &str) -> Option<&'a str> {
    let pos = json.find(key_pat)? + key_pat.len();
    let rest = &json[pos..];
    let b = rest.as_bytes();
    let start = skip_ws(b, 0);
    if start >= b.len() || b[start] != b'[' {
        return None;
    }
    let end = skip_json_value(b, start);
    rest.get(start..end)
}

pub(crate) fn parse_workspaces(json: &str) -> Option<Vec<Workspace>> {
    let arr = find_array_after(json, "\"workspaces\":")?;
    let mut ws = Vec::new();
    for obj in array_objects(arr) {
        let mut name = String::new();
        let mut display: Option<String> = None;
        let mut has_focus = false;
        let mut is_displayed = false;
        for (k, v) in top_level_fields(obj) {
            match k.as_str() {
                "name" => name = unquote_json(v).unwrap_or_default(),
                "displayName" => display = unquote_json(v).filter(|s| !s.trim().is_empty()),
                "hasFocus" => has_focus = v.trim() == "true",
                "isDisplayed" => is_displayed = v.trim() == "true",
                _ => {}
            }
        }
        if !name.is_empty() {
            let label = display.unwrap_or_else(|| name.clone());
            ws.push(Workspace { name, label, has_focus, is_displayed, mon_rect: None });
        }
    }
    ws.sort_by(|a, b| match (a.name.parse::<i32>(), b.name.parse::<i32>()) {
        (Ok(na), Ok(nb)) => na.cmp(&nb),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => a.name.cmp(&b.name),
    });
    Some(ws)
}

pub(crate) fn parse_monitors_workspaces(json: &str) -> Option<Vec<Workspace>> {
    let arr = find_array_after(json, "\"monitors\":")?;
    let mut ws = Vec::new();
    for mon_obj in array_objects(arr) {
        let (mut mx, mut my, mut mw, mut mh) = (None, None, None, None);
        let mut children_raw: Option<&str> = None;
        for (k, v) in top_level_fields(mon_obj) {
            match k.as_str() {
                "x" => mx = v.trim().parse::<i32>().ok(),
                "y" => my = v.trim().parse::<i32>().ok(),
                "width" => mw = v.trim().parse::<i32>().ok(),
                "height" => mh = v.trim().parse::<i32>().ok(),
                "children" => children_raw = Some(v),
                _ => {}
            }
        }
        let mon_rect = match (mx, my, mw, mh) {
            (Some(x), Some(y), Some(w), Some(h)) => Some([x, y, x + w, y + h]),
            _ => None,
        };
        if let Some(carr) = children_raw {
            for child in array_objects(carr) {
                let mut typ = String::new();
                let mut name = String::new();
                let mut display: Option<String> = None;
                let mut has_focus = false;
                let mut is_displayed = false;
                for (k, v) in top_level_fields(child) {
                    match k.as_str() {
                        "type" => typ = unquote_json(v).unwrap_or_default(),
                        "name" => name = unquote_json(v).unwrap_or_default(),
                        "displayName" => display = unquote_json(v).filter(|s| !s.trim().is_empty()),
                        "hasFocus" => has_focus = v.trim() == "true",
                        "isDisplayed" => is_displayed = v.trim() == "true",
                        _ => {}
                    }
                }
                if typ == "workspace" && !name.is_empty() {
                    let label = display.unwrap_or_else(|| name.clone());
                    ws.push(Workspace { name, label, has_focus, is_displayed, mon_rect });
                }
            }
        }
    }
    ws.sort_by(|a, b| match (a.name.parse::<i32>(), b.name.parse::<i32>()) {
        (Ok(na), Ok(nb)) => na.cmp(&nb),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => a.name.cmp(&b.name),
    });
    Some(ws)
}

pub(crate) fn parse_binding_mode(json: &str) -> Option<String> {
    let arr = find_array_after(json, "\"bindingModes\":")?;
    for obj in array_objects(arr) {
        let mut name = String::new();
        let mut display: Option<String> = None;
        for (k, v) in top_level_fields(obj) {
            match k.as_str() {
                "name" => name = unquote_json(v).unwrap_or_default(),
                "displayName" => display = unquote_json(v).filter(|s| !s.trim().is_empty()),
                _ => {}
            }
        }
        if let Some(d) = display {
            return Some(d);
        }
        if !name.is_empty() {
            return Some(name);
        }
    }
    Some(String::new())
}

fn apply_response(msg: &str) -> bool {
    let mut g = STATE.lock().unwrap();
    let prev = g.clone();
    g.connected = true;
    if msg.contains("\"query monitors\"") {
        if let Some(ws) = parse_monitors_workspaces(msg) {
            g.workspaces = ws;
        }
    } else if msg.contains("\"query workspaces\"") {
        if let Some(ws) = parse_workspaces(msg) {
            g.workspaces = ws;
        }
    } else if msg.contains("\"query tiling-direction\"") {
        if msg.contains("\"tilingDirection\":\"vertical\"") {
            g.vertical = true;
        } else if msg.contains("\"tilingDirection\":\"horizontal\"") {
            g.vertical = false;
        }
    } else if msg.contains("\"query binding-modes\"") {
        if let Some(mode) = parse_binding_mode(msg) {
            g.binding_mode = mode;
        }
    } else if msg.contains("\"query paused\"") {
        g.paused = msg.contains("\"data\":true");
    }
    *g != prev
}

// ---------------------------------------------------------------------------
// Bar strip geometry, hit-testing, and Linear Glass × Soft Accent painting
// ---------------------------------------------------------------------------

fn pill_width(label: &str) -> i32 {
    let chars = label.chars().count() as i32;
    (sc(12) + chars * sc(8)).max(sc(24))
}

/// Computes `(total_width, item_rects)` starting at `x0` along a horizontal taskbar.
pub(crate) fn layout_strip(x0: i32, top: i32, bot: i32, st: &GlazeState) -> (i32, Vec<(i32, RECT, String)>) {
    if !st.connected || st.workspaces.is_empty() {
        return (0, Vec::new());
    }
    let gap = sc(2);
    let mut x = x0;
    let mut items = Vec::with_capacity(st.workspaces.len() + 2);
    for (i, ws) in st.workspaces.iter().enumerate() {
        let w = pill_width(&ws.label);
        items.push((GLAZE_WS0 - i as i32, RECT { left: x, top, right: x + w, bottom: bot }, ws.label.clone()));
        x += w + gap;
    }
    // 1 px subtle vertical hairline sits in the 9 px breathing space before the tiling icon
    x += sc(7);
    let dw = sc(24);
    items.push((GLAZE_DIR, RECT { left: x, top, right: x + dw, bottom: bot }, String::new()));
    x += dw + sc(4);

    // Optional PAUSED or active binding mode badge (e.g. "RESIZE")
    if st.paused || !st.binding_mode.is_empty() {
        let badge = if st.paused { "PAUSE".to_string() } else { st.binding_mode.to_uppercase() };
        let bw = sc(14) + badge.chars().count() as i32 * sc(7);
        items.push((GLAZE_PAUSE, RECT { left: x, top, right: x + bw, bottom: bot }, badge));
        x += bw + sc(4);
    }
    (x - x0 + sc(6), items)
}

pub(crate) fn state_for_monitor(mon: [i32; 4]) -> GlazeState {
    let mut st = state();
    let mine: Vec<Workspace> = st.workspaces.iter().filter(|w| w.mon_rect == Some(mon)).cloned().collect();
    if !mine.is_empty() {
        st.workspaces = mine;
    }
    st
}

/// Total pixel width reserved on the left of the bar when GlazeWM is active (0 when disconnected/off).
pub(crate) fn strip_width() -> i32 {
    if vert() || !active() {
        return 0;
    }
    let st = state();
    layout_strip(0, 0, 1, &st).0
}

pub(crate) fn strip_width_for_monitor(mon: [i32; 4]) -> i32 {
    if vert() || !active() {
        return 0;
    }
    let st = state_for_monitor(mon);
    layout_strip(0, 0, 1, &st).0
}

pub(crate) fn hit_strip(x0: i32, x: i32) -> Option<i32> {
    if vert() || !active() {
        return None;
    }
    let st = state();
    let (_, items) = layout_strip(x0, 0, 1, &st);
    items.into_iter().find(|(_, r, _)| x >= r.left && x < r.right).map(|(k, _, _)| k)
}

pub(crate) fn hit_strip_for_monitor(x0: i32, x: i32, mon: [i32; 4]) -> Option<i32> {
    if vert() || !active() {
        return None;
    }
    let st = state_for_monitor(mon);
    let (_, items) = layout_strip(x0, 0, 1, &st);
    items.into_iter().find(|(_, r, _)| x >= r.left && x < r.right).map(|(k, _, _)| k)
}

pub(crate) fn point_in_strip(x0: i32, x: i32) -> bool {
    let w = strip_width();
    w > 0 && x >= x0 && x < x0 + w
}

pub(crate) fn point_in_strip_for_monitor(x0: i32, x: i32, mon: [i32; 4]) -> bool {
    let w = strip_width_for_monitor(mon);
    w > 0 && x >= x0 && x < x0 + w
}

/// Draws a crisp 1 px vector tiling-layout glyph (two mini panes side-by-side or stacked) instead of a chunky Unicode arrow.
unsafe fn paint_tiling_glyph(dc: HDC, r: RECT, vertical: bool, col: u32) {
    let cx = (r.left + r.right) / 2;
    let cy = (r.top + r.bottom) / 2;
    let sz = sc(11).max(9);
    let x0 = cx - sz / 2;
    let y0 = cy - sz / 2;
    let x1 = x0 + sz;
    let y1 = y0 + sz;
    let pen = CreatePen(PS_SOLID, 1, col);
    let op = SelectObject(dc, pen);
    let ob = SelectObject(dc, GetStockObject(NULL_BRUSH));
    RoundRect(dc, x0, y0, x1, y1, sc(3), sc(3));
    if vertical {
        // Horizontal split line (stacked top/bottom panes)
        MoveToEx(dc, x0 + 1, cy, null_mut());
        LineTo(dc, x1 - 1, cy);
    } else {
        // Vertical split line (side-by-side left/right panes)
        MoveToEx(dc, cx, y0 + 1, null_mut());
        LineTo(dc, cx, y1 - 1);
    }
    SelectObject(dc, op);
    SelectObject(dc, ob);
    DeleteObject(pen);
}

pub(crate) unsafe fn paint_strip(dc: HDC, x0: i32, top: i32, bot: i32, hot: i32, f_mono: HFONT, f_mono_sm: HFONT) {
    if vert() || !active() {
        return;
    }
    let st = state();
    paint_strip_state(dc, x0, top, bot, hot, &st, f_mono, f_mono_sm);
}

pub(crate) unsafe fn paint_strip_for_monitor(dc: HDC, x0: i32, top: i32, bot: i32, hot: i32, mon: [i32; 4], f_mono: HFONT, f_mono_sm: HFONT) {
    if vert() || !active() {
        return;
    }
    let st = state_for_monitor(mon);
    paint_strip_state(dc, x0, top, bot, hot, &st, f_mono, f_mono_sm);
}

unsafe fn paint_strip_state(dc: HDC, x0: i32, top: i32, bot: i32, hot: i32, st: &GlazeState, f_mono: HFONT, f_mono_sm: HFONT) {
    let (_, items) = layout_strip(x0, top, bot, st);
    let p = pal();
    let rad = sc(10); // diameter = 10 px (5 px corner radius), matched pixel-for-pixel by fill() and stroke()
    let mid = (top + bot) / 2;
    let sep_h = ((bot - top) / 4).max(sc(5));
    let sep_col = mix(p.bg, p.text, 0.13);

    for (key, r, label) in items {
        let is_hot = hot == key;
        if key <= GLAZE_WS0 {
            let idx = (GLAZE_WS0 - key) as usize;
            let Some(ws) = st.workspaces.get(idx) else { continue };
            if ws.has_focus {
                // Soft translucent accent tint + 1 px anti-aliased accent rim + crisp white tabular numeral
                fill(dc, r, mix(p.bg, p.accent, if is_hot { 0.30 } else { 0.22 }), rad);
                stroke(dc, r, mix(p.bg, p.accent, 0.50), rad);
                let ul = RECT { left: r.left + sc(6), top: r.bottom - sc(2), right: r.right - sc(6), bottom: r.bottom };
                fill(dc, ul, p.accent, sc(2));
                SelectObject(dc, f_mono);
                text(dc, &label, r, p.text, DT_CENTER);
            } else if ws.is_displayed {
                // Secondary monitor active workspace: clean flat numeral, subtle hover pill, tiny accent pip
                if is_hot {
                    fill(dc, r, mix(p.bg, p.text, 0.09), rad);
                }
                let pip = RECT { left: (r.left + r.right) / 2 - sc(3), top: r.bottom - sc(2), right: (r.left + r.right) / 2 + sc(3), bottom: r.bottom };
                fill(dc, pip, mix(p.bg, p.accent, 0.75), sc(2));
                SelectObject(dc, f_mono);
                text(dc, &label, r, p.text, DT_CENTER);
            } else {
                // Idle workspace: completely flat (no cheap boxes), gentle hover feedback only
                if is_hot {
                    fill(dc, r, mix(p.bg, p.text, 0.08), rad);
                }
                SelectObject(dc, f_mono);
                text(dc, &label, r, if is_hot { p.text } else { p.dim }, DT_CENTER);
            }
        } else if key == GLAZE_DIR {
            // Hairline separator before the vector tiling icon
            let sx = r.left - sc(5);
            fill(dc, RECT { left: sx, top: mid - sep_h, right: sx + 1, bottom: mid + sep_h }, sep_col, 0);
            if is_hot {
                fill(dc, r, mix(p.bg, p.text, 0.09), rad);
            }
            paint_tiling_glyph(dc, r, st.vertical, if is_hot { p.text } else { mix(p.dim, p.text, 0.25) });
        } else if key == GLAZE_PAUSE {
            let tint = if st.paused { BAD } else { p.accent };
            fill(dc, r, mix(p.bg, tint, 0.24), rad);
            stroke(dc, r, mix(p.bg, tint, 0.55), rad);
            SelectObject(dc, f_mono_sm);
            text(dc, &label, r, p.text, DT_CENTER);
        }
    }
}

pub(crate) fn on_click(key: i32) -> bool {
    on_click_state(key, &state())
}

pub(crate) fn on_click_for_monitor(key: i32, mon: [i32; 4]) -> bool {
    on_click_state(key, &state_for_monitor(mon))
}

fn on_click_state(key: i32, st: &GlazeState) -> bool {
    if key == GLAZE_DIR {
        toggle_tiling_direction();
        return true;
    }
    if key == GLAZE_PAUSE {
        if st.paused {
            toggle_pause();
        }
        return true;
    }
    if (GLAZE_WS0 - 32..=GLAZE_WS0).contains(&key) {
        let idx = (GLAZE_WS0 - key) as usize;
        if let Some(ws) = st.workspaces.get(idx) {
            focus_workspace(&ws.name);
        }
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_glazewm_v3_workspaces_ignoring_nested_window_focus() {
        let sample = r#"{
            "messageType":"client_response",
            "clientMessage":"query workspaces",
            "data":{
                "workspaces":[
                    {
                        "type":"workspace","name":"3","displayName":null,
                        "children":[{"type":"window","name":"inner","hasFocus":false}],
                        "hasFocus":true,"isDisplayed":true
                    },
                    {
                        "type":"workspace","name":"1","displayName":"Web",
                        "children":[{"type":"window","name":"inner","hasFocus":true}],
                        "hasFocus":false,"isDisplayed":true
                    },
                    {
                        "type":"workspace","name":"2","displayName":null,
                        "children":[],
                        "hasFocus":false,"isDisplayed":false
                    }
                ]
            }
        }"#;
        let ws = parse_workspaces(sample).expect("workspaces");
        assert_eq!(ws.len(), 3);
        assert_eq!((ws[0].name.as_str(), ws[0].label.as_str(), ws[0].has_focus, ws[0].is_displayed), ("1", "Web", false, true));
        assert_eq!((ws[1].name.as_str(), ws[1].label.as_str(), ws[1].has_focus, ws[1].is_displayed), ("2", "2", false, false));
        assert_eq!((ws[2].name.as_str(), ws[2].label.as_str(), ws[2].has_focus, ws[2].is_displayed), ("3", "3", true, true));
    }

    #[test]
    fn on_click_ignores_tray_and_unrelated_keys() {
        assert!(!on_click(-1000)); // TAPP (tray chevron) must never be swallowed by GlazeWM
        assert!(!on_click(-999));
        assert!(!on_click(0));
        assert!(!on_click(-1));
    }

    #[test]
    fn parses_binding_mode_name_or_display_name() {
        let empty = r#"{"data":{"bindingModes":[]}}"#;
        assert_eq!(parse_binding_mode(empty), Some(String::new()));
        let active = r#"{"data":{"bindingModes":[{"name":"resize","displayName":"Resize"}]}}"#;
        assert_eq!(parse_binding_mode(active), Some("Resize".to_string()));
    }

    #[test]
    fn parses_glazewm_v3_monitors_with_per_monitor_workspaces() {
        let sample = r#"{
            "messageType":"client_response",
            "clientMessage":"query monitors",
            "data":{
                "monitors":[
                    {
                        "x":-1366,"y":44,"width":1366,"height":768,
                        "children":[
                            {"type":"workspace","name":"1","displayName":null,"hasFocus":false,"isDisplayed":true}
                        ]
                    },
                    {
                        "x":0,"y":0,"width":1920,"height":1080,
                        "children":[
                            {"type":"workspace","name":"2","displayName":null,"hasFocus":true,"isDisplayed":true},
                            {"type":"workspace","name":"3","displayName":null,"hasFocus":false,"isDisplayed":false}
                        ]
                    }
                ]
            }
        }"#;
        let ws = parse_monitors_workspaces(sample).expect("monitors workspaces");
        assert_eq!(ws.len(), 3);
        assert_eq!(ws[0].mon_rect, Some([-1366, 44, 0, 812]));
        assert_eq!(ws[1].mon_rect, Some([0, 0, 1920, 1080]));
        assert_eq!(ws[2].mon_rect, Some([0, 0, 1920, 1080]));
        assert!(ws[1].has_focus && !ws[0].has_focus);
    }
}
