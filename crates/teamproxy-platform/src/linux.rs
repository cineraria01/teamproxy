#![cfg(target_os = "linux")]

use crate::{ProcessIdentity, ServiceConfig, ServiceStatus};
use anyhow::{anyhow, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

pub const PLATFORM_NAME: &str = "linux";

pub fn default_service_label(pool: &str) -> String {
    match pool {
        "cursor" => "teambuild".to_string(),
        other => format!("team{other}"),
    }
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
    home_dir().join(".local").join("state").join("teamproxy").join("logs")
}

fn systemd_user_dir() -> PathBuf {
    default_config_dir().join("systemd").join("user")
}

fn unit_path(label: &str) -> PathBuf {
    let name = if label.ends_with(".service") {
        label.to_string()
    } else {
        format!("{label}.service")
    };
    systemd_user_dir().join(name)
}

/// One systemd word: `%` doubled (systemd expands `%h`, `%u`… specifiers in `ExecStart=` and
/// `Environment=`), quoted with C escapes when it holds whitespace, `"` or `\`.
fn systemd_escape(arg: &str) -> String {
    let arg = arg.replace('%', "%%");
    if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\') {
        format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        arg
    }
}

/// `ExecStart=` word: additionally `$` → `$$`, since systemd substitutes `$VAR` there.
fn systemd_exec_word(arg: &str) -> String {
    systemd_escape(&arg.replace('$', "$$"))
}

/// Words of a systemd value line, undoing [`systemd_escape`] (quotes, `\\`/`\"`, `%%`).
fn systemd_words(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut chars = value.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let Some(&first) = chars.peek() else { break };
        let mut word = String::new();
        if first == '"' {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => word.extend(chars.next()),
                    other => word.push(other),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                if c == '\\' {
                    word.extend(chars.next());
                } else {
                    word.push(c);
                }
            }
        }
        words.push(word.replace("%%", "%"));
    }
    words
}

/// Value of `key` from the unit's `Environment=` lines (the inverse of [`render_unit`]).
fn unit_env_value(unit: &str, key: &str) -> Option<String> {
    let mut found = None;
    for line in unit.lines() {
        let Some(rest) = line.trim().strip_prefix("Environment=") else {
            continue;
        };
        for word in systemd_words(rest) {
            if let Some((k, v)) = word.split_once('=') {
                if k == key {
                    found = Some(v.to_string());
                }
            }
        }
    }
    found
}

/// Environment value `key` recorded in the installed unit of `label`.
pub(crate) fn service_env_value(label: &str, key: &str) -> Option<String> {
    unit_env_value(&fs::read_to_string(unit_path(label)).ok()?, key)
}

fn render_unit(config: &ServiceConfig) -> String {
    let mut exec_parts = vec![systemd_exec_word(&config.program.to_string_lossy())];
    for a in &config.args {
        exec_parts.push(systemd_exec_word(a));
    }
    let exec_start = exec_parts.join(" ");
    let mut env_lines = String::new();
    for (k, v) in &config.env {
        env_lines.push_str(&format!("Environment={}\n", systemd_escape(&format!("{k}={v}"))));
    }
    let log = config.log_path.to_string_lossy();
    format!(
        r#"[Unit]
Description=TeamProxy ({pool})
After=network-online.target

[Service]
Type=simple
ExecStart={exec_start}
{env_lines}Restart=always
RestartSec=3
StandardOutput=append:{log}
StandardError=append:{log}

[Install]
WantedBy=default.target
"#,
        pool = config.pool
    )
}

pub fn service_install(config: &ServiceConfig) -> Result<ServiceStatus> {
    if let Some(parent) = config.log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir_all(systemd_user_dir())?;
    let path = unit_path(&config.label);
    write_atomic_file(&path, render_unit(config).as_bytes(), false)?;

    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    // `enable --now` leaves an already running unit on its old binary/env; restart always runs the new unit.
    for verb in ["enable", "restart"] {
        let out = Command::new("systemctl")
            .args(["--user", verb, &config.label])
            .output()
            .with_context(|| format!("failed to run systemctl --user {verb}"))?;
        if !out.status.success() {
            return Err(anyhow!(
                "systemctl {verb} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    service_status(&config.label)
}

pub fn service_uninstall(label: &str) -> Result<()> {
    let _ = Command::new("systemctl")
        .args(["--user", "disable", "--now", label])
        .status();
    let path = unit_path(label);
    if path.exists() {
        fs::remove_file(&path)?;
    }
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    Ok(())
}

pub fn service_status(label: &str) -> Result<ServiceStatus> {
    let installed = unit_path(label).exists();
    let active = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", label])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let enabled = Command::new("systemctl")
        .args(["--user", "is-enabled", "--quiet", label])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let pid = if active {
        Command::new("systemctl")
            .args(["--user", "show", "-p", "MainPID", "--value", label])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&p| p > 1)
    } else {
        None
    };
    Ok(ServiceStatus {
        label: label.to_string(),
        installed,
        enabled,
        running: active,
        pid,
        detail: Some(if active { "systemd active" } else { "systemd inactive" }.to_string()),
        legacy: Vec::new(),
    })
}

pub fn service_start(label: &str) -> Result<()> {
    let out = Command::new("systemctl")
        .args(["--user", "start", label])
        .output()
        .context("systemctl --user start failed")?;
    if !out.status.success() {
        return Err(anyhow!(
            "systemctl start failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub fn service_stop(label: &str) -> Result<()> {
    let out = Command::new("systemctl")
        .args(["--user", "stop", label])
        .output()
        .context("systemctl --user stop failed")?;
    if !out.status.success() {
        return Err(anyhow!(
            "systemctl stop failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub fn service_restart(label: &str) -> Result<()> {
    let out = Command::new("systemctl")
        .args(["--user", "restart", label])
        .output()
        .context("systemctl --user restart failed")?;
    if !out.status.success() {
        return Err(anyhow!(
            "systemctl restart failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub fn read_keychain_secret(service: &str, account: &str) -> Result<Option<String>> {
    // 1. Try freedesktop secret-tool if installed.
    if let Ok(out) = Command::new("secret-tool")
        .args(["lookup", "service", service, "username", account])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !val.is_empty() {
                return Ok(Some(val));
            }
        }
    }
    // 2. Fallback to file-based secret in ~/.config/teamproxy/secrets/<service>_<account>.
    let file = default_config_dir()
        .join("teamproxy")
        .join("secrets")
        .join(format!("{service}_{account}"));
    if file.is_file() {
        let val = fs::read_to_string(&file)?.trim().to_string();
        if !val.is_empty() {
            return Ok(Some(val));
        }
    }
    Ok(None)
}

pub fn open_browser(url: &str) -> Result<()> {
    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to launch xdg-open")?;
    Ok(())
}

pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        // A zombie (`Z`) or dead (`X`) entry keeps `/proc/<pid>` but is no longer running.
        Ok(stat) => !matches!(proc_stat_state(&stat), Some('Z' | 'X')),
        Err(_) => Path::new(&format!("/proc/{pid}")).exists(),
    }
}

/// State letter from `/proc/<pid>/stat` (the field right after the `)` closing the command name,
/// which may itself contain spaces and parentheses).
fn proc_stat_state(stat: &str) -> Option<char> {
    let close = stat.rfind(')')?;
    stat.get(close + 1..)?.split_whitespace().next()?.chars().next()
}

pub fn process_start_token(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let after = stat.get(close + 2..)?;
    let starttime = after.split_whitespace().nth(19)?;
    if !starttime.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()?
        .trim()
        .to_string();
    if boot.is_empty() {
        return None;
    }
    Some(format!("linux:{boot}:{starttime}"))
}

fn process_command_line(pid: u32) -> Option<String> {
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let text = bytes
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).to_string())
        .collect::<Vec<_>>()
        .join(" ");
    Some(text)
}

pub(crate) fn verify_process_identity(expected: &ProcessIdentity) -> Result<()> {
    crate::check_process_identity(
        expected,
        || process_start_token(expected.pid),
        || process_command_line(expected.pid),
    )
}

pub fn terminate_verified_process(expected: &ProcessIdentity) -> Result<bool> {
    if !is_process_alive(expected.pid) {
        return Ok(false);
    }
    verify_process_identity(expected)?;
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
    let tmp = crate::atomic_temp_path(path);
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
    match crate::plan_multicall_link(target_bin, &link_path)? {
        crate::ExistingLink::AlreadyTarget => return Ok(link_path),
        crate::ExistingLink::Replace => fs::remove_file(&link_path)?,
        crate::ExistingLink::Absent => {}
    }
    symlink(target_bin, &link_path)?;
    Ok(link_path)
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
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
        return is_executable_file(&candidate).then_some(candidate);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join(name);
        if is_executable_file(&p) {
            return Some(p);
        }
    }
    None
}

pub fn default_tailscale_bin() -> PathBuf {
    PathBuf::from("tailscale")
}

pub fn default_cursor_auth_file() -> PathBuf {
    default_config_dir().join("cursor").join("auth.json")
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

/// Legacy `com.hyeongsu.team*` services only ever existed as macOS LaunchAgents.
pub fn detect_legacy_services(_pool: &str) -> Vec<crate::LegacyService> {
    Vec::new()
}

pub fn retire_legacy_services(_pool: &str) -> Result<Vec<crate::LegacyService>> {
    Ok(Vec::new())
}

pub fn stop_legacy_services(_pool: &str) -> Result<Vec<crate::LegacyService>> {
    Ok(Vec::new())
}

pub fn restart_legacy_services(_pool: &str) -> Result<Vec<crate::LegacyService>> {
    Ok(Vec::new())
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
    let home_fonts = home_dir().join(".local").join("share").join("fonts");
    let mut candidates: Vec<(PathBuf, &'static str)> = vec![
        (
            PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
            "Noto Sans CJK KR",
        ),
        (
            PathBuf::from("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc"),
            "Noto Sans CJK KR",
        ),
        (
            PathBuf::from("/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc"),
            "Noto Sans CJK KR",
        ),
        (
            PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc"),
            "Noto Sans CJK KR",
        ),
        (
            PathBuf::from("/usr/share/fonts/truetype/nanum/NanumGothic.ttf"),
            "NanumGothic",
        ),
        (
            PathBuf::from("/usr/share/fonts/nanum/NanumGothic.ttf"),
            "NanumGothic",
        ),
        (
            PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJKkr-Regular.otf"),
            "Noto Sans CJK KR",
        ),
    ];
    candidates.push((home_fonts.join("NotoSansCJK-Regular.ttc"), "Noto Sans CJK KR"));
    candidates.push((home_fonts.join("NanumGothic.ttf"), "NanumGothic"));

    for (path, family) in candidates {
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

fn gui_autostart_desktop_path() -> PathBuf {
    default_config_dir()
        .join("autostart")
        .join("teamproxy.desktop")
}

pub fn autostart_enable(gui_bin: &Path) -> Result<()> {
    let desktop_path = gui_autostart_desktop_path();
    let exec_line = gui_bin.to_string_lossy().replace('"', "\\\"");
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=TeamProxy\nComment=Multi-pool local AI proxy manager\nExec=\"{exec_line}\" --minimized\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    );
    write_atomic_file(&desktop_path, content.as_bytes(), false)
}

pub fn autostart_disable() -> Result<()> {
    let desktop_path = gui_autostart_desktop_path();
    if desktop_path.exists() {
        fs::remove_file(&desktop_path)?;
    }
    Ok(())
}

pub fn autostart_status() -> bool {
    gui_autostart_desktop_path().is_file()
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

pub(crate) fn activate_current_app() {}

pub(crate) fn register_app_reopen_handler(_callback: std::sync::Arc<dyn Fn() + Send + Sync>) {}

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
    if direct.as_os_str().len() <= 96 {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_config(env_value: &str) -> ServiceConfig {
        ServiceConfig {
            pool: "claude".to_string(),
            label: "teamclaude".to_string(),
            program: PathBuf::from("/home/u/.local/bin/teamproxy"),
            args: vec!["claude".to_string(), "server".to_string()],
            env: vec![
                ("TEAMCLAUDE_PROVIDER".to_string(), "claude".to_string()),
                ("TEAMCLAUDE_CONFIG".to_string(), env_value.to_string()),
            ],
            log_path: PathBuf::from("/home/u/.local/state/teamproxy/logs/claude.log"),
        }
    }

    #[test]
    fn unit_env_value_round_trips_rendered_unit() {
        for value in [
            "/home/u/.config/teamclaude.json",
            "/home/홍 길동/my configs/team\"claude\".json",
            r"/home/u/back\slash/100%/$HOME/c.json",
        ] {
            let unit = render_unit(&unit_config(value));
            assert_eq!(unit_env_value(&unit, "TEAMCLAUDE_CONFIG").as_deref(), Some(value), "{unit}");
            assert_eq!(unit_env_value(&unit, "TEAMCLAUDE_PROVIDER").as_deref(), Some("claude"));
            assert_eq!(unit_env_value(&unit, "MISSING"), None);
        }
    }

    #[test]
    fn unit_escapes_systemd_specifiers_and_exec_variables() {
        let mut config = unit_config("/data/100%h.json");
        config.args = vec!["$HOME".to_string(), "50%".to_string()];
        let unit = render_unit(&config);
        assert!(unit.contains("Environment=TEAMCLAUDE_CONFIG=/data/100%%h.json\n"), "{unit}");
        assert!(unit.contains("ExecStart=/home/u/.local/bin/teamproxy $$HOME 50%%\n"), "{unit}");
        assert_eq!(systemd_words("a \"b c\" d\\ e"), vec!["a", "b c", "d e"]);
    }

    #[test]
    fn proc_stat_state_reads_letter_after_command_name() {
        assert_eq!(proc_stat_state("123 (bash) S 1 123 123 0"), Some('S'));
        assert_eq!(proc_stat_state("77 (we ird) (x)) Z 1 77"), Some('Z'));
        assert_eq!(proc_stat_state("9 (srv) X 1"), Some('X'));
        assert_eq!(proc_stat_state("garbage"), None);
    }

    #[test]
    fn zombie_child_is_not_alive() {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        // Not reaped yet: once it exits it stays a zombie (`Z`) with `/proc/<pid>` still present.
        let mut zombie = false;
        for _ in 0..200 {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            if proc_stat_state(&stat) == Some('Z') {
                zombie = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(zombie, "child should become a zombie before being reaped");
        assert!(Path::new(&format!("/proc/{pid}")).exists());
        assert!(!is_process_alive(pid));
        child.wait().unwrap();
    }
}
