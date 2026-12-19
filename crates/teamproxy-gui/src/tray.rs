//! Pure-Rust 3-OS system tray & embedded brand icon decoder.
//!
//! Uses `tray-icon` 0.28 (`default-features = false, features = ["ksni"]`):
//! - macOS: Cocoa NSStatusItem (`objc2-app-kit`)
//! - Windows: Win32 Shell_NotifyIcon (`windows-sys`)
//! - Linux: Pure-Rust D-Bus StatusNotifierItem (`ksni`, zero GTK/libappindicator C headers)

use tokio::sync::mpsc;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon as TrayIconImage, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const WINDOW_ICON_ICO: &[u8] = include_bytes!("../assets/icon.ico");
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
const TRAY_ICON_PNG: &[u8] = include_bytes!("../assets/tray-icon.png");

/// Menu label for the always-relay toggle item in the system tray / menu bar.
pub const GEMINI_RELAY_MENU_LABEL: &str = "Gemini 웹 중계";
/// Menu label for the Codex ChatGPT Dot mode toggle in the system tray / menu bar.
pub const CODEX_DOT_MENU_LABEL: &str = "ChatGPT Dot 연동 (Codex)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    OpenDashboard,
    ToggleGeminiRelay,
    ToggleCodexDot,
    QuitApp,
}

fn decode_png_rgba(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    Some((buf, info.width, info.height))
}

/// Extract a PNG image of at most 256×256 from embedded `icon.ico` (prefers 64×64 or 256×256)
/// so Win32 `CreateIcon` (`ICON_SMALL`) and Linux X11/Wayland window icons always succeed crisply.
fn extract_ico_png(ico: &[u8], preferred_size: u32) -> Option<&[u8]> {
    if ico.len() < 6 {
        return None;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if ico.len() < 6 + count * 16 {
        return None;
    }
    let mut best: Option<(u32, &[u8])> = None;
    for i in 0..count {
        let off = 6 + i * 16;
        let w = if ico[off] == 0 { 256 } else { ico[off] as u32 };
        let size = u32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]])
            as usize;
        let data_off =
            u32::from_le_bytes([ico[off + 12], ico[off + 13], ico[off + 14], ico[off + 15]])
                as usize;
        let slice = ico.get(data_off..data_off.checked_add(size)?)?;
        if !slice.starts_with(b"\x89PNG") {
            continue;
        }
        if w == preferred_size {
            return Some(slice);
        }
        if w <= 256 && best.is_none_or(|(bw, _)| w > bw) {
            best = Some((w, slice));
        }
    }
    best.map(|(_, s)| s)
}

/// Decode an embedded crisp 64×64 (or <=256×256) PNG icon into an `iced::window::Icon`.
pub fn decode_window_icon() -> Option<iced::window::Icon> {
    let png_bytes = extract_ico_png(WINDOW_ICON_ICO, 64).unwrap_or(WINDOW_ICON_PNG);
    let (rgba, w, h) = decode_png_rgba(png_bytes)?;
    iced::window::icon::from_rgba(rgba, w, h).ok()
}

pub struct SystemTrayHandle {
    _tray: TrayIcon,
    status_item: MenuItem,
    gemini_relay_item: CheckMenuItem,
    codex_dot_item: CheckMenuItem,
}

impl SystemTrayHandle {
    pub fn set_always_on_status(&self, always_on: bool) {
        self.status_item.set_text(always_on_menu_label(always_on));
    }

    pub fn set_gemini_relay_checked(&self, enabled: bool) {
        if self.gemini_relay_item.is_checked() != enabled {
            self.gemini_relay_item.set_checked(enabled);
        }
    }

    pub fn set_codex_dot_checked(&self, enabled: bool) {
        if self.codex_dot_item.is_checked() != enabled {
            self.codex_dot_item.set_checked(enabled);
        }
    }
}

fn always_on_menu_label(always_on: bool) -> &'static str {
    if always_on {
        "메뉴바 상주 중 · 로그인 자동 시작: 켜짐"
    } else {
        "메뉴바 상주 중 · 로그인 자동 시작: 꺼짐"
    }
}

/// Initialize the OS system tray icon + menu, OS reopen hook (e.g. macOS Dock click),
/// and single-instance local IPC activation handler on the main thread. Always returns
/// the command channel so Dock/IPC reopen events work even if no tray exists.
pub fn init_system_tray(
    always_on: bool,
    gemini_relay_enabled: bool,
    codex_dot_enabled: bool,
    instance_guard: Option<&teamproxy_platform::SingleInstanceGuard>,
) -> (Option<SystemTrayHandle>, mpsc::UnboundedReceiver<TrayCommand>) {
    let (tx, rx) = mpsc::unbounded_channel::<TrayCommand>();

    let tx_reopen = tx.clone();
    teamproxy_platform::register_app_reopen_handler(std::sync::Arc::new(move || {
        let _ = tx_reopen.send(TrayCommand::OpenDashboard);
    }));

    if let Some(guard) = instance_guard {
        let tx_ipc = tx.clone();
        guard.set_activation_handler(std::sync::Arc::new(move || {
            let _ = tx_ipc.send(TrayCommand::OpenDashboard);
        }));
    }

    let Some((rgba, w, h)) = decode_png_rgba(TRAY_ICON_PNG) else {
        return (None, rx);
    };
    let Ok(icon) = TrayIconImage::from_rgba(rgba, w, h) else {
        return (None, rx);
    };

    let menu = Menu::new();
    let open_item = MenuItem::new("대시보드 열기", true, None);
    let gemini_relay_item =
        CheckMenuItem::new(GEMINI_RELAY_MENU_LABEL, true, gemini_relay_enabled, None);
    let codex_dot_item =
        CheckMenuItem::new(CODEX_DOT_MENU_LABEL, true, codex_dot_enabled, None);
    let status_item = MenuItem::new(always_on_menu_label(always_on), false, None);
    let quit_item = MenuItem::new("완전 종료", true, None);
    let open_id = open_item.id().clone();
    let gemini_relay_id = gemini_relay_item.id().clone();
    let codex_dot_id = codex_dot_item.id().clone();
    let quit_id = quit_item.id().clone();

    let _ = menu.append(&open_item);
    let _ = menu.append(&gemini_relay_item);
    let _ = menu.append(&codex_dot_item);
    let _ = menu.append(&status_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit_item);

    let tx_menu = tx.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |ev: MenuEvent| {
        if ev.id == open_id {
            let _ = tx_menu.send(TrayCommand::OpenDashboard);
        } else if ev.id == gemini_relay_id {
            let _ = tx_menu.send(TrayCommand::ToggleGeminiRelay);
        } else if ev.id == codex_dot_id {
            let _ = tx_menu.send(TrayCommand::ToggleCodexDot);
        } else if ev.id == quit_id {
            let _ = tx_menu.send(TrayCommand::QuitApp);
        }
    })));

    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
        | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } = ev
        {
            let _ = tx.send(TrayCommand::OpenDashboard);
        }
    }));

    let tray = match TrayIconBuilder::new()
        .with_tooltip("TeamProxy — AI 풀 로컬 프록시")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[teamproxy-gui] 시스템 트레이 초기화 실패: {e}");
            return (None, rx);
        }
    };

    (
        Some(SystemTrayHandle {
            _tray: tray,
            status_item,
            gemini_relay_item,
            codex_dot_item,
        }),
        rx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_labels_and_commands_cover_gemini_relay() {
        assert_eq!(GEMINI_RELAY_MENU_LABEL, "Gemini 웹 중계");
        assert_eq!(CODEX_DOT_MENU_LABEL, "ChatGPT Dot 연동 (Codex)");
        assert!(always_on_menu_label(true).contains("켜짐"));
        assert!(always_on_menu_label(false).contains("꺼짐"));
        assert_ne!(TrayCommand::OpenDashboard, TrayCommand::ToggleGeminiRelay);
        assert_ne!(TrayCommand::ToggleGeminiRelay, TrayCommand::ToggleCodexDot);
        assert_ne!(TrayCommand::ToggleGeminiRelay, TrayCommand::QuitApp);
    }
}
