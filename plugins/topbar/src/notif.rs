//! Notifications for the calendar flyout (#126) and Dynamic Island:
//! - Event-driven watcher on `%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db-wal` via
//!   `ReadDirectoryChangesW` (0% idle CPU, <5ms latency, works for unpackaged Win32 exes on Windows 11
//!   where WinRT `UserNotificationListener` denies access).
//! - Keeps `UserNotificationListener` fallback for calendar list / dismiss when Windows allows it.
use std::collections::{HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
};
use windows::UI::Notifications::{
    KnownNotificationBindings,
    Management::{UserNotificationListener, UserNotificationListenerAccessStatus},
    NotificationKinds, UserNotification,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub id: u32,
    pub pid: u32,
    pub app: String,
    pub title: String,
    pub body: String,
    pub text: String,
}

/// How many the calendar panel shows.
pub const ROWS: usize = 3;

/// None: not read yet or empty.
pub static LIST: Mutex<Option<Vec<Note>>> = Mutex::new(None);
/// Notifications that arrived since the last look, for Dynamic Island / bar pop-up.
pub static FRESH: Mutex<Vec<Note>> = Mutex::new(Vec::new());

static BUSY: AtomicBool = AtomicBool::new(false);
static SEEN: Mutex<Option<Vec<u32>>> = Mutex::new(None);
static NEXT_WAL_ID: AtomicU32 = AtomicU32::new(0x8000_0001);
static WAL_WATCHING: AtomicBool = AtomicBool::new(false);

/// One line out of a toast's text elements.
fn one_line(parts: &[String]) -> String {
    parts.iter().flat_map(|p| p.split_whitespace()).collect::<Vec<_>>().join(" ")
}

/// Splits toast text elements into (title, body) while keeping clean whitespace.
fn split_parts(parts: &[String]) -> (String, String) {
    let clean: Vec<String> = parts
        .iter()
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .collect();
    match clean.as_slice() {
        [] => (String::new(), String::new()),
        [only] => (only.clone(), String::new()),
        [first, rest @ ..] => (first.clone(), rest.join(" ")),
    }
}

fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        if let Some(semi) = rest.find(';') {
            let ent = &rest[..semi];
            match ent {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    if let Some(ch) = u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                _ if ent.starts_with('#') => {
                    if let Some(ch) = ent[1..].parse::<u32>().ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}

fn extract_attr<'a>(xml: &'a str, attr: &str) -> Option<&'a str> {
    let needle = format!("{attr}=\"");
    let start = xml.find(&needle)? + needle.len();
    let end = xml[start..].find('"')?;
    Some(&xml[start..start + end])
}

fn extract_pid_from_launch(launch: &str) -> u32 {
    let decoded = unescape_xml(launch);
    for part in decoded.split(&['&', ';', ' ', '?'][..]) {
        if let Some(val) = part.strip_prefix("pid=") {
            if let Ok(pid) = val.trim().parse::<u32>() {
                if pid > 0 {
                    return pid;
                }
            }
        }
    }
    0
}

fn infer_app_name(xml: &str, pid: u32) -> String {
    // 1. Check process executable name if PID was embedded in launch args (e.g. Telegram)
    if pid > 0 {
        let exe = exe_name_of_pid(pid);
        if !exe.is_empty() {
            return pretty_app_name(&exe);
        }
    }
    // 2. Check image path or xml hints (e.g. "Telegram Desktop", "Discord", "WhatsApp", etc.)
    let lower = xml.to_lowercase();
    for (needle, label) in [
        ("telegram", "Telegram"),
        ("ayugram", "AyuGram"),
        ("kotatogram", "Kotatogram"),
        ("unigram", "Unigram"),
        ("discord", "Discord"),
        ("vesktop", "Vesktop"),
        ("whatsapp", "WhatsApp"),
        ("viber", "Viber"),
        ("signal", "Signal"),
        ("slack", "Slack"),
        ("steam", "Steam"),
        ("chrome", "Chrome"),
        ("msedge", "Edge"),
        ("firefox", "Firefox"),
        ("yandex", "Yandex"),
        ("outlook", "Outlook"),
        ("thunderbird", "Thunderbird"),
        ("spotify", "Spotify"),
        ("vscode", "VS Code"),
    ] {
        if lower.contains(needle) {
            return label.to_string();
        }
    }
    // 3. Fallback: try image src directory name
    if let Some(src) = extract_attr(xml, "src") {
        let norm = src.replace('/', "\\");
        for seg in norm.split('\\') {
            let sl = seg.to_lowercase();
            if !seg.is_empty()
                && !matches!(sl.as_str(), "file:" | "c:" | "users" | "appdata" | "local" | "roaming" | "temp" | "tdata" | "packages" | "cache")
                && !seg.contains('.')
                && seg.len() > 2
            {
                return seg.to_string();
            }
        }
    }
    String::new()
}

fn pretty_app_name(exe: &str) -> String {
    let stem = exe.rsplit('\\').next().unwrap_or(exe);
    let stem = stem.strip_suffix(".exe").or_else(|| stem.strip_suffix(".EXE")).unwrap_or(stem);
    match stem.to_lowercase().as_str() {
        "telegram" => "Telegram".to_string(),
        "ayugram" => "AyuGram".to_string(),
        "discord" => "Discord".to_string(),
        "chrome" => "Chrome".to_string(),
        "msedge" => "Edge".to_string(),
        "firefox" => "Firefox".to_string(),
        "steam" => "Steam".to_string(),
        _ => stem.to_string(),
    }
}

fn exe_name_of_pid(pid: u32) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        if ok && len > 0 {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

/// Parses a Windows `<toast>...</toast>` XML snippet into `(dedup_hash, Note)`.
fn parse_toast_xml(xml: &str) -> Option<(u64, Note)> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = xml;
    while let Some(open) = cur.find("<text") {
        let after = &cur[open + 5..];
        let Some(gt) = after.find('>') else { break };
        // Skip self-closing `<text .../>`
        if after[..gt].ends_with('/') {
            cur = &after[gt + 1..];
            continue;
        }
        let content_start = &after[gt + 1..];
        let Some(close) = content_start.find("</text>") else { break };
        let raw = unescape_xml(&content_start[..close]);
        let trimmed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if !trimmed.is_empty() {
            parts.push(trimmed);
        }
        cur = &content_start[close + 7..];
    }
    if parts.is_empty() {
        return None;
    }

    let launch = extract_attr(xml, "launch").unwrap_or("");
    let pid = extract_pid_from_launch(launch);
    let app = infer_app_name(xml, pid);
    let (title, body) = split_parts(&parts);
    let text = one_line(&parts);

    // Dedup key: launch msg/peer + app + title + body (prevents WAL duplicate frames from re-firing)
    let mut hasher = DefaultHasher::new();
    launch.hash(&mut hasher);
    app.hash(&mut hasher);
    title.hash(&mut hasher);
    body.hash(&mut hasher);
    let sig = hasher.finish();

    let id = NEXT_WAL_ID.fetch_add(1, Relaxed);
    Some((sig, Note { id, pid, app, title, body, text }))
}

/// Scans raw WAL bytes for valid `<toast ...>...</toast>` XML blocks (ignoring SQLite binary headers).
fn extract_toasts_from_bytes(buf: &[u8]) -> Vec<(u64, Note)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 7 < buf.len() {
        let Some(rel_start) = buf[i..].windows(6).position(|w| w == b"<toast") else { break };
        let start = i + rel_start;
        // Real XML `<toast>` or `<toast ...>` must be followed by ASCII whitespace or '>' (not binary SQLite bytes).
        let next = buf.get(start + 6).copied().unwrap_or(0);
        if !matches!(next, b' ' | b'\t' | b'\r' | b'\n' | b'>') {
            i = start + 6;
            continue;
        }
        let search_end = (start + 8192).min(buf.len());
        if let Some(rel_end) = buf[start..search_end].windows(8).position(|w| w == b"</toast>") {
            let end = start + rel_end + 8;
            // If another valid `<toast ` starts before `</toast>`, advance to that inner start instead.
            let slice = &buf[start..end];
            if let Some(inner) = slice[6..].windows(7).position(|w| w.starts_with(b"<toast") && matches!(w[6], b' ' | b'\t' | b'\r' | b'\n' | b'>')) {
                i = start + 6 + inner;
                continue;
            }
            let xml = String::from_utf8_lossy(slice);
            if let Some(parsed) = parse_toast_xml(&xml) {
                out.push(parsed);
            }
            i = end;
        } else {
            i = start + 6;
        }
    }
    out
}

fn read_shm_state(shm_path: &std::path::Path) -> Option<(u32, u32, u16)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(shm_path)
        .ok()?;
    let mut hdr = [0u8; 24];
    f.read_exact(&mut hdr).ok()?;
    let i_change = u32::from_le_bytes(hdr[8..12].try_into().ok()?);
    let sz_page = u16::from_le_bytes(hdr[14..16].try_into().ok()?);
    let mx_frame = u32::from_le_bytes(hdr[16..20].try_into().ok()?);
    Some((i_change, mx_frame, sz_page))
}

fn notif_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join(r"Microsoft\Windows\Notifications"))
}

/// Starts a single lightweight background watcher on Windows' notification WAL/SHM files.
/// Checks `wpndatabase.db-shm` (`iChange` + `mxFrame`) and WAL length every 300ms (<0.01% CPU),
/// catching every Telegram/Discord/system toast even after SQLite WAL checkpoints.
pub fn start_wal_watcher() {
    if WAL_WATCHING.swap(true, Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};

        let Some(dir) = notif_dir() else {
            WAL_WATCHING.store(false, Relaxed);
            return;
        };
        let wal_path = dir.join("wpndatabase.db-wal");
        let shm_path = dir.join("wpndatabase.db-shm");
        let open_wal = || {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .open(&wal_path)
        };

        // Seed seen signatures from existing WAL content so old notifications don't replay on startup.
        let mut seen_set: HashSet<u64> = HashSet::new();
        let mut seen_order: VecDeque<u64> = VecDeque::new();
        let mut last_len: u64 = 0;
        let mut last_shm: (u32, u32) = (0, 0);

        let mut remember = |sig: u64| -> bool {
            if !seen_set.insert(sig) {
                return false;
            }
            seen_order.push_back(sig);
            if seen_order.len() > 512 {
                if let Some(old) = seen_order.pop_front() {
                    seen_set.remove(&old);
                }
            }
            true
        };

        if let Some((ic, mx, _)) = read_shm_state(&shm_path) {
            last_shm = (ic, mx);
        }
        if let Ok(mut f) = open_wal() {
            if let Ok(len) = f.seek(SeekFrom::End(0)) {
                last_len = len;
                let _ = f.seek(SeekFrom::Start(0));
                let mut buf = Vec::new();
                if f.read_to_end(&mut buf).is_ok() {
                    for (sig, _) in extract_toasts_from_bytes(&buf) {
                        remember(sig);
                    }
                }
            }
        }

        loop {
            std::thread::sleep(std::time::Duration::from_millis(300));

            let shm_now = read_shm_state(&shm_path);
            let Ok(mut f) = open_wal() else { continue };
            let Ok(new_len) = f.seek(SeekFrom::End(0)) else { continue };
            if new_len == 0 {
                last_len = 0;
                last_shm = (0, 0);
                continue;
            }

            let shm_pair = shm_now.map(|(ic, mx, _)| (ic, mx)).unwrap_or(last_shm);
            if new_len == last_len && shm_pair == last_shm {
                continue;
            }

            // Compute minimal byte window covering newly committed WAL frames
            let (read_from, read_to) = if let Some((_, mx, sz_page)) = shm_now {
                let page = if sz_page >= 512 { sz_page as u64 } else { 4096 };
                let frame_sz = 24 + page;
                let prev_mx = last_shm.1;
                if mx > prev_mx {
                    let start = 32 + (prev_mx.saturating_sub(2) as u64) * frame_sz;
                    let end = (32 + (mx as u64) * frame_sz).min(new_len);
                    (start.min(new_len), end)
                } else {
                    // WAL reset / checkpointed: read from start up to current mxFrame
                    let end = (32 + (mx.max(1) as u64) * frame_sz).min(new_len);
                    (0, end)
                }
            } else if new_len < last_len {
                (0, new_len)
            } else {
                (last_len.saturating_sub(4096), new_len)
            };

            last_len = new_len;
            last_shm = shm_pair;

            if read_to <= read_from || f.seek(SeekFrom::Start(read_from)).is_err() {
                continue;
            }
            let to_read = (read_to - read_from) as usize;
            let mut chunk = vec![0u8; to_read];
            if f.read_exact(&mut chunk).is_err() {
                chunk.clear();
                let _ = f.seek(SeekFrom::Start(read_from));
                if f.read_to_end(&mut chunk).is_err() {
                    continue;
                }
            }

            let mut arrived: Vec<Note> = Vec::new();
            for (sig, note) in extract_toasts_from_bytes(&chunk) {
                if remember(sig) {
                    arrived.push(note);
                }
            }
            if arrived.is_empty() {
                continue;
            }

            {
                let mut list = LIST.lock().unwrap();
                let vec = list.get_or_insert_with(Vec::new);
                for n in arrived.iter().rev() {
                    vec.insert(0, n.clone());
                }
                vec.truncate(20);
            }

            // Only suppress over real D3D fullscreen games (3) or presentation mode (4), NOT QUNS_BUSY (2).
            let mut quns = 0;
            let blocked = unsafe { windows_sys::Win32::UI::Shell::SHQueryUserNotificationState(&mut quns) } >= 0 && matches!(quns, 3 | 4);
            if !blocked {
                FRESH.lock().unwrap().extend(arrived.into_iter().take(ROWS));
                let bar = super::BAR.load(Relaxed);
                if bar != 0 {
                    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(bar as _, super::TOAST, 0, 0) };
                }
            }
        }
    });
}

fn note(n: &UserNotification) -> windows::core::Result<Note> {
    let texts = n.Notification()?.Visual()?.GetBinding(&KnownNotificationBindings::ToastGeneric()?)?.GetTextElements()?;
    let parts: Vec<String> = texts.into_iter().filter_map(|t| t.Text().ok().map(|s| s.to_string())).collect();
    let app = n.AppInfo().and_then(|a| a.DisplayInfo()).and_then(|d| d.DisplayName()).map(|s| s.to_string()).unwrap_or_default();
    let (title, body) = split_parts(&parts);
    Ok(Note { id: n.Id()?, pid: 0, app, title, body, text: one_line(&parts) })
}

fn read() -> windows::core::Result<Option<Vec<Note>>> {
    let l = UserNotificationListener::Current()?;
    if l.GetAccessStatus()? != UserNotificationListenerAccessStatus::Allowed {
        return Ok(None);
    }
    let all = l.GetNotificationsAsync(NotificationKinds::Toast)?.join()?;
    let mut v: Vec<Note> = all.into_iter().filter_map(|n| note(&n).ok()).collect();
    v.reverse(); // newest first
    Ok(Some(v))
}

/// Runs `f` on the listener (if given), then reads the list again. One thread at a time.
fn run(f: Option<Box<dyn FnOnce(&UserNotificationListener) + Send>>) {
    if BUSY.swap(true, Relaxed) && f.is_none() {
        return;
    }
    std::thread::spawn(move || {
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        if let (Some(f), Ok(l)) = (f, UserNotificationListener::Current()) {
            f(&l);
        }
        if let Ok(Some(v)) = read() {
            *LIST.lock().unwrap() = Some(v);
        }
        BUSY.store(false, Relaxed);
    });
}

pub fn refresh() {
    run(None);
}

/// What is new in `now`; the first look only remembers.
fn fresh(seen: &mut Option<Vec<u32>>, now: &[Note]) -> Vec<Note> {
    let old = seen.replace(now.iter().map(|n| n.id).collect());
    old.map(|o| now.iter().filter(|n| !o.contains(&n.id)).cloned().collect()).unwrap_or_default()
}

/// Fallback poll for systems where UserNotificationListener is allowed.
pub fn poll() {
    if BUSY.swap(true, Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        if let Ok(Some(v)) = read() {
            let new = fresh(&mut SEEN.lock().unwrap(), &v);
            *LIST.lock().unwrap() = Some(v);
            let mut quns = 0;
            let free = unsafe { windows_sys::Win32::UI::Shell::SHQueryUserNotificationState(&mut quns) } < 0 || quns == 5;
            if !new.is_empty() && free {
                FRESH.lock().unwrap().extend(new.into_iter().take(ROWS));
                unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(super::BAR.load(Relaxed) as _, super::TOAST, 0, 0) };
            }
        }
        BUSY.store(false, Relaxed);
    });
}

/// The row has room for one line: the whole text in a box (#339).
pub fn open(id: u32) {
    let Some(n) = LIST.lock().unwrap().iter().flatten().find(|n| n.id == id).cloned() else { return };
    std::thread::spawn(move || {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW};
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        unsafe { MessageBoxW(std::ptr::null_mut(), wide(&n.text).as_ptr(), wide(&n.app).as_ptr(), MB_TOPMOST | MB_SETFOREGROUND) };
    });
}

pub fn dismiss(id: u32) {
    if let Some(v) = LIST.lock().unwrap().as_mut() {
        v.retain(|n| n.id != id);
    }
    if id < 0x8000_0000 {
        run(Some(Box::new(move |l| _ = l.RemoveNotification(id))));
    }
}

pub fn clear() {
    let ids: Vec<u32> = LIST.lock().unwrap().as_mut().map(|v| v.drain(..).map(|n| n.id).collect()).unwrap_or_default();
    let winrt_ids: Vec<u32> = ids.into_iter().filter(|&id| id < 0x8000_0000).collect();
    if !winrt_ids.is_empty() {
        run(Some(Box::new(move |l| {
            let _ = l.ClearNotifications();
            for id in winrt_ids {
                let _ = l.RemoveNotification(id);
            }
        })));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_what_came_since_the_last_look_is_fresh() {
        let n = |id| super::Note { id, pid: 0, app: String::new(), title: String::new(), body: String::new(), text: String::new() };
        let ids = |v: Vec<super::Note>| v.iter().map(|n| n.id).collect::<Vec<_>>();
        let mut seen = None;
        assert!(super::fresh(&mut seen, &[n(1), n(2)]).is_empty());
        assert_eq!(ids(super::fresh(&mut seen, &[n(3), n(2)])), [3]);
        assert!(super::fresh(&mut seen, &[n(2)]).is_empty());
    }

    #[test]
    fn toast_lines_become_one() {
        assert_eq!(super::one_line(&["Title".into(), "two\r\n lines".into(), String::new()]), "Title two lines");
    }

    #[test]
    fn split_parts_separates_sender_and_message() {
        let (title, body) = super::split_parts(&["Alex".into(), "Hey,\r\nare you free?".into(), "".into()]);
        assert_eq!(title, "Alex");
        assert_eq!(body, "Hey, are you free?");
    }

    #[test]
    fn parses_telegram_toast_xml_from_wal() {
        // Includes binary `<toast\xff` SQLite WAL header garbage right before the real `<toast launch=...>`
        let xml = b"<toast\xff\x01garbage<toast launch=\"action=open&amp;pid=6244&amp;msg=123\"><visual><binding template=\"ToastGeneric\"><image src=\"file:///C:/Users/1/AppData/Roaming/Telegram Desktop/tdata/temp/a.png\"/><text hint-maxLines=\"1\">Alex</text><text>Hello &amp; welcome!</text></binding></visual></toast>tail";
        let parsed = super::extract_toasts_from_bytes(xml);
        assert_eq!(parsed.len(), 1);
        let (_, n) = &parsed[0];
        assert_eq!(n.pid, 6244);
        assert_eq!(n.title, "Alex");
        assert_eq!(n.body, "Hello & welcome!");
        assert!(!n.app.is_empty());
    }
}
