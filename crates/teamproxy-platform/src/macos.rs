#![cfg(target_os = "macos")]

use crate::{ProcessIdentity, ServiceConfig, ServiceStatus};
use anyhow::{anyhow, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PLATFORM_NAME: &str = "macos";

pub fn default_service_label(pool: &str) -> String {
    format!("com.teamproxy.{pool}")
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn default_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg);
        }
    }
    home_dir().join(".config")
}

pub fn default_bin_dir() -> PathBuf {
    home_dir().join(".local").join("bin")
}

pub fn default_log_dir() -> PathBuf {
    home_dir().join("Library").join("Logs").join("teamproxy")
}

fn launch_agents_dir() -> PathBuf {
    home_dir().join("Library").join("LaunchAgents")
}

fn plist_path(label: &str) -> PathBuf {
    launch_agents_dir().join(format!("{label}.plist"))
}

fn gui_domain() -> String {
    let uid = Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "501".to_string());
    format!("gui/{uid}")
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn render_plist(config: &ServiceConfig) -> String {
    let mut program_args = String::new();
    program_args.push_str(&format!(
        "        <string>{}</string>\n",
        xml_escape(&config.program.to_string_lossy())
    ));
    for arg in &config.args {
        program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }

    let mut env_entries = String::new();
    for (k, v) in &config.env {
        env_entries.push_str(&format!(
            "        <key>{}</key>\n        <string>{}</string>\n",
            xml_escape(k),
            xml_escape(v)
        ));
    }
    let env_block = if env_entries.is_empty() {
        String::new()
    } else {
        format!(
            "    <key>EnvironmentVariables</key>\n    <dict>\n{env_entries}    </dict>\n"
        )
    };

    let log = xml_escape(&config.log_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{program_args}    </array>
{env_block}    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = xml_escape(&config.label),
    )
}

pub fn service_install(config: &ServiceConfig) -> Result<ServiceStatus> {
    if let Some(parent) = config.log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir_all(launch_agents_dir())?;
    let path = plist_path(&config.label);
    let plist = render_plist(config);
    write_atomic_file(&path, plist.as_bytes(), false)?;

    let domain = gui_domain();
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("{domain}/{}", config.label)])
        .status();
    let _ = Command::new("launchctl")
        .args(["enable", &format!("{domain}/{}", config.label)])
        .status();
    let out = Command::new("launchctl")
        .args(["bootstrap", &domain, &path.to_string_lossy()])
        .output()
        .context("failed to run launchctl bootstrap")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("launchctl bootstrap failed: {}", stderr.trim()));
    }
    service_status(&config.label)
}

pub fn service_uninstall(label: &str) -> Result<()> {
    let domain = gui_domain();
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("{domain}/{label}")])
        .status();
    let path = plist_path(label);
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

pub fn service_status(label: &str) -> Result<ServiceStatus> {
    let installed = plist_path(label).exists();
    let out = Command::new("launchctl")
        .arg("list")
        .output()
        .context("failed to run launchctl list")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut loaded = false;
    let mut pid = None;
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 3 && cols[2] == label {
            loaded = true;
            if let Ok(p) = cols[0].parse::<u32>() {
                pid = Some(p);
            }
            break;
        }
    }
    Ok(ServiceStatus {
        label: label.to_string(),
        installed,
        enabled: loaded || installed,
        running: pid.is_some(),
        pid,
        detail: if loaded {
            Some("launchd loaded".to_string())
        } else if installed {
            Some("plist present (not loaded)".to_string())
        } else {
            None
        },
    })
}

pub fn service_start(label: &str) -> Result<()> {
    let domain = gui_domain();
    let path = plist_path(label);
    let target = format!("{domain}/{label}");
    let status = service_status(label)?;
    if !status.enabled && path.exists() {
        let out = Command::new("launchctl")
            .args(["bootstrap", &domain, &path.to_string_lossy()])
            .output()
            .context("launchctl bootstrap failed")?;
        if !out.status.success() {
            return Err(anyhow!(
                "launchctl bootstrap failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    let out = Command::new("launchctl")
        .args(["kickstart", &target])
        .output()
        .context("launchctl kickstart failed")?;
    if !out.status.success() {
        return Err(anyhow!(
            "launchctl kickstart failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub fn service_stop(label: &str) -> Result<()> {
    let domain = gui_domain();
    let out = Command::new("launchctl")
        .args(["bootout", &format!("{domain}/{label}")])
        .output()
        .context("launchctl bootout failed")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !stderr.contains("Could not find service") {
            return Err(anyhow!("launchctl bootout failed: {}", stderr.trim()));
        }
    }
    Ok(())
}

pub fn service_restart(label: &str) -> Result<()> {
    let domain = gui_domain();
    let out = Command::new("launchctl")
        .args(["kickstart", "-k", &format!("{domain}/{label}")])
        .output()
        .context("launchctl kickstart -k failed")?;
    if !out.status.success() {
        service_stop(label)?;
        service_start(label)?;
    }
    Ok(())
}

pub fn read_keychain_secret(service: &str, account: &str) -> Result<Option<String>> {
    let out = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("failed to execute /usr/bin/security")?;
    if !out.status.success() {
        return Ok(None);
    }
    let secret = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if secret.is_empty() {
        Ok(None)
    } else {
        Ok(Some(secret))
    }
}

pub fn open_browser(url: &str) -> Result<()> {
    Command::new("open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to launch macOS open")?;
    Ok(())
}

pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn process_start_token(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let out = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .env("LC_TIME", "C")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn process_command_line(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn terminate_verified_process(expected: &ProcessIdentity) -> Result<bool> {
    if !is_process_alive(expected.pid) {
        return Ok(false);
    }
    if let Some(ref want_token) = expected.start_token {
        let actual = process_start_token(expected.pid);
        if actual.as_deref() != Some(want_token.as_str()) {
            return Err(anyhow!(
                "refused to signal pid {}: start token mismatch (expected {:?}, actual {:?})",
                expected.pid,
                want_token,
                actual
            ));
        }
    }
    if let Some(ref needle) = expected.command_contains {
        let actual = process_command_line(expected.pid).unwrap_or_default();
        if !actual.contains(needle) {
            return Err(anyhow!(
                "refused to signal pid {}: command does not contain {:?}",
                expected.pid,
                needle
            ));
        }
    }
    let _ = Command::new("kill")
        .args(["-TERM", &expected.pid.to_string()])
        .status();
    for _ in 0..40 {
        if !is_process_alive(expected.pid) {
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = Command::new("kill")
        .args(["-KILL", &expected.pid.to_string()])
        .status();
    Ok(true)
}

pub fn send_sighup(pid: u32) -> Result<bool> {
    if !is_process_alive(pid) {
        return Ok(false);
    }
    let status = Command::new("kill")
        .args(["-HUP", &pid.to_string()])
        .status()
        .context("failed to send SIGHUP")?;
    Ok(status.success())
}

pub fn create_private_dir_all(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn write_atomic_file(path: &Path, content: &[u8], secret_mode: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}-{stamp}", std::process::id()));
    let mode = if secret_mode { 0o600 } else { 0o644 };
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
    }
    if secret_mode {
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

pub fn create_multicall_link(target_bin: &Path, bin_dir: &Path, alias_name: &str) -> Result<PathBuf> {
    fs::create_dir_all(bin_dir)?;
    let link_path = bin_dir.join(alias_name);
    if link_path.symlink_metadata().is_ok() {
        fs::remove_file(&link_path)?;
    }
    symlink(target_bin, &link_path)?;
    Ok(link_path)
}

pub fn remove_multicall_link(bin_dir: &Path, alias_name: &str) -> Result<bool> {
    let link_path = bin_dir.join(alias_name);
    if link_path.symlink_metadata().is_ok() {
        fs::remove_file(&link_path)?;
        return Ok(true);
    }
    Ok(false)
}

pub fn resolve_binary_in_path(name: &str) -> Option<PathBuf> {
    let candidate = PathBuf::from(name);
    if name.contains('/') {
        return candidate.is_file().then_some(candidate);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub fn default_tailscale_bin() -> PathBuf {
    let app_bin = PathBuf::from("/Applications/Tailscale.app/Contents/MacOS/Tailscale");
    if app_bin.exists() {
        app_bin
    } else {
        PathBuf::from("tailscale")
    }
}

pub fn default_cursor_auth_file() -> PathBuf {
    home_dir().join(".cursor").join("auth.json")
}

pub fn default_agy_bin_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("agy"));
        }
    }
    out.push(home_dir().join(".local").join("bin").join("agy"));
    out
}

pub fn default_codex_bin_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("codex"));
        }
    }
    out.push(home_dir().join(".local").join("bin").join("codex"));
    out
}

pub fn find_system_cjk_font() -> Option<crate::SystemCjkFont> {
    let candidates: &[(&str, &'static str)] = &[
        ("/System/Library/Fonts/AppleSDGothicNeo.ttc", "Apple SD Gothic Neo"),
        ("/System/Library/Fonts/Supplemental/AppleGothic.ttf", "AppleGothic"),
        ("/Library/Fonts/NanumGothic.ttf", "NanumGothic"),
    ];
    for (raw_path, family) in candidates {
        let path = PathBuf::from(raw_path);
        if let Ok(bytes) = fs::read(&path) {
            if !bytes.is_empty() {
                return Some(crate::SystemCjkFont {
                    family,
                    path,
                    bytes,
                });
            }
        }
    }
    None
}

fn gui_autostart_plist_path() -> PathBuf {
    home_dir()
        .join("Library")
        .join("LaunchAgents")
        .join("com.teamproxy.gui.plist")
}

pub fn autostart_enable(gui_bin: &Path) -> Result<()> {
    let plist_path = gui_autostart_plist_path();
    let prog = xml_escape(&gui_bin.to_string_lossy());
    let log_dir = default_log_dir();
    let _ = fs::create_dir_all(&log_dir);
    let log_str = xml_escape(&log_dir.join("teamproxy-gui.log").to_string_lossy());
    let content = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.teamproxy.gui</string>
  <key>ProgramArguments</key>
  <array>
    <string>{prog}</string>
    <string>--minimized</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <false/>
  <key>StandardOutPath</key>
  <string>{log_str}</string>
  <key>StandardErrorPath</key>
  <string>{log_str}</string>
</dict>
</plist>
"#
    );
    write_atomic_file(&plist_path, content.as_bytes(), false)
}

pub fn autostart_disable() -> Result<()> {
    let plist_path = gui_autostart_plist_path();
    if plist_path.exists() {
        fs::remove_file(&plist_path)?;
    }
    Ok(())
}

pub fn autostart_status() -> bool {
    gui_autostart_plist_path().is_file()
}

pub(crate) struct SignalWatcher {
    sigterm: Option<tokio::signal::unix::Signal>,
    sighup: Option<tokio::signal::unix::Signal>,
}

impl SignalWatcher {
    pub(crate) fn new() -> Self {
        use tokio::signal::unix::{signal, SignalKind};
        Self {
            sigterm: signal(SignalKind::terminate()).ok(),
            sighup: signal(SignalKind::hangup()).ok(),
        }
    }

    pub(crate) async fn next(&mut self) -> crate::ProcessSignal {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => crate::ProcessSignal::Shutdown,
            _ = async {
                if let Some(ref mut s) = self.sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => crate::ProcessSignal::Shutdown,
            _ = async {
                if let Some(ref mut s) = self.sighup {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => crate::ProcessSignal::Reload,
        }
    }
}

pub(crate) fn configure_hidden_command(_cmd: &mut Command) {}

pub(crate) fn configure_hidden_tokio_command(_cmd: &mut tokio::process::Command) {}

pub(crate) fn activate_current_app() {
    // On macOS, winit's `focus_window()` natively invokes
    // `NSApplication::sharedApplication().activateIgnoringOtherApps(true)` and
    // `makeKeyAndOrderFront(None)` without requiring System Events Automation permissions.
}

static REOPEN_HANDLER: std::sync::OnceLock<std::sync::Arc<dyn Fn() + Send + Sync>> =
    std::sync::OnceLock::new();

pub(crate) fn register_app_reopen_handler(callback: std::sync::Arc<dyn Fn() + Send + Sync>) {
    use objc2::ffi::{class_addMethod, object_getClass};
    use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
    use objc2::{msg_send, sel, Encode};

    let _ = REOPEN_HANDLER.set(callback);

    unsafe extern "C-unwind" fn handle_reopen(
        _this: *mut AnyObject,
        _cmd: Sel,
        _sender: *mut AnyObject,
        _has_visible_windows: Bool,
    ) -> Bool {
        if let Some(cb) = REOPEN_HANDLER.get() {
            cb();
        }
        Bool::YES
    }

    let Some(ns_app_cls) = AnyClass::get(c"NSApplication") else {
        return;
    };

    let bool_enc = Bool::ENCODING;
    let Ok(types) = std::ffi::CString::new(format!("{bool_enc}@:@{bool_enc}")) else {
        return;
    };

    unsafe {
        let app: *mut AnyObject = msg_send![ns_app_cls, sharedApplication];
        if app.is_null() {
            return;
        }
        let delegate: *mut AnyObject = msg_send![app, delegate];
        if delegate.is_null() {
            return;
        }
        let retained: *mut AnyObject = msg_send![delegate, retain];
        let cls = object_getClass(delegate as *const AnyObject) as *mut AnyClass;
        if !cls.is_null() {
            let imp: Imp = std::mem::transmute::<
                unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, Bool) -> Bool,
                Imp,
            >(handle_reopen);
            let _ = class_addMethod(
                cls,
                sel!(applicationShouldHandleReopen:hasVisibleWindows:),
                imp,
                types.as_ptr(),
            );
            // Force NSApplication to rebuild its cached delegate selector flags so
            // macOS dispatches Dock icon / Finder / Spotlight reopen events here.
            let nil: *mut AnyObject = std::ptr::null_mut();
            let _: () = msg_send![app, setDelegate: nil];
            let _: () = msg_send![app, setDelegate: retained];
        }
        let _: () = msg_send![retained, release];
    }
}

pub(crate) enum SingleInstanceOutcome {
    Primary(SingleInstanceGuard),
    Secondary { notified: bool },
}

pub(crate) struct SingleInstanceGuard {
    _lock_file: fs::File,
    sock_path: PathBuf,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    slot: std::sync::Arc<crate::ActivationSlot>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SingleInstanceGuard {
    pub(crate) fn set_activation_handler(&self, handler: std::sync::Arc<dyn Fn() + Send + Sync>) {
        self.slot.set_handler(handler);
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&self.sock_path);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn single_instance_socket_path(dir: &Path, app_name: &str) -> PathBuf {
    let direct = dir.join(format!("{app_name}.sock"));
    if direct.as_os_str().len() <= 92 {
        return direct;
    }
    let h = fnv1a_64(dir.to_string_lossy().as_bytes());
    std::env::temp_dir().join(format!("{app_name}-{h:016x}.sock"))
}

pub(crate) fn acquire_single_instance(
    dir: &Path,
    app_name: &str,
    notify_existing: bool,
) -> Result<SingleInstanceOutcome> {
    use std::io::Read;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    fs::create_dir_all(dir)?;
    let lock_path = dir.join(format!("{app_name}.lock"));
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("failed to open single-instance lock {}", lock_path.display()))?;
    let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));

    let sock_path = single_instance_socket_path(dir, app_name);
    match lock_file.try_lock() {
        Ok(()) => {
            if sock_path.exists() {
                let _ = fs::remove_file(&sock_path);
            }
            let listener = UnixListener::bind(&sock_path).with_context(|| {
                format!(
                    "failed to bind single-instance socket {}",
                    sock_path.display()
                )
            })?;
            let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));

            let shutdown = Arc::new(AtomicBool::new(false));
            let slot = Arc::new(crate::ActivationSlot::new());
            let shutdown_bg = Arc::clone(&shutdown);
            let slot_bg = Arc::clone(&slot);
            let handle = thread::Builder::new()
                .name(format!("{app_name}-single-instance"))
                .spawn(move || {
                    for conn in listener.incoming() {
                        if shutdown_bg.load(Ordering::SeqCst) {
                            break;
                        }
                        if let Ok(mut stream) = conn {
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                            let mut buf = [0u8; 32];
                            if let Ok(n) = stream.read(&mut buf) {
                                if buf[..n].starts_with(b"SHOW") {
                                    slot_bg.trigger();
                                }
                            }
                        }
                    }
                })
                .ok();

            Ok(SingleInstanceOutcome::Primary(SingleInstanceGuard {
                _lock_file: lock_file,
                sock_path,
                shutdown,
                slot,
                thread: handle,
            }))
        }
        Err(fs::TryLockError::WouldBlock) => {
            if !notify_existing {
                return Ok(SingleInstanceOutcome::Secondary { notified: false });
            }
            let mut notified = false;
            for _ in 0..10 {
                if let Ok(mut stream) = UnixStream::connect(&sock_path) {
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                    if stream.write_all(b"SHOW\n").is_ok() {
                        let _ = stream.flush();
                        notified = true;
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Ok(SingleInstanceOutcome::Secondary { notified })
        }
        Err(fs::TryLockError::Error(err)) => Err(err.into()),
    }
}
