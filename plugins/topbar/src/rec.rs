//! Thin launcher bridge to the standalone `rust-rec.exe` WinRust plugin (Win+Shift+R).
//! Keeps Media Foundation and screen encoding completely isolated out of `topbar.exe`.
use std::path::PathBuf;
use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::GetSystemMetrics};

fn find_plugin() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("rust-rec.exe"));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("rust-rec").join("rust-rec.exe"));
            }
        }
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        let pf = PathBuf::from(pf);
        candidates.push(pf.join("rust-rec").join("rust-rec.exe"));
        candidates.push(pf.join("topbar").join("rust-rec.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Launches `rust-rec.exe` (which toggles start/stop on its own via single-instance check).
pub fn toggle() {
    let bar = super::BAR.load(std::sync::atomic::Ordering::Relaxed) as HWND;
    let bin = find_plugin().unwrap_or_else(|| PathBuf::from("rust-rec.exe"));
    if std::process::Command::new(&bin).spawn().is_err() && !bar.is_null() {
        unsafe {
            super::KillTimer(bar, 2);
            super::show_tip(
                t!(
                    "Плагин rust-rec.exe не найден рядом с topbar.exe",
                    "Plugin rust-rec.exe not found next to topbar.exe",
                    ja: "rust-rec.exe が topbar.exe の横に見つかりません",
                    pt: "Plugin rust-rec.exe não encontrado ao lado de topbar.exe",
                    zh: "未在 topbar.exe 同目录找到插件 rust-rec.exe",
                    es: "No se encontró el plugin rust-rec.exe junto a topbar.exe",
                    de: "Plugin rust-rec.exe wurde neben topbar.exe nicht gefunden",
                    fr: "Plugin rust-rec.exe introuvable à côté de topbar.exe",
                    tr: "rust-rec.exe eklentisi topbar.exe yanında bulunamadı",
                    tw: "在 topbar.exe 旁找不到外掛程式 rust-rec.exe",
                    ko: "topbar.exe 옆에서 rust-rec.exe 플러그인을 찾을 수 없습니다"
                )
                .to_string(),
                GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_CXSCREEN) / 2,
            );
            super::SetTimer(bar, 6, 3000, None);
        }
    }
}

/// Shows a confirmation toast above the bar after `rust-rec.exe` saves a recording and posts `SNIP(4)`.
pub(crate) unsafe fn notice(bar: HWND) {
    let last_path = std::env::temp_dir().join("winrust-rec-last.txt");
    let name = std::fs::read_to_string(&last_path).ok().map(|s| s.trim().to_string()).unwrap_or_default();
    let _ = std::fs::remove_file(&last_path);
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
        GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_CXSCREEN) / 2,
    );
    super::SetTimer(bar, 6, 3000, None);
}
