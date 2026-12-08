//! Pure-Rust 3-OS system tray & embedded brand icon decoder.
//!
//! Uses `tray-icon` 0.28 (`default-features = false, features = ["ksni"]`):
//! - macOS: Cocoa NSStatusItem (`objc2-app-kit`)
//! - Windows: Win32 Shell_NotifyIcon (`windows-sys`)
//! - Linux: Pure-Rust D-Bus StatusNotifierItem (`ksni`, zero GTK/libappindicator C headers)

use tokio::sync::mpsc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon as TrayIconImage, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const WINDOW_ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
const TRAY_ICON_PNG: &[u8] = include_bytes!("../assets/tray-icon.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    OpenDashboard,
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

/// Decode embedded `icon.png` into an `iced::window::Icon`.
pub fn decode_window_icon() -> Option<iced::window::Icon> {
    let (rgba, w, h) = decode_png_rgba(WINDOW_ICON_PNG)?;
    iced::window::icon::from_rgba(rgba, w, h).ok()
}

pub struct SystemTrayHandle {
    _tray: TrayIcon,
    status_item: MenuItem,
}

impl SystemTrayHandle {
    pub fn set_always_on_status(&self, always_on: bool) {
        self.status_item.set_text(always_on_menu_label(always_on));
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
    let status_item = MenuItem::new(always_on_menu_label(always_on), false, None);
    let quit_item = MenuItem::new("완전 종료", true, None);
    let open_id = open_item.id().clone();
    let quit_id = quit_item.id().clone();

    let _ = menu.append(&open_item);
    let _ = menu.append(&status_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit_item);

    let tx_menu = tx.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |ev: MenuEvent| {
        if ev.id == open_id {
            let _ = tx_menu.send(TrayCommand::OpenDashboard);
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
        }),
        rx,
    )
}
