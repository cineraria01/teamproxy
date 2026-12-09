//! Cross-platform OS isolation layer for teamproxy.
//!
//! All OS-specific implementations (macOS launchd/Keychain, Linux systemd/procfs,
//! Windows schtasks/PowerShell) live exclusively inside `macos.rs`, `linux.rs`,
//! and `windows.rs`. Common crates call only the platform-neutral API here.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows;
// Pure Windows script/XML renderers: also built under `test` on every OS so they are checked everywhere.
#[cfg(any(target_os = "windows", test))]
mod windows_render;

#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(target_os = "windows")]
use windows as imp;

/// Configuration for installing or managing a pool background service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// Pool identifier: "claude", "codex", "agy", "grok", "cursor".
    pub pool: String,
    /// Service label / unit name (e.g. `com.teamproxy.claude` or `kr.selvi.teamproxy.claude`).
    pub label: String,
    /// Absolute path to the executable to run.
    pub program: PathBuf,
    /// Arguments passed to the executable (e.g. `["server"]`).
    pub args: Vec<String>,
    /// Extra environment variables (e.g. `TEAMCLAUDE_CONFIG`, `TEAMCLAUDE_PROVIDER`).
    pub env: Vec<(String, String)>,
    /// Log file path for stdout/stderr redirection.
    pub log_path: PathBuf,
}

impl ServiceConfig {
    /// Default service label for a given pool on the current OS.
    pub fn default_label(pool: &str) -> String {
        imp::default_service_label(pool)
    }
}

/// Live status of a registered OS background service.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceStatus {
    pub label: String,
    pub installed: bool,
    pub enabled: bool,
    pub running: bool,
    pub pid: Option<u32>,
    pub detail: Option<String>,
}

/// Recorded process identity used to verify a process before signalling it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_token: Option<String>,
    pub command_contains: Option<String>,
}

/// Name of the current platform (`"macos"`, `"linux"`, `"windows"`).
pub fn platform_name() -> &'static str {
    imp::PLATFORM_NAME
}

/// User home directory.
pub fn home_dir() -> PathBuf {
    imp::home_dir()
}

/// Default configuration directory (`~/.config` or `XDG_CONFIG_HOME`).
pub fn default_config_dir() -> PathBuf {
    imp::default_config_dir()
}

/// Default user binary directory (`~/.local/bin` or `%USERPROFILE%\.local\bin`).
pub fn default_bin_dir() -> PathBuf {
    imp::default_bin_dir()
}

/// Default service log directory.
pub fn default_log_dir() -> PathBuf {
    imp::default_log_dir()
}

/// Expand leading `~` or `~/` to the user's home directory.
pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

/// Install and enable an OS-managed user service for a pool.
pub fn service_install(config: &ServiceConfig) -> Result<ServiceStatus> {
    imp::service_install(config)
}

/// Stop, disable, and remove an OS-managed user service for a pool.
pub fn service_uninstall(label: &str) -> Result<()> {
    imp::service_uninstall(label)
}

/// Query status of an OS-managed user service.
pub fn service_status(label: &str) -> Result<ServiceStatus> {
    imp::service_status(label)
}

/// Start an installed OS-managed user service.
pub fn service_start(label: &str) -> Result<()> {
    imp::service_start(label)
}

/// Stop an installed OS-managed user service.
pub fn service_stop(label: &str) -> Result<()> {
    imp::service_stop(label)
}

/// Restart an installed OS-managed user service.
pub fn service_restart(label: &str) -> Result<()> {
    imp::service_restart(label)
}

/// Read a secret from the OS keychain / secret store (macOS Keychain, Linux secret-tool/file, Windows secret file).
pub fn read_keychain_secret(service: &str, account: &str) -> Result<Option<String>> {
    imp::read_keychain_secret(service, account)
}

/// Open a URL in the user's default browser (non-blocking, best-effort).
pub fn open_browser(url: &str) -> Result<()> {
    imp::open_browser(url)
}

/// Check whether a process with the given PID is currently alive.
pub fn is_process_alive(pid: u32) -> bool {
    imp::is_process_alive(pid)
}

/// Return a stable process start token (`ps lstart` on macOS, `linux:<boot_id>:<starttime>` on Linux, creation time on Windows).
pub fn process_start_token(pid: u32) -> Option<String> {
    imp::process_start_token(pid)
}

/// Verify that `pid` matches `expected` identity and terminate it gracefully (or forcefully after timeout).
pub fn terminate_verified_process(expected: &ProcessIdentity) -> Result<bool> {
    imp::terminate_verified_process(expected)
}

/// Send SIGHUP to a live process on Unix (returns Ok(false) on Windows where SIGHUP does not exist).
pub fn send_sighup(pid: u32) -> Result<bool> {
    imp::send_sighup(pid)
}

/// Write file atomically via temp file + fsync + rename (with Windows antivirus/indexer retry and Unix 0600 permissions).
pub fn write_atomic_file(path: &Path, content: &[u8], secret_mode: bool) -> Result<()> {
    imp::write_atomic_file(path, content, secret_mode)
}

/// Create `path` and its missing parents as private directories (Unix: mode 0700 for the ones
/// created, and `path` itself is set to 0700 even when it already existed; Windows: plain create —
/// the profile ACLs already keep it to the user).
pub fn create_private_dir_all(path: &Path) -> Result<()> {
    imp::create_private_dir_all(path)
}

/// Create a multicall link or launcher shim for `alias_name` pointing to `target_bin` inside `bin_dir`.
pub fn create_multicall_link(target_bin: &Path, bin_dir: &Path, alias_name: &str) -> Result<PathBuf> {
    imp::create_multicall_link(target_bin, bin_dir, alias_name)
}

/// Remove a previously created multicall link or shim if present.
pub fn remove_multicall_link(bin_dir: &Path, alias_name: &str) -> Result<bool> {
    imp::remove_multicall_link(bin_dir, alias_name)
}

/// Resolve a binary name against `PATH` (handling `.exe`/`.com` on Windows).
pub fn resolve_binary_in_path(name: &str) -> Option<PathBuf> {
    imp::resolve_binary_in_path(name)
}

/// Return the default Tailscale CLI executable path for this platform.
pub fn default_tailscale_bin() -> PathBuf {
    imp::default_tailscale_bin()
}

/// Return Cursor CLI's default local auth file path for this platform.
pub fn default_cursor_auth_file() -> PathBuf {
    imp::default_cursor_auth_file()
}

/// Return the platform-specific default agy binary candidates.
pub fn default_agy_bin_candidates() -> Vec<PathBuf> {
    imp::default_agy_bin_candidates()
}

/// Return the platform-specific default codex binary candidates.
pub fn default_codex_bin_candidates() -> Vec<PathBuf> {
    imp::default_codex_bin_candidates()
}

/// System CJK font discovered on the host OS for crisp Korean/CJK rendering in native GUI.
#[derive(Debug, Clone)]
pub struct SystemCjkFont {
    /// Font family name matching the font file's internal `name` table (e.g. `"Apple SD Gothic Neo"`, `"Malgun Gothic"`, `"Noto Sans CJK KR"`).
    pub family: &'static str,
    /// Absolute path on disk where the font was loaded from.
    pub path: PathBuf,
    /// Raw TTF/OTF/TTC font bytes ready to pass to `iced::font::load` / `Application::font`.
    pub bytes: Vec<u8>,
}

/// Locate and load a system Korean/CJK font on the current OS (macOS/Linux/Windows).
pub fn find_system_cjk_font() -> Option<SystemCjkFont> {
    imp::find_system_cjk_font()
}

/// Register the TeamProxy GUI binary to launch automatically on user login (`--minimized`).
pub fn autostart_enable(gui_bin: &Path) -> Result<()> {
    imp::autostart_enable(gui_bin)
}

/// Remove the OS login autostart registration for TeamProxy GUI.
pub fn autostart_disable() -> Result<()> {
    imp::autostart_disable()
}

/// Check whether TeamProxy GUI login autostart is currently registered on this OS.
pub fn autostart_status() -> bool {
    imp::autostart_status()
}

/// Configure a `std::process::Command` so background child processes never flash a
/// visible console/CMD window on Windows (`CREATE_NO_WINDOW`). No-op on Unix.
pub fn configure_hidden_command(cmd: &mut std::process::Command) {
    imp::configure_hidden_command(cmd);
}

/// Configure a `tokio::process::Command` so background child processes never flash a
/// visible console/CMD window on Windows (`CREATE_NO_WINDOW`). No-op on Unix.
pub fn configure_hidden_tokio_command(cmd: &mut tokio::process::Command) {
    imp::configure_hidden_tokio_command(cmd);
}

/// Bring the current GUI application window/process to the foreground on the host OS.
pub fn activate_current_app() {
    imp::activate_current_app();
}

/// Register a callback invoked when the OS asks an already-running GUI app to reopen
/// its main window (for example, clicking the macOS Dock icon or launching the `.app`
/// bundle again while the window is hidden in the system tray).
pub fn register_app_reopen_handler(callback: std::sync::Arc<dyn Fn() + Send + Sync>) {
    imp::register_app_reopen_handler(callback);
}

/// Result of acquiring the per-user GUI single-instance OS kernel lock.
pub enum SingleInstanceAcquisition {
    /// This process acquired the kernel lock and is the primary GUI instance.
    /// Hold [`SingleInstanceGuard`] for the lifetime of the app; dropping it
    /// stops the activation listener and releases the kernel lock.
    Primary(SingleInstanceGuard),
    /// Another GUI instance already holds the kernel lock.
    /// `notified` is `true` when an activation signal was delivered to bring
    /// the existing window to the foreground.
    Secondary { notified: bool },
}

/// Platform-neutral activation callback slot shared by OS single-instance listeners.
pub(crate) struct ActivationSlot {
    handler: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    pending: std::sync::atomic::AtomicBool,
}

impl ActivationSlot {
    pub(crate) fn new() -> Self {
        Self {
            handler: std::sync::Mutex::new(None),
            pending: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn trigger(&self) {
        let cb = {
            let guard = self.handler.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref cb) = *guard {
                Some(std::sync::Arc::clone(cb))
            } else {
                self.pending.store(true, std::sync::atomic::Ordering::SeqCst);
                None
            }
        };
        if let Some(cb) = cb {
            cb();
        }
    }

    pub(crate) fn set_handler(&self, cb: std::sync::Arc<dyn Fn() + Send + Sync>) {
        let replay = {
            let mut guard = self.handler.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(std::sync::Arc::clone(&cb));
            self.pending.swap(false, std::sync::atomic::Ordering::SeqCst)
        };
        if replay {
            cb();
        }
    }
}

/// Live OS kernel lock and local IPC listener guard for the primary GUI instance.
pub struct SingleInstanceGuard(imp::SingleInstanceGuard);

impl SingleInstanceGuard {
    /// Register the callback invoked whenever a secondary launch asks to show/focus
    /// the existing GUI window. Any activation received before registration replays immediately.
    pub fn set_activation_handler(&self, handler: std::sync::Arc<dyn Fn() + Send + Sync>) {
        self.0.set_activation_handler(handler);
    }
}

/// Acquire the per-user GUI single-instance OS kernel lock under `default_config_dir()`.
///
/// If another instance already holds the lock:
/// - `notify_existing = true`: sends an activation signal over local IPC so the running
///   instance restores/focuses its window, then returns `Secondary { notified }`.
/// - `notify_existing = false` (e.g. `--minimized` login autostart): returns
///   `Secondary { notified: false }` quietly without disturbing the running instance.
pub fn acquire_gui_single_instance(
    app_name: &str,
    notify_existing: bool,
) -> Result<SingleInstanceAcquisition> {
    acquire_single_instance_in(&default_config_dir(), app_name, notify_existing)
}

/// Acquire a single-instance OS kernel lock rooted at an explicit directory (primarily for tests).
pub fn acquire_single_instance_in(
    dir: &Path,
    app_name: &str,
    notify_existing: bool,
) -> Result<SingleInstanceAcquisition> {
    match imp::acquire_single_instance(dir, app_name, notify_existing)? {
        imp::SingleInstanceOutcome::Primary(guard) => {
            Ok(SingleInstanceAcquisition::Primary(SingleInstanceGuard(guard)))
        }
        imp::SingleInstanceOutcome::Secondary { notified } => {
            Ok(SingleInstanceAcquisition::Secondary { notified })
        }
    }
}

/// Platform-neutral process signal classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessSignal {
    /// SIGINT / SIGTERM on Unix or Ctrl-C on Windows.
    Shutdown,
    /// SIGHUP live reload on Unix (never emitted on Windows).
    Reload,
}

/// Async watcher for OS process shutdown and live-reload signals.
pub struct SignalWatcher(imp::SignalWatcher);

impl SignalWatcher {
    pub fn new() -> Self {
        Self(imp::SignalWatcher::new())
    }

    pub async fn next(&mut self) -> ProcessSignal {
        self.0.next().await
    }
}

impl Default for SignalWatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn create_private_dir_all_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "tp-private-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let leaf = base.join("a").join("b");
        create_private_dir_all(&leaf).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&leaf), 0o700);
        assert_eq!(mode(&base.join("a")), 0o700);
        // An existing, looser folder is tightened.
        std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir_all(&leaf).unwrap();
        assert_eq!(mode(&leaf), 0o700);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn expand_tilde_handles_home() {
        let home = home_dir();
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("~/.config/teamclaude.json"), home.join(".config/teamclaude.json"));
        assert_eq!(expand_tilde("/tmp/x"), PathBuf::from("/tmp/x"));
    }

    #[test]
    fn current_process_is_alive_and_has_token() {
        let pid = std::process::id();
        assert!(is_process_alive(pid));
        assert!(process_start_token(pid).is_some());
    }

    #[test]
    fn atomic_file_write_roundtrip() {
        let dir = std::env::temp_dir().join(format!("teamproxy-plat-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test.json");
        write_atomic_file(&path, b"{\"ok\":true}\n", true).unwrap();
        let read = std::fs::read_to_string(&path).unwrap();
        assert_eq!(read, "{\"ok\":true}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_cjk_font_lookup_succeeds_without_panicking() {
        let font = find_system_cjk_font();
        if let Some(f) = font {
            assert!(!f.family.is_empty());
            assert!(!f.bytes.is_empty());
            assert!(f.path.exists());
        }
    }

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "tp-si-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn single_instance_blocks_second_and_notifies_primary() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let dir = unique_test_dir("notify");
        let primary = match acquire_single_instance_in(&dir, "tp-test-gui", true).unwrap() {
            SingleInstanceAcquisition::Primary(g) => g,
            SingleInstanceAcquisition::Secondary { .. } => panic!("expected primary"),
        };

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        primary.set_activation_handler(Arc::new(move || {
            hits_cb.fetch_add(1, Ordering::SeqCst);
        }));

        // Secondary launch with notify_existing=true must fail to become primary and notify primary.
        match acquire_single_instance_in(&dir, "tp-test-gui", true).unwrap() {
            SingleInstanceAcquisition::Primary(_) => panic!("duplicate launch must be blocked"),
            SingleInstanceAcquisition::Secondary { notified } => assert!(notified),
        }

        // Wait briefly for the listener thread to dispatch callback.
        for _ in 0..40 {
            if hits.load(Ordering::SeqCst) >= 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Secondary launch with notify_existing=false (--minimized) must NOT trigger activation.
        match acquire_single_instance_in(&dir, "tp-test-gui", false).unwrap() {
            SingleInstanceAcquisition::Primary(_) => panic!("minimized duplicate must be blocked"),
            SingleInstanceAcquisition::Secondary { notified } => assert!(!notified),
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Dropping primary releases kernel lock so a fresh launch becomes primary again.
        drop(primary);
        match acquire_single_instance_in(&dir, "tp-test-gui", true).unwrap() {
            SingleInstanceAcquisition::Primary(g2) => drop(g2),
            SingleInstanceAcquisition::Secondary { .. } => {
                panic!("lock must be released after primary exits")
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_instance_replays_early_activation_when_handler_registered() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let dir = unique_test_dir("early");
        let primary = match acquire_single_instance_in(&dir, "tp-test-early", true).unwrap() {
            SingleInstanceAcquisition::Primary(g) => g,
            SingleInstanceAcquisition::Secondary { .. } => panic!("expected primary"),
        };

        // Secondary fires BEFORE primary calls set_activation_handler.
        match acquire_single_instance_in(&dir, "tp-test-early", true).unwrap() {
            SingleInstanceAcquisition::Secondary { notified } => assert!(notified),
            SingleInstanceAcquisition::Primary(_) => panic!("duplicate must be blocked"),
        }
        std::thread::sleep(std::time::Duration::from_millis(80));

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        primary.set_activation_handler(Arc::new(move || {
            hits_cb.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        drop(primary);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_instance_recovers_after_stale_files_left_behind() {
        let dir = unique_test_dir("stale");
        // Simulate leftover lock + stale socket/ipc files after a hard crash (no live lock holder).
        std::fs::write(dir.join("tp-test-stale.lock"), b"stale").unwrap();
        std::fs::write(dir.join("tp-test-stale.sock"), b"stale").unwrap();
        std::fs::write(dir.join("tp-test-stale.ipc"), b"12345 stale").unwrap();

        let primary = match acquire_single_instance_in(&dir, "tp-test-stale", true).unwrap() {
            SingleInstanceAcquisition::Primary(g) => g,
            SingleInstanceAcquisition::Secondary { .. } => {
                panic!("stale files without live kernel lock must not block primary")
            }
        };
        drop(primary);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
