#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! TeamProxy native desktop GUI (`iced` 0.14) — Korean-first, 3-OS (macOS/Windows/Linux)
//! with GPU (`wgpu`) + software fallback (`tiny-skia`), system CJK font loading,
//! 3-OS pure-Rust system tray, and one-click Always-On autostart.

mod backend;
mod state;
mod theme;
mod tray;
mod views;

use iced::{keyboard, window, Font, Size, Subscription, Theme};
use state::{AppState, Message};
use std::time::Duration;
use tracing_subscriber::EnvFilter;

fn subscription(state: &AppState) -> Subscription<Message> {
    let mut subs = vec![
        iced::time::every(Duration::from_secs(2)).map(|_| Message::TickRefresh),
        window::open_events().map(Message::WindowOpened),
        window::close_requests().map(Message::WindowCloseRequested),
        keyboard::listen().filter_map(escape_message),
    ];
    // Live installer output: only while a one-click CLI install runs.
    if state.any_cli_install_running() {
        subs.push(iced::time::every(Duration::from_millis(400)).map(|_| Message::CliInstallLogTick));
    }
    // Self-update schedule: only with auto-update on (off = zero automatic network requests).
    if state.self_update.auto_update {
        subs.push(iced::time::every(state::UPDATE_SCHEDULE_TICK).map(|_| Message::UpdateScheduleTick));
    }
    if state.self_update.is_installing() {
        subs.push(iced::time::every(state::UPDATE_PROGRESS_TICK).map(|_| Message::UpdateProgressTick));
    }
    Subscription::batch(subs)
}

/// `Esc` (not consumed by a focused widget) closes the topmost modal.
fn escape_message(event: keyboard::Event) -> Option<Message> {
    match event {
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            ..
        } => Some(Message::EscapePressed),
        _ => None,
    }
}

/// Diagnostics go to stderr; `RUST_LOG` overrides the default `warn` level (same as the CLI).
fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")))
        .with_writer(std::io::stderr)
        .try_init();
}

fn title(state: &AppState) -> String {
    format!(
        "TeamProxy v{} — {} 풀",
        backend::APP_VERSION,
        backend::pool_display_label(state.selected_pool)
    )
}

fn app_theme(state: &AppState) -> Theme {
    state.theme_mode.to_iced_theme()
}

/// Hand the single-instance guard to the booting state, keeping no copy behind.
fn take_boot_guard<T>(slot: &std::sync::Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn main_window_settings() -> window::Settings {
    window::Settings {
        size: Size::new(1180.0, 780.0),
        min_size: Some(Size::new(920.0, 620.0)),
        position: window::Position::Centered,
        icon: tray::decode_window_icon(),
        exit_on_close_request: false,
        ..Default::default()
    }
}

pub fn main() -> iced::Result {
    // Initialize pure-Rust TLS provider before any HTTPS calls.
    teamproxy_core::tls::ensure_crypto_provider();
    init_tracing();

    let start_minimized = std::env::args().any(|a| a == "--minimized");

    // Enforce OS-kernel single-instance guard before creating any window or system tray.
    // A duplicate launch sends a local IPC activation signal to restore the existing window
    // (unless `--minimized` autostart) and exits cleanly.
    let instance_guard = match teamproxy_platform::acquire_gui_single_instance(
        state::GUI_INSTANCE_NAME,
        !start_minimized,
    ) {
        Ok(teamproxy_platform::SingleInstanceAcquisition::Primary(guard)) => {
            Some(std::sync::Arc::new(guard))
        }
        Ok(teamproxy_platform::SingleInstanceAcquisition::Secondary { .. }) => return Ok(()),
        Err(err) => {
            tracing::warn!("단일 인스턴스 잠금 초기화 경고: {err}");
            None
        }
    };

    let cjk_font = teamproxy_platform::find_system_cjk_font();
    let default_font = cjk_font
        .as_ref()
        .map(|f| Font::with_name(f.family))
        .unwrap_or(Font::DEFAULT);
    let font_bytes = cjk_font.map(|f| f.bytes);

    // The guard moves into the state (boot runs once): the state must be its only owner, so the
    // update relaunch can really release the lock before starting the new GUI.
    let instance_guard = std::sync::Mutex::new(instance_guard);
    let mut app = iced::application(
        move || AppState::boot(None, start_minimized, take_boot_guard(&instance_guard)),
        AppState::update,
        views::view,
    )
    .title(title)
    .theme(app_theme)
    .subscription(subscription)
    .default_font(default_font)
    .antialiasing(true)
    .window(main_window_settings())
    .exit_on_close_request(false);
    if let Some(bytes) = font_bytes {
        app = app.font(bytes);
    }
    app.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_takes_the_instance_guard_without_keeping_a_copy() {
        let guard = std::sync::Arc::new(7u8);
        let slot = std::sync::Mutex::new(Some(guard.clone()));
        let taken = take_boot_guard(&slot);
        assert!(taken.is_some());
        assert!(slot.lock().unwrap().is_none());
        drop(taken);
        // Only the test's own handle is left: the state would be the sole owner.
        assert_eq!(std::sync::Arc::strong_count(&guard), 1);
        assert!(take_boot_guard(&slot).is_none());
    }

    #[test]
    fn main_window_settings_keeps_app_resident_in_tray_on_close() {
        let win = main_window_settings();
        assert!(!win.exit_on_close_request);
    }

    #[test]
    fn only_a_plain_escape_press_closes_modals() {
        let press = |key: keyboard::Key| keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::default(),
            text: None,
            repeat: false,
        };
        assert!(matches!(
            escape_message(press(keyboard::Key::Named(keyboard::key::Named::Escape))),
            Some(Message::EscapePressed)
        ));
        assert!(escape_message(press(keyboard::Key::Named(keyboard::key::Named::Enter))).is_none());
        assert!(escape_message(press(keyboard::Key::Character("a".into()))).is_none());
    }
}
