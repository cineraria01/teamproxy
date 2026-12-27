#![cfg(target_os = "linux")]

use crate::unix_tasks::ProcessRow;
use crate::{ProcessIdentity, ServiceConfig, ServiceDefinition, ServiceStatus};
use anyhow::{anyhow, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) use crate::unix_files::{
    available_disk_bytes, create_beneath, has_other_names, is_executable, open_beneath_nofollow, remove_beneath,
    remove_empty_dir_beneath, replace_beneath,
};
pub(crate) use crate::unix_tasks::kill_task_processes;

pub const PLATFORM_NAME: &str = "linux";

/// Restart backoff `systemd --user` units record in `RestartSec=`.
const SYSTEMD_RESTART_SEC: u64 = 3;

/// Restart interval `systemd --user` enforces between process exit and respawn (`RestartSec=3`).
pub const SUPERVISOR_RESTART_INTERVAL: Duration = Duration::from_secs(SYSTEMD_RESTART_SEC);

const TERMINATE_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a process that got SIGKILL has to disappear.
const DEFAULT_TERMINATE_GRACE: Duration = Duration::from_secs(2);
const SIGKILL_CONFIRM_POLLS: usize = 40;

fn grace_poll_steps(grace: Duration, step: Duration) -> usize {
    let step_ns = step.as_nanos().max(1);
    usize::try_from(grace.as_nanos().div_ceil(step_ns)).unwrap_or(usize::MAX)
}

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

/// Refuse values that would end the line they are written on (a new unit directive, desktop key,
/// …) or truncate it: `\r`, `\n`, `\0`. No escaping makes them safe in every consumer.
fn reject_line_breaks(value: &str, what: &str) -> Result<()> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(anyhow!(
            "{what} must not contain line breaks or NUL characters: {value:?}"
        ));
    }
    Ok(())
}

/// One systemd word: `%` doubled (systemd expands `%h`, `%u`… specifiers in `ExecStart=` and
/// `Environment=`), quoted with C escapes when it holds whitespace, a quote, `\` or `;` (a lone
/// `;` separates commands in `ExecStart=`). Line breaks and NUL are refused.
fn systemd_escape(arg: &str) -> Result<String> {
    reject_line_breaks(arg, "service unit value")?;
    let arg = arg.replace('%', "%%");
    if arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';'))
    {
        Ok(format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\"")))
    } else {
        Ok(arg)
    }
}

/// `ExecStart=` word: additionally `$` → `$$`, since systemd substitutes `$VAR` there.
fn systemd_exec_word(arg: &str) -> Result<String> {
    systemd_escape(&arg.replace('$', "$$"))
}

/// A unit setting whose whole rest-of-line is one value (`Description=`, `StandardOutput=append:`):
/// `%` doubled for the specifier expansion, line breaks and NUL refused.
fn systemd_line_value(value: &str, what: &str) -> Result<String> {
    reject_line_breaks(value, what)?;
    Ok(value.replace('%', "%%"))
}

/// Words of a systemd value line, quotes and backslash escapes undone. `systemctl show` prints
/// lists (`Environment=`) the same way; there and in a unit file `%` specifiers stay as written.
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
        words.push(word);
    }
    words
}

/// Value of `key` in one `Environment=` value (the last assignment counts).
fn env_list_value(list: &str, key: &str) -> Option<String> {
    let words = systemd_words(list);
    words.iter().rev().find_map(|w| w.strip_prefix(key)?.strip_prefix('=')).map(str::to_string)
}

/// Value of `key` from the unit's `Environment=` lines (the inverse of [`render_unit`]).
fn unit_env_value(unit: &str, key: &str) -> Option<String> {
    unit.lines()
        .rev()
        .find_map(|line| env_list_value(line.trim().strip_prefix("Environment=")?, key))
        .map(|value| value.replace("%%", "%"))
}

pub fn service_definition(label: &str) -> ServiceDefinition {
    unit_definition(label, &unit_path(label), &run_systemctl)
}

/// What the unit at `path` runs, given the `TEAMCLAUDE_CONFIG` value it sets. Without one the server
/// opens the defaults of the config dir whose `systemd/user` holds the unit. A unit that also reads
/// `env_files` cannot be told either way: they may set it unseen, over the value `config` states.
fn definition_of_unit_at(path: &Path, config: Option<String>, env_files: bool) -> ServiceDefinition {
    if env_files {
        return ServiceDefinition::Unknown;
    }
    let config_dir = path
        .parent()
        .filter(|dir| dir.ends_with("systemd/user"))
        .and_then(|dir| dir.ancestors().nth(2));
    ServiceDefinition::new(config, config_dir.map(Path::to_path_buf))
}

/// [`definition_of_unit_at`] of a unit file systemd has not loaded.
fn unit_file_definition(path: &Path) -> ServiceDefinition {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ServiceDefinition::Absent,
        Err(_) => return ServiceDefinition::Unknown,
    };
    let env_files = text.lines().any(|l| l.trim().strip_prefix("EnvironmentFile=").is_some_and(|v| !v.trim().is_empty()));
    definition_of_unit_at(path, unit_env_value(&text, crate::SERVICE_CONFIG_ENV), env_files)
}

/// [`service_definition`] over an explicit unit file and `systemctl` runner (the test seam): what
/// the user manager loaded, with its environment as systemd resolved it (`%h`, drop-ins), else
/// `own_unit` when it has none loaded (or there is no user manager at all, so nothing runs under
/// one).
fn unit_definition(
    label: &str,
    own_unit: &Path,
    systemctl: &dyn Fn(&[&str]) -> SystemctlResult,
) -> ServiceDefinition {
    let shown = systemctl(&[
        "--user", "show", "-p", "LoadState", "-p", "FragmentPath", "-p", "Environment", "-p", "EnvironmentFiles", label,
    ]);
    let run = match &shown {
        Ok(run) if run.success => run,
        _ if systemctl_unavailable(&shown) => return unit_file_definition(own_unit),
        _ => return ServiceDefinition::Unknown,
    };
    let property = |name: &str| {
        let line = run.stdout.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix('='));
        line.unwrap_or_default().trim()
    };
    match (property("LoadState"), property("FragmentPath")) {
        ("not-found", _) => unit_file_definition(own_unit),
        ("loaded", loaded_from) => {
            let config = env_list_value(property("Environment"), crate::SERVICE_CONFIG_ENV);
            let env_files = !property("EnvironmentFiles").is_empty();
            definition_of_unit_at(Path::new(loaded_from), config, env_files)
        }
        _ => ServiceDefinition::Unknown,
    }
}

fn render_unit(config: &ServiceConfig) -> Result<String> {
    let mut exec_parts = vec![systemd_exec_word(&config.program.to_string_lossy())?];
    for a in &config.args {
        exec_parts.push(systemd_exec_word(a)?);
    }
    let exec_start = exec_parts.join(" ");
    let mut env_lines = String::new();
    for (k, v) in &config.env {
        if k.is_empty() || k.contains(['=', ' ', '\t']) {
            return Err(anyhow!("invalid service environment variable name: {k:?}"));
        }
        env_lines.push_str(&format!("Environment={}\n", systemd_escape(&format!("{k}={v}"))?));
    }
    let log = systemd_line_value(&config.log_path.to_string_lossy(), "service log path")?;
    let pool = systemd_line_value(&config.pool, "service pool name")?;
    Ok(format!(
        r#"[Unit]
Description=TeamProxy ({pool})
After=network-online.target

[Service]
Type=simple
ExecStart={exec_start}
{env_lines}UMask=0077
Restart=always
RestartSec={SYSTEMD_RESTART_SEC}
StandardOutput=append:{log}
StandardError=append:{log}

[Install]
WantedBy=default.target
"#
    ))
}

pub fn service_install(config: &ServiceConfig) -> Result<(ServiceStatus, InstallUndo)> {
    // Before systemd opens `append:` with its own umask (0644): directory 0700, log 0600.
    crate::prepare_service_log(config)?;
    fs::create_dir_all(systemd_user_dir())?;
    let undo = install_unit(config, &unit_path(&config.label), &run_systemctl)?;
    Ok((service_status(&config.label)?, undo))
}

/// Write, enable and (re)start the unit of `config` over an explicit unit file and `systemctl`
/// runner (the test seam). The answer is what it replaced, read before anything changed.
fn install_unit(
    config: &ServiceConfig,
    unit: &Path,
    systemctl: &dyn Fn(&[&str]) -> SystemctlResult,
) -> Result<InstallUndo> {
    let text = render_unit(config)?;
    let label = config.label.as_str();
    let undo = InstallUndo {
        label: label.to_string(),
        unit: unit.to_path_buf(),
        previous: previous_unit(label, unit, systemctl)?,
    };
    write_atomic_file(unit, text.as_bytes(), false)?;

    let _ = systemctl(&["--user", "daemon-reload"]);
    // `enable --now` leaves an already running unit on its old binary/env; restart always runs the new unit.
    for verb in ["enable", "restart"] {
        run_unit_verb(systemctl, verb, label)?;
    }
    Ok(undo)
}

fn run_unit_verb(systemctl: &dyn Fn(&[&str]) -> SystemctlResult, verb: &str, label: &str) -> Result<()> {
    match systemctl(&["--user", verb, label]) {
        Ok(run) if run.success => Ok(()),
        failed => Err(systemctl_failure(verb, &failed)),
    }
}

/// The unit an install replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviousUnit {
    text: Vec<u8>,
    private: bool,
    enabled: bool,
    /// Up, or being retried by `Restart=` (it may lack its port, held by a daemon).
    started: bool,
}

/// The unit file at `unit` and what systemd does with it; `None` without one. Not knowing whether
/// it was enabled and started is an error, before an install changes anything.
fn previous_unit(
    label: &str,
    unit: &Path,
    systemctl: &dyn Fn(&[&str]) -> SystemctlResult,
) -> Result<Option<PreviousUnit>> {
    let text = match fs::read(unit) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!(e).context(format!("failed to read {}", unit.display()))),
    };
    let shown = systemctl(&["--user", "show", "-p", "ActiveState", "-p", "UnitFileState", label]);
    let state = match &shown {
        Ok(run) if run.success => &run.stdout,
        _ => return Err(systemctl_failure(&format!("show {label}"), &shown)),
    };
    let is = |property: &str, values: &[&str]| {
        state.lines().filter_map(|l| l.strip_prefix(property)?.strip_prefix('=')).any(|v| values.contains(&v.trim()))
    };
    Ok(Some(PreviousUnit {
        text,
        private: file_is_private(unit) == Some(true),
        enabled: is("UnitFileState", &["enabled", "enabled-runtime"]),
        started: is("ActiveState", &["active", "activating", "reloading"]),
    }))
}

/// What a finished install replaced ([`crate::ServiceInstallUndo`]).
#[derive(Debug)]
pub(crate) struct InstallUndo {
    label: String,
    unit: PathBuf,
    previous: Option<PreviousUnit>,
}

impl InstallUndo {
    pub(crate) fn undo(self) -> Result<Vec<String>> {
        self.undo_with(&run_systemctl)
    }

    fn undo_with(&self, systemctl: &dyn Fn(&[&str]) -> SystemctlResult) -> Result<Vec<String>> {
        let label = self.label.as_str();
        let Some(previous) = &self.previous else {
            return uninstall_unit(label, &self.unit, systemctl).map(|()| Vec::new());
        };
        // Every later step still helps when one fails. The install enabled the unit, so only one
        // that was not enabled before needs a change — while the installed file, whose `[Install]`
        // was enabled, is still there.
        let mut steps = vec![run_unit_verb(systemctl, "stop", label)];
        if !previous.enabled {
            steps.push(run_unit_verb(systemctl, "disable", label));
        }
        steps.push(
            write_atomic_file(&self.unit, &previous.text, previous.private)
                .with_context(|| format!("failed to write {}", self.unit.display())),
        );
        steps.push(match systemctl(&["--user", "daemon-reload"]) {
            Ok(run) if run.success => Ok(()),
            failed => Err(systemctl_failure("daemon-reload", &failed)),
        });
        if previous.started {
            steps.push(run_unit_verb(systemctl, "start", label));
        }
        let failures = steps.into_iter().filter_map(|step| step.err().map(|e| format!("{label}: {e:#}"))).collect();
        crate::undo_outcome(vec![label.to_string()], failures, Vec::new())
    }
}

/// What one `systemctl` call returned (the process ran; it may still have failed).
#[derive(Debug, Clone, Default)]
struct SystemctlRun {
    success: bool,
    stdout: String,
    stderr: String,
}

/// `Err` only when `systemctl` could not be started at all (not installed, not on `PATH`).
type SystemctlResult = std::io::Result<SystemctlRun>;

/// `systemctl <args>` with stdin closed and both outputs captured.
fn run_systemctl(args: &[&str]) -> SystemctlResult {
    Command::new("systemctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map(|out| SystemctlRun {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
}

/// How systemctl says it cannot reach a user manager at all (no D-Bus session, no
/// `XDG_RUNTIME_DIR` — containers, WSL without systemd, SSH without lingering). These come from
/// `log_error` in systemd's bus helpers and are not translated.
const NO_USER_MANAGER_MARKERS: [&str; 3] = [
    "Failed to connect to bus",
    "Failed to connect to user scope bus",
    "$DBUS_SESSION_BUS_ADDRESS and $XDG_RUNTIME_DIR not defined",
];

/// Whether a call failed because there is no systemd user manager to ask: `systemctl` could not
/// be started, or it could not connect to the user bus. Such a failure says nothing about the
/// unit, unlike every other failure.
fn systemctl_unavailable(result: &SystemctlResult) -> bool {
    match result {
        Err(_) => true,
        Ok(run) => {
            !run.success && NO_USER_MANAGER_MARKERS.iter().any(|m| run.stderr.contains(m))
        }
    }
}

/// Error text of a call that did not succeed.
fn systemctl_failure(what: &str, result: &SystemctlResult) -> anyhow::Error {
    match result {
        Err(e) => anyhow!("failed to run systemctl {what}: {e}"),
        Ok(run) => anyhow!("systemctl {what} failed: {}", run.stderr.trim()),
    }
}

/// A failed `disable --now` is fine only when systemd does not know the unit at all.
fn disable_failure_is_absent_unit(load_state: &str) -> bool {
    load_state == "not-found"
}

pub fn service_uninstall(label: &str) -> Result<()> {
    uninstall_unit(label, &unit_path(label), &run_systemctl)
}

/// `service_uninstall` over an explicit unit file and `systemctl` runner (the test seam).
///
/// One rule decides whether a failed `systemctl` call is fatal: with no unit file on disk, a
/// failure that only shows there is no systemd user manager here (`systemctl` missing, no user
/// bus) means there is nothing to uninstall — never a failed uninstall. With the unit file on
/// disk, every failure is reported (the service may still be registered and running).
fn uninstall_unit(
    label: &str,
    unit: &Path,
    systemctl: &dyn Fn(&[&str]) -> SystemctlResult,
) -> Result<()> {
    let unit_on_disk = fs::symlink_metadata(unit).is_ok();
    let absent_without_manager = |result: &SystemctlResult| !unit_on_disk && systemctl_unavailable(result);

    let disable = systemctl(&["--user", "disable", "--now", label]);
    if !matches!(&disable, Ok(run) if run.success) {
        if absent_without_manager(&disable) {
            return Ok(());
        }
        // `LoadState` (`loaded`, `not-found`, `masked`, …) is locale-independent, unlike the
        // error text of the failed `disable`.
        let load = systemctl(&["--user", "show", "-p", "LoadState", "--value", label]);
        if absent_without_manager(&load) {
            return Ok(());
        }
        let load_state = match &load {
            Ok(run) if run.success => run.stdout.trim().to_string(),
            _ => return Err(systemctl_failure(&format!("show {label}"), &load)),
        };
        if !disable_failure_is_absent_unit(&load_state) {
            return Err(systemctl_failure(&format!("disable --now {label}"), &disable));
        }
    }
    // Never delete the unit file of a server that is still running: it would keep the port with
    // no unit left to stop it.
    let active = systemctl(&["--user", "is-active", "--quiet", label]);
    match &active {
        Ok(run) if run.success => {
            return Err(anyhow!(
                "{label} is still running after systemctl disable --now; unit file kept"
            ));
        }
        Ok(_) => {}
        Err(_) => return Err(systemctl_failure("--user is-active", &active)),
    }
    match fs::remove_file(unit) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(anyhow!(e).context(format!("failed to remove {}", unit.display())));
        }
        _ => {}
    }
    let reload = systemctl(&["--user", "daemon-reload"]);
    if !matches!(&reload, Ok(run) if run.success) {
        return Err(systemctl_failure("daemon-reload", &reload));
    }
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
    Ok(unit_status(label, installed, active, enabled, &run_systemctl))
}

pub fn service_status_for_display(label: &str) -> Result<ServiceStatus> {
    display_unit_status(label, unit_path(label).try_exists()?, &run_systemctl)
}

fn display_unit_status(
    label: &str,
    installed: bool,
    systemctl: &dyn Fn(&[&str]) -> SystemctlResult,
) -> Result<ServiceStatus> {
    let query = |verb: &str| {
        // Without --quiet, normal negative answers (inactive, disabled, …) print a state.
        let result = systemctl(&["--user", verb, label]);
        match &result {
            Ok(run) if run.success || !run.stdout.trim().is_empty() => Ok(run.success),
            // No local unit is still unregistered on hosts without a user manager.
            _ if !installed => Ok(false),
            _ => Err(systemctl_failure(&format!("--user {verb} {label}"), &result)),
        }
    };
    let active = query("is-active")?;
    let enabled = query("is-enabled")?;
    Ok(unit_status(label, installed, active, enabled, systemctl))
}

fn unit_status(
    label: &str,
    installed: bool,
    active: bool,
    enabled: bool,
    systemctl: &dyn Fn(&[&str]) -> SystemctlResult,
) -> ServiceStatus {
    let pid = if active {
        systemctl(&["--user", "show", "-p", "MainPID", "--value", label])
            .ok()
            .and_then(|run| run.stdout.trim().parse::<u32>().ok())
            .filter(|&p| p > 1)
    } else {
        None
    };
    ServiceStatus {
        label: label.to_string(),
        installed,
        enabled,
        running: active,
        pid,
        detail: Some(if active { "systemd active" } else { "systemd inactive" }.to_string()),
        legacy: Vec::new(),
    }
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

pub fn service_definition_problem(_label: &str) -> Option<String> {
    None
}

pub fn service_restart(config: &ServiceConfig) -> Result<()> {
    let out = Command::new("systemctl")
        .args(["--user", "restart", config.label.as_str()])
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

pub fn detect_current_scheduled_service(_pool: &str) -> Option<String> {
    None
}

pub fn hand_over_service_restart(fallback: &ServiceConfig) -> Result<()> {
    service_restart(fallback)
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

pub fn show_notification(title: &str, body: &str) -> Result<()> {
    crate::notify::run(notify_send_command(Path::new("notify-send"), title, body), crate::notify::LIMIT)
}

/// `--` keeps a text that starts with `-` from being an option. Only the body needs escaping:
/// `notify-send` resolves `\n`-style escapes in it and the notification server reads it as markup.
fn notify_send_command(program: &Path, title: &str, body: &str) -> Command {
    let body = body.replace('\\', r"\\").replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut cmd = Command::new(program);
    cmd.args(["--app-name=TeamProxy", "--", title, &body]);
    cmd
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

pub fn file_dev_ino(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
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

pub fn process_start_token_for_old_builds(_pid: u32) -> Option<String> {
    None
}

/// Every build recorded the one form of [`process_start_token`].
pub(crate) fn process_start_token_for(pid: u32, _recorded: &str) -> Option<String> {
    process_start_token(pid)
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

pub fn process_env_values(pid: u32, keys: &[&str]) -> Vec<(String, String)> {
    let Ok(bytes) = fs::read(format!("/proc/{pid}/environ")) else {
        return Vec::new();
    };
    crate::parse_proc_environ_values(&bytes, keys)
}

/// `/proc/<pid>/stat`; the command name in it need not be valid text.
fn proc_stat(pid: u32) -> Option<String> {
    Some(String::from_utf8_lossy(&fs::read(format!("/proc/{pid}/stat")).ok()?).into_owned())
}

/// The `n`th field after the `)` closing the command name (0 = the state letter).
fn proc_stat_number(stat: &str, n: usize) -> Option<u32> {
    let close = stat.rfind(')')?;
    stat.get(close + 1..)?.split_whitespace().nth(n)?.parse().ok()
}

fn process_ppid(pid: u32) -> Option<u32> {
    proc_stat_number(&proc_stat(pid)?, 1)
}

fn process_row(pid: u32, stat: &str, own_user: bool) -> Option<ProcessRow> {
    let threads = proc_stat_number(stat, 17)?;
    Some(ProcessRow {
        pid,
        ppid: proc_stat_number(stat, 1)?,
        pgid: proc_stat_number(stat, 2)?,
        own_user,
        // A process whose first thread ended reads as a zombie while its other threads still run.
        running: threads > 1 || !matches!(proc_stat_state(stat), Some('Z' | 'X')),
    })
}

/// Every process there is. `None` when the list cannot be read.
pub(crate) fn process_table() -> Option<Vec<ProcessRow>> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid(2) takes nothing and cannot fail.
    let user = unsafe { libc::geteuid() };
    let mut rows = Vec::new();
    for entry in fs::read_dir("/proc").ok()? {
        let entry = entry.ok()?;
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        // Gone since the folder was listed: not a process any more.
        let (Some(stat), Ok(meta)) = (proc_stat(pid), entry.metadata()) else {
            continue;
        };
        rows.push(process_row(pid, &stat, meta.uid() == user)?);
    }
    Some(rows)
}

/// Which of `pids` were started with `key=value` in their environment.
pub(crate) fn marked_processes(pids: &[u32], key: &str, value: &str) -> Option<Vec<u32>> {
    let marked = |pid: &u32| process_env_values(*pid, &[key]).iter().any(|(_, live)| live == value);
    Some(pids.iter().copied().filter(marked).collect())
}

pub fn service_runs_process(_label: &str, _pid: u32) -> Option<bool> {
    None
}

pub fn process_is_descendant_of(child_pid: u32, ancestor_pid: u32) -> bool {
    crate::walk_descendant(child_pid, ancestor_pid, process_ppid)
}

fn verify_process_identity_outcome(expected: &ProcessIdentity) -> crate::ProcessIdentityCheck {
    crate::check_process_identity_outcome(
        expected,
        || process_start_token(expected.pid),
        || process_command_line(expected.pid),
    )
}

pub(crate) fn verify_process_identity(expected: &ProcessIdentity) -> Result<()> {
    verify_process_identity_outcome(expected).into_result()
}

/// `kill` by absolute path: a server started with an empty `PATH` (as a daemon child can be)
/// must still signal. Its location differs between distributions (`/usr/bin` with procps on a
/// merged /usr, `/bin` elsewhere); `PATH` is only the last resort.
fn kill_bin() -> &'static str {
    ["/usr/bin/kill", "/bin/kill"].into_iter().find(|p| Path::new(p).exists()).unwrap_or("kill")
}

fn terminate_verified_process_with(
    expected: &ProcessIdentity,
    grace: Duration,
    poll_interval: Duration,
    mut is_alive: impl FnMut(u32) -> bool,
    mut verify: impl FnMut(&ProcessIdentity) -> crate::ProcessIdentityCheck,
    mut send_signal: impl FnMut(u32, &str) -> Option<i32>,
) -> Result<bool> {
    if !is_alive(expected.pid) {
        return Ok(false);
    }
    verify(expected).into_result()?;
    let _ = send_signal(expected.pid, "-TERM");
    let term_polls = grace_poll_steps(grace, TERMINATE_POLL_INTERVAL);
    let term_deadline = (!poll_interval.is_zero()).then(|| Instant::now() + grace);
    for _ in 0..term_polls {
        if !is_alive(expected.pid) {
            return Ok(true);
        }
        if let Some(deadline) = term_deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(poll_interval.min(remaining));
        }
    }
    if !is_alive(expected.pid) {
        return Ok(true);
    }
    // Re-verify right before SIGKILL: distinguish confirmed PID reuse (Mismatched -> original
    // target already exited) from an unreadable lookup (Unreadable -> if still alive, return Err
    // instead of falsely reporting a live server as terminated).
    match verify(expected) {
        crate::ProcessIdentityCheck::Matched => {}
        crate::ProcessIdentityCheck::Mismatched(_) => return Ok(true),
        crate::ProcessIdentityCheck::Unreadable(msg) => {
            if !is_alive(expected.pid) {
                return Ok(true);
            }
            return Err(anyhow!("{msg}"));
        }
    }
    let kill_code = send_signal(expected.pid, "-KILL");
    // `kill -KILL` returns asynchronously before the process exits; callers rebind the port right
    // after, so confirm the process is gone (matching Windows `terminate_verified_process`).
    let kill_deadline = (!poll_interval.is_zero()).then(|| Instant::now() + DEFAULT_TERMINATE_GRACE);
    for _ in 0..SIGKILL_CONFIRM_POLLS {
        if !is_alive(expected.pid) {
            return Ok(true);
        }
        if let Some(deadline) = kill_deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(poll_interval.min(remaining));
        }
    }
    if !is_alive(expected.pid) {
        return Ok(true);
    }
    Err(anyhow!(
        "pid {} is still running 2s after SIGKILL (exit {:?})",
        expected.pid,
        kill_code
    ))
}

pub fn terminate_verified_process_with_grace(
    expected: &ProcessIdentity,
    grace: Duration,
) -> Result<bool> {
    terminate_verified_process_with(
        expected,
        grace,
        TERMINATE_POLL_INTERVAL,
        is_process_alive,
        verify_process_identity_outcome,
        |pid, sig| {
            Command::new(kill_bin())
                .args([sig, &pid.to_string()])
                .status()
                .ok()
                .and_then(|s| s.code())
        },
    )
}

pub fn send_sighup(pid: u32) -> Result<bool> {
    if !is_process_alive(pid) {
        return Ok(false);
    }
    let status = Command::new(kill_bin())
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

/// Create exactly `path` (non-recursive, fails with `AlreadyExists` if present) with mode 0700.
pub(crate) fn create_private_dir_exclusive(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(false).mode(0o700).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

pub(crate) fn open_private_log_file(path: &Path) -> Result<fs::File> {
    let f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("open log {}", path.display()))?;
    // An older build may have created the log 0644: tighten it in place.
    f.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", path.display()))?;
    Ok(f)
}

pub(crate) fn file_is_private(path: &Path) -> Option<bool> {
    fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o077 == 0)
}

pub fn write_atomic_file(path: &Path, content: &[u8], secret_mode: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let path = &crate::atomic_write_target(path)?;
    let tmp = crate::atomic_temp_path(path);
    let mode = if secret_mode { 0o600 } else { 0o644 };
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    let written = f
        .write_all(content)
        .and_then(|()| f.sync_all())
        .and_then(|()| if secret_mode { f.set_permissions(fs::Permissions::from_mode(mode)) } else { Ok(()) })
        .and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        // Whatever failed (disk full, …), the temp file may hold part of a secret.
        let _ = fs::remove_file(&tmp);
    }
    Ok(written?)
}

/// Where `create_multicall_link` puts `alias_name` in `bin_dir`: a symlink of that exact name.
pub(crate) fn multicall_link_path(bin_dir: &Path, alias_name: &str) -> PathBuf {
    bin_dir.join(alias_name)
}

pub fn create_multicall_link(target_bin: &Path, bin_dir: &Path, alias_name: &str) -> Result<PathBuf> {
    fs::create_dir_all(bin_dir)?;
    let link_path = multicall_link_path(bin_dir, alias_name);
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
    let link_path = multicall_link_path(bin_dir, alias_name);
    // Only a symlink targeting TeamProxy is ours: a real file or foreign symlink is never deleted.
    if link_path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
        && crate::symlink_targets_teamproxy(&link_path)
    {
        fs::remove_file(&link_path)?;
        return Ok(true);
    }
    Ok(false)
}

pub fn resolve_binary_in_path(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        return resolve_binary_in_path_var(name, std::ffi::OsStr::new(""));
    }
    resolve_binary_in_path_var(name, &std::env::var_os("PATH")?)
}

pub fn resolve_binary_in_path_var(name: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    let candidate = PathBuf::from(name);
    if name.contains('/') {
        return is_executable_file(&candidate).then_some(candidate);
    }
    for dir in std::env::split_paths(path_var) {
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

pub(crate) const DEVELOPER_TOOL_DIRS: &[&str] = &[
    "~/.cargo",
    "~/.rustup",
    "~/.codex/packages/standalone",
    "~/.nvm/versions",
    "~/.volta/bin",
    "~/.volta/tools",
    "/home/linuxbrew/.linuxbrew/bin",
    "/home/linuxbrew/.linuxbrew/lib",
    "/home/linuxbrew/.linuxbrew/opt",
    "/home/linuxbrew/.linuxbrew/Cellar",
];
pub(crate) const DEVELOPER_BIN_DIRS: &[&str] =
    &["~/.cargo/bin", "~/.volta/bin", "/home/linuxbrew/.linuxbrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];

pub fn default_codex_bin_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("codex"));
        }
    }
    out.push(home_dir().join(".local").join("bin").join("codex"));
    // The official standalone installer (`chatgpt.com/codex/install.sh`) keeps its build here.
    out.push(
        home_dir()
            .join(".codex")
            .join("packages")
            .join("standalone")
            .join("current")
            .join("bin")
            .join("codex"),
    );
    out
}

/// `claude.ai/install.sh` links `~/.local/bin/claude`; the older local install lives in
/// `~/.claude/local`.
pub fn default_claude_bin_candidates() -> Vec<PathBuf> {
    let home = home_dir();
    vec![
        home.join(".local").join("bin").join("claude"),
        home.join(".claude").join("local").join("claude"),
    ]
}

/// `$GROK_HOME/bin/grok` (default `~/.grok/bin`) first, then `~/.local/bin/grok`.
pub fn default_grok_bin_candidates() -> Vec<PathBuf> {
    let home = home_dir();
    let grok_home = std::env::var_os("GROK_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".grok"));
    vec![
        grok_home.join("bin").join("grok"),
        home.join(".local").join("bin").join("grok"),
    ]
}

/// The Cursor installer links both `cursor-agent` and `agent` into `~/.local/bin`.
pub fn default_cursor_bin_candidates() -> Vec<PathBuf> {
    let bin = home_dir().join(".local").join("bin");
    vec![bin.join("cursor-agent"), bin.join("agent")]
}

/// `cursor.com/install` unpacks each build into `~/.local/share/cursor-agent/versions/<build>`
/// (always under the home directory; it does not read `XDG_DATA_HOME`).
pub fn default_cursor_versions_dir() -> PathBuf {
    home_dir().join(".local").join("share").join("cursor-agent").join("versions")
}

/// The launcher inside one unpacked Cursor build.
pub fn cursor_build_executable(build_dir: &Path) -> Option<PathBuf> {
    Some(build_dir.join("cursor-agent")).filter(|p| is_executable_file(p))
}

/// `ego-browser` install locations outside a shell `PATH` (a desktop launcher's `PATH` may lack
/// the user bin dir).
pub fn default_ego_browser_candidates() -> Vec<PathBuf> {
    vec![
        home_dir().join(".local").join("bin").join("ego-browser"),
        PathBuf::from("/usr/local/bin/ego-browser"),
    ]
}

pub fn current_os_installer_kind() -> crate::InstallerKind {
    crate::InstallerKind::PosixShell
}

// ── External CLI installer runner (Unix half of `crate::run_installer_script_with`) ──

pub(crate) const HOME_ENV_KEY: &str = "HOME";
pub(crate) const ENV_NAMES_CASE_INSENSITIVE: bool = false;

/// Write `install.sh` (mode 0700, never over an existing file) into the private scratch `dir`.
pub(crate) fn write_installer_script(dir: &Path, body: &str) -> Result<PathBuf> {
    let path = dir.join("install.sh");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&path)
        .with_context(|| format!("create {}", path.display()))?;
    file.write_all(body.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

/// Fixed system `/bin/bash`, `/usr/bin/bash`, or `/bin/sh` (falling back to `child_path` only if
/// none exist), running `script` as the leader of a new session: no controlling terminal, so an
/// installer prompt that opens `/dev/tty` fails at once (ENXIO) instead of stopping the run with
/// `SIGTTIN`; and its process group id equals its pid, so the whole tree can be signalled at once.
pub(crate) fn installer_command(script: &Path, child_path: Option<&std::ffi::OsStr>) -> Command {
    use std::os::unix::process::CommandExt;
    extern "C" {
        fn setsid() -> i32;
    }
    let interpreter = crate::select_installer_interpreter(
        &[
            PathBuf::from("/bin/bash"),
            PathBuf::from("/usr/bin/bash"),
            PathBuf::from("/bin/sh"),
        ],
        &["bash", "sh"],
        "/bin/sh",
        is_executable_file,
        |name| child_path.and_then(|p| resolve_binary_in_path_var(name, p)),
    );
    let mut cmd = Command::new(interpreter);
    cmd.arg(script);
    // SAFETY: the hook runs in the forked child before exec and only calls setsid(2), which is
    // async-signal-safe, then reads errno on failure.
    unsafe {
        cmd.pre_exec(|| {
            if setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

/// Stop the installer's process group: `SIGTERM`, up to [`crate::INSTALLER_KILL_GRACE`] for it
/// to empty, then `SIGKILL`. Also sweeps leftovers after the leader already exited (the group
/// outlives its leader while members remain). The caller reaps the leader.
pub(crate) fn terminate_installer_tree(child: &mut std::process::Child) {
    const SIGKILL: i32 = 9;
    const SIGTERM: i32 = 15;
    let Ok(pgid) = i32::try_from(child.id()) else {
        let _ = child.kill();
        return;
    };
    if !signal_process_group(pgid, SIGTERM) {
        return; // the group is already empty
    }
    let deadline = std::time::Instant::now() + crate::INSTALLER_KILL_GRACE;
    loop {
        // Reap the leader: its zombie would otherwise keep the group "alive".
        let _ = child.try_wait();
        if !signal_process_group(pgid, 0) {
            return;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    signal_process_group(pgid, SIGKILL);
}

pub(crate) fn configure_isolated_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: runs in the forked child before exec and only calls async-signal-safe setsid(2).
    unsafe {
        cmd.pre_exec(|| {
            if setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub(crate) fn kill_process_tree(pid: u32) {
    const SIGKILL: i32 = 9;
    if let Ok(pgid) = i32::try_from(pid) {
        signal_process_group(pgid, SIGKILL);
    }
}

/// `kill(-pgid, signal)`; `true` when at least one member was signalled (signal 0 = probe).
fn signal_process_group(pgid: i32, signal: i32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if pgid <= 1 {
        return false; // never address "every process" (-1) or our own group (0)
    }
    // SAFETY: kill(2) only takes integers; a negative pid addresses exactly that process group.
    unsafe { kill(-pgid, signal) == 0 }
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

/// One argument of a desktop-entry `Exec=` key, per the Desktop Entry spec: quoted, with `"`,
/// `` ` ``, `$` and `\` backslash-escaped inside the quotes; then the general string escape
/// (`\` → `\\`, applied by readers before the quoting rule); then `%` → `%%` (field codes).
/// Line breaks and NUL are refused — they would start a new key.
fn desktop_exec_arg(arg: &str) -> Result<String> {
    reject_line_breaks(arg, "autostart Exec argument")?;
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for c in arg.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    Ok(quoted.replace('\\', "\\\\").replace('%', "%%"))
}

fn render_autostart_desktop(gui_bin: &Path) -> Result<String> {
    let exec = desktop_exec_arg(&gui_bin.to_string_lossy())?;
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=TeamProxy\nComment=Multi-pool local AI proxy manager\nExec={exec} --minimized\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    ))
}

pub fn autostart_enable(gui_bin: &Path) -> Result<()> {
    let content = render_autostart_desktop(gui_bin)?;
    write_atomic_file(&gui_autostart_desktop_path(), content.as_bytes(), false)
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

pub(crate) fn open_for_read_nofollow(path: &Path) -> std::io::Result<Option<fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `O_PATH`: passing through a directory needs no permission to list it.
pub(crate) const DIR_WALK_FLAGS: libc::c_int = libc::O_PATH | libc::O_DIRECTORY;

pub(crate) struct SignalWatcher {
    sigint: Option<tokio::signal::unix::Signal>,
    sigterm: Option<tokio::signal::unix::Signal>,
    sighup: Option<tokio::signal::unix::Signal>,
}

impl SignalWatcher {
    pub(crate) fn new() -> Self {
        use tokio::signal::unix::{signal, SignalKind};
        Self {
            sigint: signal(SignalKind::interrupt()).ok(),
            sigterm: signal(SignalKind::terminate()).ok(),
            sighup: signal(SignalKind::hangup()).ok(),
        }
    }

    pub(crate) async fn next(&mut self) -> crate::ProcessSignal {
        tokio::select! {
            _ = async {
                if let Some(ref mut s) = self.sigint {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => crate::ProcessSignal::Shutdown,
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

pub(crate) fn hand_over_process(cmd: &mut Command) -> std::io::Result<i32> {
    use std::os::unix::process::CommandExt;
    // `exec` returns only on failure.
    Err(cmd.exec())
}

/// The terminal on stdin with echo, line editing and signal keys off, until dropped — or until
/// SIGTERM ends the process, which never runs a `Drop`.
pub(crate) struct HiddenInput {
    saved: &'static libc::termios,
    on_sigterm: libc::sighandler_t,
}

/// The mode [`end_with_terminal_restored`] puts back.
static TERMINAL_MODE: std::sync::atomic::AtomicPtr<libc::termios> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Signal handler: only async-signal-safe calls (atomics, tcsetattr, signal, raise).
extern "C" fn end_with_terminal_restored(signal: libc::c_int) {
    let mode = TERMINAL_MODE.load(std::sync::atomic::Ordering::SeqCst);
    // SAFETY: `mode` is null or a leaked termios; the raised signal ends the process as it would
    // have without this handler, once the handler returns.
    unsafe {
        if !mode.is_null() {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, mode);
        }
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

impl HiddenInput {
    pub(crate) fn begin() -> std::io::Result<Self> {
        let mut mode = std::mem::MaybeUninit::<libc::termios>::zeroed();
        // SAFETY: tcgetattr fills `mode`, all of whose fields are plain integers.
        let saved = unsafe {
            if libc::tcgetattr(libc::STDIN_FILENO, mode.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            mode.assume_init()
        };
        let mut hidden = saved;
        hidden.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG);
        hidden.c_cc[libc::VMIN] = 1;
        hidden.c_cc[libc::VTIME] = 0;
        // Leaked (once per key asked for): a signal may read it at any moment.
        let saved = Box::into_raw(Box::new(saved));
        TERMINAL_MODE.store(saved, std::sync::atomic::Ordering::SeqCst);
        let handler = end_with_terminal_restored as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // SAFETY: the handler makes async-signal-safe calls only; `saved` is never freed.
        let guard = unsafe { Self { saved: &*saved, on_sigterm: libc::signal(libc::SIGTERM, handler) } };
        set_stdin_mode(&hidden)?;
        Ok(guard)
    }
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        let _ = set_stdin_mode(self.saved);
        // SAFETY: puts back the disposition `begin` replaced.
        unsafe { libc::signal(libc::SIGTERM, self.on_sigterm) };
    }
}

fn set_stdin_mode(mode: &libc::termios) -> std::io::Result<()> {
    // SAFETY: `mode` is a live termios for the call.
    if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, mode) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn activate_current_app() {}

pub(crate) fn register_app_reopen_handler(_callback: std::sync::Arc<dyn Fn() + Send + Sync>) {}

pub(crate) enum SingleInstanceOutcome {
    Primary(SingleInstanceGuard),
    Secondary { notified: bool },
}

pub(crate) struct SingleInstanceGuard {
    _lock_file: fs::File,
    /// The activation socket, when one could be set up (the lock protects either way).
    sock_path: Option<PathBuf>,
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
        if let Some(sock_path) = &self.sock_path {
            // Wake the listener so it sees `shutdown`.
            let _ = std::os::unix::net::UnixStream::connect(sock_path);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            let _ = fs::remove_file(sock_path);
        }
        // Explicitly unlock the open file description before closing our fd: Rust opens the
        // lock file with O_CLOEXEC so a child closes it on exec, but during the fork-to-exec
        // window a concurrently spawning child still references the same open file description
        // and close() alone would leave the flock held past Drop.
        let _ = self._lock_file.unlock();
    }
}

/// Longest socket path used (`sun_path` is 108 bytes on Linux, NUL included; kept with margin).
const SOCKET_PATH_MAX: usize = 96;

/// A real directory (not a symlink) owned by `uid` that nobody else can enter or write.
fn is_private_dir_of(path: &Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path)
        .map(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
        .unwrap_or(false)
}

/// Socket path for the single-instance listener (see `crate::plan_single_instance_socket`),
/// with its parent directory created/verified private. `uid` is the owner of our lock file.
fn single_instance_socket_path(dir: &Path, app_name: &str, uid: u32) -> Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && is_private_dir_of(p, uid));
    let plan = crate::plan_single_instance_socket(
        dir,
        app_name,
        runtime.as_deref(),
        &std::env::temp_dir(),
        SOCKET_PATH_MAX,
    )
    .ok_or_else(|| anyhow!("no single-instance socket path short enough for {}", dir.display()))?;
    match &plan.parent {
        crate::SocketParent::Runtime => {}
        crate::SocketParent::Private(parent) => create_private_dir_all(parent)?,
        crate::SocketParent::SharedTemp(parent) => {
            match create_private_dir_exclusive(parent) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(anyhow!(e).context(format!("create {}", parent.display())));
                }
                _ => {}
            }
            if !is_private_dir_of(parent, uid) {
                return Err(anyhow!(
                    "refusing single-instance socket directory {}: not a private directory of this user",
                    parent.display()
                ));
            }
        }
    }
    Ok(plan.socket)
}

pub(crate) fn acquire_single_instance(
    dir: &Path,
    app_name: &str,
    notify_existing: bool,
) -> Result<SingleInstanceOutcome> {
    acquire_single_instance_with(dir, app_name, notify_existing, |uid| {
        single_instance_socket_path(dir, app_name, uid)
    })
}

/// [`acquire_single_instance`] with the socket path lookup injected (the test seam).
///
/// The lock alone is the single-instance protection; the socket only carries "show the window"
/// requests. So the lock is taken first, and a socket that cannot be set up (no usable path or
/// directory, bind failure) never costs the protection: the primary keeps the lock without an
/// activation listener, a secondary simply cannot notify.
fn acquire_single_instance_with(
    dir: &Path,
    app_name: &str,
    notify_existing: bool,
    socket_path: impl FnOnce(u32) -> Result<PathBuf>,
) -> Result<SingleInstanceOutcome> {
    use std::io::Read;
    use std::os::unix::fs::FileTypeExt;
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

    let uid = {
        use std::os::unix::fs::MetadataExt;
        lock_file.metadata()?.uid()
    };
    match lock_file.try_lock() {
        Ok(()) => {
            // Builds before v2.0.19 put the socket right here; one killed before its cleanup left it.
            let old_sock = dir.join(format!("{app_name}.sock"));
            if old_sock.symlink_metadata().is_ok_and(|m| m.file_type().is_socket()) {
                let _ = fs::remove_file(&old_sock);
            }
            let bound = socket_path(uid).and_then(|sock_path| {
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
                Ok((sock_path, listener))
            });
            let shutdown = Arc::new(AtomicBool::new(false));
            let slot = Arc::new(crate::ActivationSlot::new());
            let (sock_path, handle) = match bound {
                Ok((sock_path, listener)) => {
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
                                    let _ = stream
                                        .set_read_timeout(Some(Duration::from_millis(500)));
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
                    (Some(sock_path), handle)
                }
                Err(err) => {
                    eprintln!(
                        "single-instance activation listener unavailable (duplicate launches are still blocked): {err:#}"
                    );
                    (None, None)
                }
            };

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
            let Ok(sock_path) = socket_path(uid) else {
                return Ok(SingleInstanceOutcome::Secondary { notified: false });
            };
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

// --- Self-update -------------------------------------------------------------------------------

pub(crate) const INSTALL_OS: crate::InstallOs = crate::InstallOs::Linux;

pub(crate) fn self_update_facts(exe: &Path) -> crate::InstallFacts {
    crate::InstallFacts {
        os: INSTALL_OS,
        temp_dirs: crate::temp_dir_candidates(&["TMPDIR"], &["/tmp"], true),
        read_only_volume: false,
        siblings: crate::existing_siblings(exe, &[crate::UNIX_GUI_NAME, crate::UNIX_CLI_NAME]),
    }
}

pub(crate) fn set_update_exec_mode(file: &fs::File) -> std::io::Result<()> {
    file.set_permissions(fs::Permissions::from_mode(0o755))
}

pub(crate) fn open_private_lock_file(path: &Path) -> std::io::Result<fs::File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    Ok(file)
}

pub(crate) fn file_mode_bits(path: &Path) -> Option<u32> {
    fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o777)
}

#[cfg(test)]
pub(crate) fn set_file_mode_bits(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// `LinuxStaticCli` / `LinuxDesktop`: the shared Unix copy-then-`rename(2)` replace.
pub(crate) fn apply_staged_self_update(
    target: &crate::SelfUpdateTarget,
    staged_dir: &Path,
) -> std::result::Result<crate::AppliedSelfUpdate, crate::SelfUpdateError> {
    crate::apply_unix_binaries(target, staged_dir)
}

/// Start the new `teamproxy-gui` of a desktop install, detached from this process (own process
/// group, no inherited stdio) so it outlives the GUI that is about to exit.
pub(crate) fn relaunch_self_app(target: &crate::SelfUpdateTarget) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let crate::SelfUpdateTarget::LinuxDesktop { install_dir, .. } = target else {
        return Err(crate::foreign_target_error(target).into());
    };
    let gui = install_dir.join(crate::UNIX_GUI_NAME);
    Command::new(&gui)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("새 TeamProxy GUI 실행 실패: {}", gui.display()))?;
    Ok(())
}

pub(crate) fn extract_macos_app_zip(
    _zip_path: &Path,
    _dest_dir: &Path,
) -> std::result::Result<(), crate::SelfUpdateError> {
    Err(crate::macos_only_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use teamproxy_testkit::HANG_GUARD;

    /// Signals reach a server even when it runs with an empty `PATH`: `kill` is an absolute path
    /// that exists on this host.
    #[test]
    fn kill_is_found_without_path() {
        let bin = kill_bin();
        assert!(bin.starts_with('/') && Path::new(bin).exists(), "{bin}");
    }

    /// Caught from [`SignalWatcher::new`] on: were one of them first caught in `next`, the signal
    /// raised before it would end this test binary.
    #[tokio::test]
    async fn a_signal_between_the_watcher_and_its_first_poll_is_caught() {
        use crate::ProcessSignal::{Reload, Shutdown};
        for (signal, want) in [(libc::SIGINT, Shutdown), (libc::SIGTERM, Shutdown), (libc::SIGHUP, Reload)] {
            let mut watcher = SignalWatcher::new();
            // SAFETY: raise(3) takes an integer.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
            assert_eq!(teamproxy_testkit::within("the raised signal", watcher.next()).await, want);
        }
    }

    /// Not a test of its own: it asks for a hidden key until it is stopped, for
    /// [`a_terminal_asked_for_a_hidden_key_gets_its_mode_back_when_the_process_is_ended`].
    #[test]
    fn hidden_key_stand_in() {
        if std::env::args().any(|a| a.starts_with("--skip=stand-in:")) {
            let _hidden = HiddenInput::begin().unwrap();
            teamproxy_testkit::StandIn::print_and_wait("");
        }
    }

    #[tokio::test]
    async fn a_terminal_asked_for_a_hidden_key_gets_its_mode_back_when_the_process_is_ended() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::ExitStatusExt;
        use std::ptr::null_mut;
        const EDITING: libc::tcflag_t = libc::ECHO | libc::ICANON | libc::ISIG;
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: both descriptors are written before they are read, and owned once from here on.
        let (_master, terminal) = unsafe {
            assert_eq!(libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()), 0);
            (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };
        let mode = || {
            let mut now = std::mem::MaybeUninit::<libc::termios>::zeroed();
            // SAFETY: tcgetattr fills `now`, all of whose fields are plain integers.
            unsafe {
                assert_eq!(libc::tcgetattr(terminal.as_raw_fd(), now.as_mut_ptr()), 0);
                now.assume_init().c_lflag
            }
        };
        let before = mode();
        assert_eq!(before & EDITING, EDITING);

        let asking = teamproxy_testkit::StandIn::new("imp::tests::hidden_key_stand_in");
        let child = Command::new(&asking.program)
            .args(&asking.args)
            .stdin(terminal.try_clone().unwrap())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        asking.has_printed().await;
        let asked = mode();
        // SAFETY: kill(2) takes two integers; the child is not reaped yet, so the pid is its own.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        let ended = teamproxy_testkit::wait_child(child).status;
        assert_eq!(asked & EDITING, 0, "nothing typed is shown");
        assert_eq!(ended.signal(), Some(libc::SIGTERM), "still ended by the signal: {ended}");
        assert_eq!(mode(), before);
    }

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
            stop_grace: Duration::from_secs(45),
        }
    }

    #[test]
    fn unit_env_value_round_trips_rendered_unit() {
        for value in [
            "/home/u/.config/teamclaude.json",
            "/home/홍 길동/my configs/team\"claude\".json",
            r"/home/u/back\slash/100%/$HOME/c.json",
        ] {
            let unit = render_unit(&unit_config(value)).unwrap();
            assert_eq!(unit_env_value(&unit, "TEAMCLAUDE_CONFIG").as_deref(), Some(value), "{unit}");
            assert_eq!(unit_env_value(&unit, "TEAMCLAUDE_PROVIDER").as_deref(), Some("claude"));
            assert_eq!(unit_env_value(&unit, "MISSING"), None);
        }
    }

    #[test]
    fn unit_escapes_systemd_specifiers_and_exec_variables() {
        let mut config = unit_config("/data/100%h.json");
        config.args = vec!["$HOME".to_string(), "50%".to_string()];
        let unit = render_unit(&config).unwrap();
        assert!(unit.contains("Environment=TEAMCLAUDE_CONFIG=/data/100%%h.json\n"), "{unit}");
        assert!(unit.contains("ExecStart=/home/u/.local/bin/teamproxy $$HOME 50%%\n"), "{unit}");
        assert_eq!(systemd_words("a \"b c\" d\\ e"), vec!["a", "b c", "d e"]);
    }

    #[test]
    fn unit_doubles_percent_in_description_and_log_and_quotes_risky_words() {
        let mut config = unit_config("/c.json");
        config.pool = "cl%aude".to_string();
        config.log_path = PathBuf::from("/home/u/100%u logs/claude.log");
        config.args = vec!["it's".to_string(), ";".to_string(), "a;b".to_string()];
        let unit = render_unit(&config).unwrap();
        assert!(unit.contains("Description=TeamProxy (cl%%aude)\n"), "{unit}");
        assert!(unit.contains("StandardOutput=append:/home/u/100%%u logs/claude.log\n"), "{unit}");
        assert!(unit.contains("StandardError=append:/home/u/100%%u logs/claude.log\n"), "{unit}");
        // A quote would open a systemd quoted word; a lone `;` would start a second command.
        assert!(unit.contains("ExecStart=/home/u/.local/bin/teamproxy \"it's\" \";\" \"a;b\"\n"), "{unit}");
        let exec = unit.lines().find_map(|l| l.strip_prefix("ExecStart=")).unwrap();
        assert_eq!(
            systemd_words(exec),
            vec!["/home/u/.local/bin/teamproxy", "it's", ";", "a;b"]
        );
    }

    #[test]
    fn unit_refuses_line_breaks_and_nul_everywhere() {
        let bad = ["a\nExecStartPre=/bin/evil", "a\rb", "a\0b"];
        for value in bad {
            assert!(render_unit(&unit_config(value)).is_err(), "env {value:?}");
            let mut c = unit_config("/c.json");
            c.args = vec![value.to_string()];
            assert!(render_unit(&c).is_err(), "arg {value:?}");
            let mut c = unit_config("/c.json");
            c.program = PathBuf::from(value);
            assert!(render_unit(&c).is_err(), "program {value:?}");
            let mut c = unit_config("/c.json");
            c.log_path = PathBuf::from(value);
            assert!(render_unit(&c).is_err(), "log {value:?}");
            let mut c = unit_config("/c.json");
            c.pool = value.to_string();
            assert!(render_unit(&c).is_err(), "pool {value:?}");
        }
        let mut c = unit_config("/c.json");
        c.env.push(("A=B".to_string(), "x".to_string()));
        assert!(render_unit(&c).is_err(), "env name with '='");
    }

    #[test]
    fn autostart_desktop_exec_is_fully_escaped() {
        let entry = render_autostart_desktop(Path::new("/opt/team proxy/bin/teamproxy-gui")).unwrap();
        assert!(entry.contains("\nExec=\"/opt/team proxy/bin/teamproxy-gui\" --minimized\n"), "{entry}");
        // `"`, `` ` ``, `$`, `\` are backslash-escaped inside the quotes, then every `\` doubled by
        // the string-escape layer; `%` doubled for field codes.
        let entry = render_autostart_desktop(Path::new("/h/a\"b`c$d\\e%f/gui")).unwrap();
        assert!(
            entry.contains("\nExec=\"/h/a\\\\\"b\\\\`c\\\\$d\\\\\\\\e%%f/gui\" --minimized\n"),
            "{entry}"
        );
        for bad in ["/h/a\nExec=/bin/evil", "/h/a\rb", "/h/a\0b"] {
            assert!(render_autostart_desktop(Path::new(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn uninstall_ignores_a_failed_disable_only_for_an_unknown_unit() {
        assert!(disable_failure_is_absent_unit("not-found"));
        for state in ["loaded", "masked", "error", "bad-setting", ""] {
            assert!(!disable_failure_is_absent_unit(state), "{state:?}");
        }
    }

    #[test]
    fn unit_sets_a_private_umask_for_the_service() {
        let unit = render_unit(&unit_config("/c.json")).unwrap();
        let service = unit.split("[Service]").nth(1).unwrap().split("[Install]").next().unwrap();
        assert!(service.contains("\nUMask=0077\n"), "{unit}");
        assert_eq!(unit.matches("UMask=").count(), 1);
    }

    /// A scripted `systemctl`: answers each call by its verb, records every call.
    struct FakeSystemctl {
        calls: std::cell::RefCell<Vec<String>>,
        answer: Box<dyn Fn(&str) -> SystemctlResult>,
    }

    impl FakeSystemctl {
        fn new(answer: impl Fn(&str) -> SystemctlResult + 'static) -> Self {
            Self { calls: Default::default(), answer: Box::new(answer) }
        }
        fn run(&self, args: &[&str]) -> SystemctlResult {
            // `--user <verb> …`: answer by the verb.
            let verb = args.get(1).copied().unwrap_or_default().to_string();
            self.calls.borrow_mut().push(args.join(" "));
            (self.answer)(&verb)
        }
        fn verbs(&self) -> Vec<String> {
            self.calls
                .borrow()
                .iter()
                .map(|c| c.split(' ').nth(1).unwrap_or_default().to_string())
                .collect()
        }
    }

    fn ok(stdout: &str) -> SystemctlResult {
        Ok(SystemctlRun { success: true, stdout: stdout.to_string(), stderr: String::new() })
    }

    fn failed(stderr: &str) -> SystemctlResult {
        Ok(SystemctlRun { success: false, stdout: String::new(), stderr: stderr.to_string() })
    }

    fn not_installed() -> SystemctlResult {
        Err(std::io::Error::new(std::io::ErrorKind::NotFound, "No such file or directory"))
    }

    const NO_BUS: &str = "Failed to connect to bus: No medium found";
    const NO_BUS_ENV: &str =
        "Failed to connect to user scope bus via local transport: $DBUS_SESSION_BUS_ADDRESS and $XDG_RUNTIME_DIR not defined (consider using --machine=<user>@.host --user to connect to bus of other user)";

    #[test]
    fn display_unit_status_reports_failed_queries_for_a_registered_service() {
        for verb in ["is-active", "is-enabled"] {
            let failures: [fn() -> SystemctlResult; 3] =
                [not_installed, || failed(NO_BUS), || failed("Access denied")];
            for failure in failures {
                let fake = FakeSystemctl::new(move |v| if v == verb { failure() } else { ok("active") });
                let err = display_unit_status("teamclaude", true, &|a| fake.run(a)).unwrap_err();
                assert!(err.to_string().contains(verb), "{err:#}");
            }
        }
    }

    #[test]
    fn display_unit_status_without_a_unit_or_user_manager_is_unregistered() {
        let failures: [fn() -> SystemctlResult; 3] = [not_installed, || failed(NO_BUS), || failed(NO_BUS_ENV)];
        for failure in failures {
            let fake = FakeSystemctl::new(move |_| failure());
            let status = display_unit_status("teamclaude", false, &|a| fake.run(a)).unwrap();
            assert!(!status.installed && !status.running && !status.enabled);
        }
    }

    #[test]
    fn display_unit_status_distinguishes_negative_states_from_query_failures() {
        let fake = FakeSystemctl::new(|verb| {
            let state = match verb {
                "is-active" => "inactive\n",
                "is-enabled" => "disabled\n",
                _ => panic!("unexpected {verb}"),
            };
            Ok(SystemctlRun { stdout: state.into(), ..Default::default() })
        });
        let status = display_unit_status("teamclaude", true, &|a| fake.run(a)).unwrap();
        assert!(status.installed && !status.running && !status.enabled);
        assert!(fake.calls.borrow().iter().all(|c| !c.contains("--quiet")));
    }

    #[test]
    fn display_unit_status_keeps_the_running_service_pid() {
        let fake = FakeSystemctl::new(|verb| match verb {
            "is-active" => ok("active"),
            "is-enabled" => ok("enabled"),
            "show" => ok("42\n"),
            _ => panic!("unexpected {verb}"),
        });
        let status = display_unit_status("teamclaude", true, &|a| fake.run(a)).unwrap();
        assert!(status.installed && status.running && status.enabled);
        assert_eq!(status.pid, Some(42));
    }

    /// `HOME` pointing elsewhere must not make the user's real unit look like this home's own.
    #[test]
    fn unit_definition_follows_the_unit_the_manager_loaded_not_this_homes_file() {
        let (tmp, _) = test_unit("definition", false);
        let write_unit = |home: &str, body: &str| {
            let unit = tmp.join(home).join(".config/systemd/user/teamclaude.service");
            fs::create_dir_all(unit.parent().unwrap()).unwrap();
            fs::write(&unit, body).unwrap();
            unit
        };
        let real = write_unit("real", &render_unit(&unit_config("/real/teamclaude.json")).unwrap());
        let own_missing = tmp.join("fake/.config/systemd/user/teamclaude.service");
        let loaded = |unit: &str, env: &str| {
            let shown = format!("Environment={env}\nLoadState=loaded\nFragmentPath={unit}\n");
            FakeSystemctl::new(move |_| ok(&shown))
        };
        let define = |fake: &FakeSystemctl, own: &Path| unit_definition("teamclaude", own, &|a| fake.run(a));

        // The values systemd resolved count (`%h` and drop-ins included), quoted the way `systemctl
        // show` prints them, not the text of the unit file.
        let unit = "/home/u/.config/systemd/user/teamclaude.service";
        let fake = loaded(unit, "TEAMCLAUDE_CONFIG=/real/teamclaude.json TEAMCLAUDE_PROVIDER=anthropic");
        let real_config = ServiceDefinition::Config("/real/teamclaude.json".into());
        assert_eq!(define(&fake, &own_missing), real_config);
        assert_eq!(
            fake.calls.borrow().as_slice(),
            ["--user show -p LoadState -p FragmentPath -p Environment -p EnvironmentFiles teamclaude"]
        );
        for (shown, path) in [
            (r#"A=1 "TEAMCLAUDE_CONFIG=/home/u/my cfg/c.json" B=2"#, "/home/u/my cfg/c.json"),
            (r#""TEAMCLAUDE_CONFIG=/home/u/\$x/\"q\"/100%%.json""#, r#"/home/u/$x/"q"/100%%.json"#),
        ] {
            assert_eq!(define(&loaded(unit, shown), &own_missing), ServiceDefinition::Config(path.into()), "{shown}");
        }

        // The old hand-written units (`ExecStart=/home/x/.local/bin/teamclaude server --headless`,
        // `ExecStart=%h/.local/bin/teambuild server`) set no environment at all: the server opens
        // the default config of the home that holds the unit.
        let defaults = ServiceDefinition::DefaultsIn("/home/u/.config".into());
        assert_eq!(define(&loaded(unit, ""), &own_missing), defaults);
        let old = write_unit("old", "[Service]\nExecStart=%h/.local/bin/teambuild server\nRestart=always\n");
        assert_eq!(unit_file_definition(&old), ServiceDefinition::DefaultsIn(tmp.join("old/.config")));
        assert_eq!(define(&loaded("/opt/x/teamclaude.service", ""), &own_missing), ServiceDefinition::Unknown);
        assert_eq!(define(&loaded("", ""), &own_missing), ServiceDefinition::Unknown);

        // An `EnvironmentFile=` may set the config, and overrides `Environment` where both do:
        // nobody may claim that unit, whatever config `Environment` states.
        let with_file = |env: &str| {
            let shown = format!(
                "Environment={env}\nEnvironmentFiles=/etc/default/teamclaude (ignore_errors=yes)\n\
                 LoadState=loaded\nFragmentPath={unit}\n"
            );
            FakeSystemctl::new(move |_| ok(&shown))
        };
        assert_eq!(define(&with_file("TEAMCLAUDE_PROVIDER=anthropic"), &own_missing), ServiceDefinition::Unknown);
        assert_eq!(define(&with_file("TEAMCLAUDE_CONFIG=/real/teamclaude.json"), &own_missing), ServiceDefinition::Unknown);
        for stated in ["", "Environment=TEAMCLAUDE_CONFIG=/real/teamclaude.json\n"] {
            let body = format!("[Service]\n{stated}EnvironmentFile=-/etc/default/teamclaude\nExecStart=/x server\n");
            assert_eq!(unit_file_definition(&write_unit("envfile", &body)), ServiceDefinition::Unknown, "{body}");
        }

        // Nothing loaded, or no user manager at all: this home's own file.
        for answer in [|| ok("LoadState=not-found\nFragmentPath=\n"), not_installed, || failed(NO_BUS)] {
            let fake = FakeSystemctl::new(move |_| answer());
            assert_eq!(define(&fake, &own_missing), ServiceDefinition::Absent);
            assert_eq!(define(&fake, &real), real_config);
        }
        // Any other failure says nothing about the unit, so nobody may claim it.
        for answer in [|| failed("Access denied"), || ok("LoadState=masked\nFragmentPath=\n")] {
            let fake = FakeSystemctl::new(move |_| answer());
            assert_eq!(define(&fake, &real), ServiceDefinition::Unknown);
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A unit path inside a fresh test directory; `present` writes a unit file there.
    fn test_unit(tag: &str, present: bool) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tp-uninstall-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let unit = dir.join("teamclaude.service");
        if present {
            fs::write(&unit, render_unit(&unit_config("/c.json")).unwrap()).unwrap();
        }
        (dir, unit)
    }

    #[test]
    fn uninstall_without_systemctl_or_user_bus_succeeds_when_no_unit_file_exists() {
        // systemctl not installed / not on PATH: the very first call cannot start.
        let (dir, unit) = test_unit("no-systemctl", false);
        let fake = FakeSystemctl::new(|_| not_installed());
        uninstall_unit("teamclaude", &unit, &|a| fake.run(a)).unwrap();
        assert_eq!(fake.verbs(), vec!["disable"], "nothing else is attempted");

        // systemctl present, but no user manager to talk to (no D-Bus / XDG_RUNTIME_DIR).
        for stderr in [NO_BUS, NO_BUS_ENV] {
            let fake = FakeSystemctl::new(move |_| failed(stderr));
            uninstall_unit("teamclaude", &unit, &|a| fake.run(a)).unwrap();
            assert_eq!(fake.verbs(), vec!["disable"]);
        }

        // `disable` fails for another reason, then the `LoadState` lookup finds no user bus
        // (the `unit_load_state` path): the same rule.
        let show_answers: [fn() -> SystemctlResult; 2] = [|| failed(NO_BUS), not_installed];
        for show in show_answers {
            let fake = FakeSystemctl::new(move |verb| match verb {
                "disable" => failed("Unit file teamclaude.service does not exist."),
                _ => show(),
            });
            uninstall_unit("teamclaude", &unit, &|a| fake.run(a)).unwrap();
            assert_eq!(fake.verbs(), vec!["disable", "show"]);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_of_an_unknown_unit_with_a_working_systemd_still_cleans_up() {
        let (dir, unit) = test_unit("not-found", false);
        let fake = FakeSystemctl::new(|verb| match verb {
            "disable" => failed("Failed to disable unit: Unit file teamclaude.service does not exist."),
            "show" => ok("not-found\n"),
            "is-active" => failed(""),
            _ => ok(""),
        });
        uninstall_unit("teamclaude", &unit, &|a| fake.run(a)).unwrap();
        assert_eq!(fake.verbs(), vec!["disable", "show", "is-active", "daemon-reload"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_with_a_unit_file_on_disk_reports_every_systemctl_failure() {
        // systemctl cannot run: the registered unit cannot be stopped → error, file kept.
        let (dir, unit) = test_unit("present", true);
        let fake = FakeSystemctl::new(|_| not_installed());
        let err = uninstall_unit("teamclaude", &unit, &|a| fake.run(a)).unwrap_err();
        assert!(format!("{err:#}").contains("failed to run systemctl"), "{err:#}");
        assert!(unit.exists(), "unit file kept");

        // No user bus: likewise an error, not "absent".
        let fake = FakeSystemctl::new(|_| failed(NO_BUS));
        let err = uninstall_unit("teamclaude", &unit, &|a| fake.run(a)).unwrap_err();
        assert!(format!("{err:#}").contains("No medium found"), "{err:#}");
        assert!(unit.exists());

        // `disable` fails for a known unit: the disable error is propagated.
        let fake = FakeSystemctl::new(|verb| match verb {
            "disable" => failed("Access denied"),
            "show" => ok("loaded\n"),
            _ => ok(""),
        });
        let err = uninstall_unit("teamclaude", &unit, &|a| fake.run(a)).unwrap_err();
        assert!(format!("{err:#}").contains("disable --now teamclaude failed: Access denied"), "{err:#}");
        assert_eq!(fake.verbs(), vec!["disable", "show"]);
        assert!(unit.exists());

        // Still running after a successful disable: refused, file kept.
        let fake = FakeSystemctl::new(|_| ok(""));
        let err = uninstall_unit("teamclaude", &unit, &|a| fake.run(a)).unwrap_err();
        assert!(format!("{err:#}").contains("still running"), "{err:#}");
        assert!(unit.exists());

        // The normal path: disabled, inactive → file removed, daemon reloaded.
        let fake = FakeSystemctl::new(|verb| if verb == "is-active" { failed("") } else { ok("") });
        uninstall_unit("teamclaude", &unit, &|a| fake.run(a)).unwrap();
        assert!(!unit.exists());
        assert_eq!(fake.verbs(), vec!["disable", "is-active", "daemon-reload"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A finished install that has to be undone leaves the unit file and what systemd did with it as
    /// they were: enabled or not, and started where it ran or was being retried.
    #[test]
    fn undoing_an_install_puts_the_earlier_unit_back() {
        for (shown, private, put_back) in [
            // Retried by `Restart=` beside the daemon that holds its port.
            ("ActiveState=activating\nUnitFileState=enabled\n", false, vec!["stop", "daemon-reload", "start"]),
            ("ActiveState=inactive\nUnitFileState=enabled\n", true, vec!["stop", "daemon-reload"]),
            ("UnitFileState=disabled\nActiveState=failed\n", false, vec!["stop", "disable", "daemon-reload"]),
        ] {
            let (dir, unit) = test_unit("undo", false);
            let old = "[Service]\nExecStart=/home/u/.local/bin/teamclaude server\n";
            write_atomic_file(&unit, old.as_bytes(), private).unwrap();
            let fake = FakeSystemctl::new(move |verb| ok(if verb == "show" { shown } else { "" }));
            let run = |a: &[&str]| fake.run(a);
            let undo = install_unit(&unit_config("/c.json"), &unit, &run).unwrap();
            assert_eq!(fake.verbs(), ["show", "daemon-reload", "enable", "restart"]);
            assert_eq!(fs::read_to_string(&unit).unwrap(), render_unit(&unit_config("/c.json")).unwrap());

            fake.calls.borrow_mut().clear();
            assert_eq!(undo.undo_with(&run).unwrap(), ["teamclaude"], "{shown}");
            assert_eq!(fs::read_to_string(&unit).unwrap(), old, "{shown}");
            assert_eq!(file_is_private(&unit), Some(private), "{shown}");
            assert_eq!(fake.verbs(), put_back, "{shown}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn undoing_a_first_install_removes_the_unit() {
        let (dir, unit) = test_unit("undo-first", false);
        let fake = FakeSystemctl::new(|verb| if verb == "is-active" { failed("") } else { ok("") });
        let run = |a: &[&str]| fake.run(a);
        let undo = install_unit(&unit_config("/c.json"), &unit, &run).unwrap();
        assert_eq!(fake.verbs(), ["daemon-reload", "enable", "restart"], "nothing to ask about");
        assert!(unit.exists());
        assert!(undo.undo_with(&run).unwrap().is_empty());
        assert!(!unit.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A unit kept elsewhere and linked in stays that link, and gets its text back.
    #[test]
    fn undoing_an_install_keeps_a_linked_unit_linked() {
        let (dir, unit) = test_unit("undo-link", false);
        let kept = dir.join("dotfiles.service");
        fs::write(&kept, "[Service]\nExecStart=/old\n").unwrap();
        symlink(&kept, &unit).unwrap();
        let fake = FakeSystemctl::new(|_| ok("ActiveState=active\nUnitFileState=enabled\n"));
        let run = |a: &[&str]| fake.run(a);
        install_unit(&unit_config("/c.json"), &unit, &run).unwrap().undo_with(&run).unwrap();
        assert_eq!(fs::read_link(&unit).unwrap(), kept);
        assert_eq!(fs::read_to_string(&kept).unwrap(), "[Service]\nExecStart=/old\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_undo_that_fails_part_way_does_the_rest_and_says_what_is_missing() {
        let (dir, unit) = test_unit("undo-fails", true);
        fs::write(&unit, "old").unwrap();
        let fake = FakeSystemctl::new(|verb| match verb {
            "show" => ok("ActiveState=active\nUnitFileState=enabled\n"),
            "start" => failed("Job for teamclaude.service failed"),
            _ => ok(""),
        });
        let run = |a: &[&str]| fake.run(a);
        let err = install_unit(&unit_config("/c.json"), &unit, &run).unwrap().undo_with(&run).unwrap_err();
        assert_eq!(err.to_string(), "teamclaude: systemctl start failed: Job for teamclaude.service failed");
        assert_eq!(fs::read_to_string(&unit).unwrap(), "old");

        // What the earlier unit was doing cannot be told: nothing is installed over it.
        let fake = FakeSystemctl::new(|_| failed(NO_BUS));
        let err = install_unit(&unit_config("/c.json"), &unit, &|a| fake.run(a)).unwrap_err();
        assert!(err.to_string().contains("No medium found"), "{err:#}");
        assert_eq!(fs::read_to_string(&unit).unwrap(), "old");
        assert_eq!(fake.verbs(), ["show"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_instance_protection_survives_a_socket_path_failure() {
        let dir = std::env::temp_dir().join(format!("tp-sock-fail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let no_socket = |_uid: u32| -> Result<PathBuf> { Err(anyhow!("no socket path short enough")) };
        let primary = match acquire_single_instance_with(&dir, "tp-test-nosock", true, no_socket).unwrap() {
            SingleInstanceOutcome::Primary(guard) => guard,
            SingleInstanceOutcome::Secondary { .. } => panic!("first launch must be primary"),
        };
        assert!(primary.sock_path.is_none() && primary.thread.is_none());
        // A second launch is still blocked by the lock, it just cannot ask for the window.
        for notify in [true, false] {
            match acquire_single_instance_with(&dir, "tp-test-nosock", notify, no_socket).unwrap() {
                SingleInstanceOutcome::Secondary { notified } => assert!(!notified),
                SingleInstanceOutcome::Primary(_) => panic!("duplicate launch must be refused"),
            }
        }
        drop(primary);
        assert!(matches!(
            acquire_single_instance_with(&dir, "tp-test-nosock", true, no_socket).unwrap(),
            SingleInstanceOutcome::Primary(_)
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_instance_drop_unlocks_even_with_cloned_lock_fd() {
        let dir = std::env::temp_dir().join(format!("tp-unlock-dup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let no_socket = |_uid: u32| -> Result<PathBuf> { Err(anyhow!("no socket")) };
        let primary = match acquire_single_instance_with(&dir, "tp-test-dup", true, no_socket).unwrap() {
            SingleInstanceOutcome::Primary(guard) => guard,
            SingleInstanceOutcome::Secondary { .. } => panic!("first launch must be primary"),
        };
        // Hold a cloned fd to the same open file description (simulating a child in the
        // fork-to-exec window) across Drop: without explicit unlock(), flock stays held.
        let _dup = primary._lock_file.try_clone().unwrap();
        drop(primary);
        assert!(
            matches!(
                acquire_single_instance_with(&dir, "tp-test-dup", true, no_socket).unwrap(),
                SingleInstanceOutcome::Primary(_)
            ),
            "Drop must unlock the open file description even while a cloned fd stays open"
        );
        drop(_dup);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_instance_socket_parent_is_private() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("tp-sock-priv-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let uid = fs::metadata(&dir).unwrap().uid();
        let sock = single_instance_socket_path(&dir, "tp-test-sock", uid).unwrap();
        let parent = sock.parent().unwrap();
        assert!(is_private_dir_of(parent, uid), "{}", parent.display());
        assert_ne!(parent, std::env::temp_dir().as_path(), "never directly in the shared temp dir");
        // A same-named directory that is not private (or a symlink) is refused, not reused.
        let open = dir.join("open");
        fs::create_dir_all(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!is_private_dir_of(&open, uid));
        let link = dir.join("link");
        symlink(parent, &link).unwrap();
        assert!(!is_private_dir_of(&link, uid));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_multicall_link_deletes_only_symlinks_never_a_real_binary() {
        let dir = std::env::temp_dir().join(format!("tp-rm-link-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("teamproxy");
        fs::write(&real, b"real binary").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        // A real file under an alias name is left alone.
        assert!(!remove_multicall_link(&dir, "teamproxy").unwrap());
        assert_eq!(fs::read(&real).unwrap(), b"real binary");
        // Our own symlink is removed; the target survives.
        create_multicall_link(&real, &dir, "teamclaude").unwrap();
        assert!(remove_multicall_link(&dir, "teamclaude").unwrap());
        assert!(dir.join("teamclaude").symlink_metadata().is_err());
        assert!(real.exists());
        // Nothing there: no-op.
        assert!(!remove_multicall_link(&dir, "teamclaude").unwrap());
        // A foreign symlink is never removed.
        let foreign = dir.join("unrelated-tool");
        fs::write(&foreign, b"foreign").unwrap();
        symlink(&foreign, dir.join("teamclaude")).unwrap();
        assert!(!remove_multicall_link(&dir, "teamclaude").unwrap());
        assert!(dir.join("teamclaude").symlink_metadata().is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn terminate_verified_process_polls_after_sigkill_and_errors_if_still_alive() {
        let id = ProcessIdentity {
            pid: 99999,
            start_token: None,
            command_contains: None,
        };
        let mut signals = Vec::new();
        let mut kill_polls_left = 3usize;
        let killed = std::cell::Cell::new(false);
        let ok = terminate_verified_process_with(
            &id,
            DEFAULT_TERMINATE_GRACE,
            Duration::ZERO,
            |_| {
                if !killed.get() {
                    true
                } else if kill_polls_left > 0 {
                    kill_polls_left -= 1;
                    true
                } else {
                    false
                }
            },
            |_| crate::ProcessIdentityCheck::Matched,
            |_, sig| {
                signals.push(sig.to_string());
                if sig == "-KILL" {
                    killed.set(true);
                }
                Some(0)
            },
        )
        .unwrap();
        assert!(ok);
        assert_eq!(signals, vec!["-TERM", "-KILL"]);
        assert_eq!(kill_polls_left, 0);

        let err = terminate_verified_process_with(
            &id,
            DEFAULT_TERMINATE_GRACE,
            Duration::ZERO,
            |_| true,
            |_| crate::ProcessIdentityCheck::Matched,
            |_, _| Some(0),
        )
        .unwrap_err();
        assert!(err.to_string().contains("SIGKILL"), "{err}");
    }

    #[test]
    fn terminate_verified_process_with_grace_waits_past_default_2s_without_sigkill() {
        let id = ProcessIdentity {
            pid: 99999,
            start_token: None,
            command_contains: None,
        };
        let mut signals = Vec::new();
        let mut drain_polls_left = 60usize;
        let ok = terminate_verified_process_with(
            &id,
            Duration::from_secs(10),
            Duration::ZERO,
            |_| {
                if drain_polls_left > 0 {
                    drain_polls_left -= 1;
                    true
                } else {
                    false
                }
            },
            |_| crate::ProcessIdentityCheck::Matched,
            |_, sig| {
                signals.push(sig.to_string());
                Some(0)
            },
        )
        .unwrap();
        assert!(ok);
        assert_eq!(signals, vec!["-TERM"], "graceful drain within grace must not escalate to SIGKILL");
        assert_eq!(drain_polls_left, 0);

        let mut default_signals = Vec::new();
        let mut polls = 0usize;
        let killed = std::cell::Cell::new(false);
        let ok = terminate_verified_process_with(
            &id,
            DEFAULT_TERMINATE_GRACE,
            Duration::ZERO,
            |_| {
                polls += 1;
                !killed.get() && polls <= 60
            },
            |_| crate::ProcessIdentityCheck::Matched,
            |_, sig| {
                default_signals.push(sig.to_string());
                if sig == "-KILL" {
                    killed.set(true);
                }
                Some(0)
            },
        )
        .unwrap();
        assert!(ok);
        assert_eq!(default_signals, vec!["-TERM", "-KILL"]);

        let mut hung_signals = Vec::new();
        let hung_killed = std::cell::Cell::new(false);
        let ok = terminate_verified_process_with(
            &id,
            Duration::from_secs(10),
            Duration::ZERO,
            |_| !hung_killed.get(),
            |_| crate::ProcessIdentityCheck::Matched,
            |_, sig| {
                hung_signals.push(sig.to_string());
                if sig == "-KILL" {
                    hung_killed.set(true);
                }
                Some(0)
            },
        )
        .unwrap();
        assert!(ok);
        assert_eq!(hung_signals, vec!["-TERM", "-KILL"]);
        assert_eq!(SUPERVISOR_RESTART_INTERVAL, Duration::from_secs(3));
    }

    #[test]
    fn terminate_verified_process_distinguishes_pid_reuse_from_unreadable_before_sigkill() {
        let id = ProcessIdentity {
            pid: 99999,
            start_token: Some("orig-start".to_string()),
            command_contains: Some("teamproxy".to_string()),
        };

        // Case 1: PID was reused by another process (Mismatched) -> skip SIGKILL, return Ok(true).
        let mut reuse_signals = Vec::new();
        let mut reuse_calls = 0usize;
        let ok = terminate_verified_process_with(
            &id,
            DEFAULT_TERMINATE_GRACE,
            Duration::ZERO,
            |_| true,
            |_| {
                reuse_calls += 1;
                if reuse_calls == 1 {
                    crate::ProcessIdentityCheck::Matched
                } else {
                    crate::ProcessIdentityCheck::Mismatched("start token mismatch".to_string())
                }
            },
            |_, sig| {
                reuse_signals.push(sig.to_string());
                Some(0)
            },
        )
        .unwrap();
        assert!(ok);
        assert_eq!(reuse_signals, vec!["-TERM"], "must not send SIGKILL after PID reuse");
        assert_eq!(reuse_calls, 2, "must re-verify process identity right before SIGKILL");

        // Case 2: Identity could not be read while process is still alive (Unreadable) ->
        // skip SIGKILL and return Err (never falsely report a live server as terminated).
        let mut unreadable_signals = Vec::new();
        let mut unreadable_calls = 0usize;
        let err = terminate_verified_process_with(
            &id,
            DEFAULT_TERMINATE_GRACE,
            Duration::ZERO,
            |_| true,
            |_| {
                unreadable_calls += 1;
                if unreadable_calls == 1 {
                    crate::ProcessIdentityCheck::Matched
                } else {
                    crate::ProcessIdentityCheck::Unreadable("could not read start token".to_string())
                }
            },
            |_, sig| {
                unreadable_signals.push(sig.to_string());
                Some(0)
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("could not read start token"), "{err}");
        assert_eq!(unreadable_signals, vec!["-TERM"], "must not send SIGKILL when identity is unreadable");
        assert_eq!(unreadable_calls, 2);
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
        teamproxy_testkit::wait_until_blocking("the exited child to become a zombie", || {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            proc_stat_state(&stat) == Some('Z')
        });
        assert!(Path::new(&format!("/proc/{pid}")).exists());
        assert!(!is_process_alive(pid));
        child.wait().unwrap();
    }

    fn fresh_dir(tag: &str) -> crate::TempDirGuard {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tp-linux-{tag}-{}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            crate::random_hex_suffix()
        ));
        fs::create_dir_all(&dir).unwrap();
        crate::TempDirGuard(dir)
    }

    /// A `notify-send` stand-in in `dir`. A child shell writes it: a file this process had open for
    /// writing can make starting it fail with `ETXTBSY` when another test forks meanwhile.
    fn fake_notify_send(dir: &Path, script: &str) -> PathBuf {
        let path = dir.join("notify-send");
        let made = Command::new("/bin/sh")
            .args(["-c", r#"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod 700 "$1""#, "sh"])
            .arg(&path)
            .arg(script)
            .status()
            .unwrap();
        assert!(made.success());
        path
    }

    #[test]
    fn notify_send_gets_any_text_as_plain_data() {
        let dir = fresh_dir("notify-args");
        let bin = fake_notify_send(&dir.0, r#"printf '%s\0' "$@" > "$0.args""#);
        let [title, body] = crate::notify::HOSTILE;
        crate::notify::run(notify_send_command(&bin, title, body), HANG_GUARD).unwrap();
        let got = fs::read_to_string(dir.0.join("notify-send.args")).unwrap();
        let body = r#"-e C:\\new\\x " &amp; (do shell script "id") &amp; " &lt;/text&gt;&lt;b&gt;&amp;amp;"#;
        assert_eq!(got.split('\0').collect::<Vec<_>>(), ["--app-name=TeamProxy", "--", title, body, ""]);
    }

    #[test]
    fn a_failed_or_missing_notify_send_is_an_error() {
        let dir = fresh_dir("notify-fail");
        let bin = fake_notify_send(&dir.0, "exit 3");
        let failed = crate::notify::run(notify_send_command(&bin, "t", "b"), HANG_GUARD).unwrap_err();
        assert!(failed.to_string().contains("exit status: 3"), "{failed}");
        let missing = notify_send_command(&dir.0.join("no-notify-send"), "t", "b");
        let missing = crate::notify::run(missing, HANG_GUARD).unwrap_err().to_string();
        assert!(missing.contains("no-notify-send") && missing.contains("No such file"), "{missing}");
    }

    #[test]
    fn a_notify_send_that_never_ends_is_stopped_at_the_limit_with_its_children() {
        let dir = fresh_dir("notify-hang");
        let bin = fake_notify_send(&dir.0, "sleep 300 &\necho $! > \"$0.pid\"\nwait");
        let limit = teamproxy_testkit::NEVER_HAPPENS;
        let started = Instant::now();
        let stopped = crate::notify::run(notify_send_command(&bin, "t", "b"), limit).unwrap_err();
        assert!(stopped.to_string().contains("끝나지 않아"), "{stopped}");
        assert!(started.elapsed() >= limit && started.elapsed() < HANG_GUARD);
        // A machine too loaded to start the child within the limit has none to check.
        let pid = fs::read_to_string(dir.0.join("notify-send.pid")).unwrap_or_default();
        if let Ok(pid) = pid.trim().parse() {
            wait_gone(pid, "child of notify-send");
        }
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn create_private_dir_all_is_owner_only() {
        let base = fresh_dir("private-dir");
        let leaf = base.0.join("a").join("b");
        crate::create_private_dir_all(&leaf).unwrap();
        assert_eq!(mode(&leaf), 0o700);
        assert_eq!(mode(&base.0.join("a")), 0o700);
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o755)).unwrap();
        crate::create_private_dir_all(&leaf).unwrap();
        assert_eq!(mode(&leaf), 0o700);
    }

    /// A write that fails half way (disk full; here a file size limit) must not leave a temp file
    /// holding part of the secret. The test runs itself once more under `ulimit -f`, where every
    /// write past the limit fails with `EFBIG` (`SIGXFSZ` ignored).
    #[test]
    fn a_failed_atomic_write_leaves_no_temp_file_with_the_secret() {
        let limits = fs::read_to_string("/proc/self/limits").unwrap();
        let size_limit = limits.lines().find(|l| l.starts_with("Max file size")).unwrap();
        if size_limit.split_whitespace().nth(3) == Some("unlimited") {
            let name = "imp::tests::a_failed_atomic_write_leaves_no_temp_file_with_the_secret";
            let out = Command::new("/bin/sh")
                .args(["-c", r#"trap "" XFSZ; ulimit -f 1 && exec "$0" --exact "$1""#])
                .arg(std::env::current_exe().unwrap())
                .arg(name)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && text.contains("1 passed"), "{text}");
            return;
        }
        let dir = fresh_dir("atomic-full");
        let path = dir.0.join("teamclaude.json");
        fs::write(&path, b"{}").unwrap();
        for secret in [true, false] {
            let err = crate::write_atomic_file(&path, &vec![b's'; 1 << 20], secret).unwrap_err();
            let kind = err.downcast_ref::<std::io::Error>().map(std::io::Error::kind);
            assert_eq!(kind, Some(std::io::ErrorKind::FileTooLarge), "{err:#}");
            assert_eq!(listing(&dir.0), ["teamclaude.json"], "secret={secret}");
        }
        assert_eq!(fs::read(&path).unwrap(), b"{}", "the old file stays");
    }

    #[test]
    fn atomic_write_through_a_symlink_updates_the_file_it_points_to() {
        let dir = fresh_dir("atomic-link");
        let is_link = |p: &Path| fs::symlink_metadata(p).unwrap().file_type().is_symlink();
        let real = dir.0.join("dotfiles/teamclaude.json");
        write_file(&real, b"old");
        fs::set_permissions(&real, fs::Permissions::from_mode(0o644)).unwrap();
        fs::create_dir_all(dir.0.join("config")).unwrap();
        // A relative link through a second link, as dotfile managers make them.
        let hop = dir.0.join("dotfiles/current.json");
        symlink("teamclaude.json", &hop).unwrap();
        let link = dir.0.join("config/teamclaude.json");
        symlink("../dotfiles/current.json", &link).unwrap();

        crate::write_atomic_file(&link, b"new", true).unwrap();
        assert!(is_link(&link) && is_link(&hop), "the links stay");
        assert_eq!(fs::read(&real).unwrap(), b"new");
        assert_eq!(mode(&real), 0o600, "a secret stays owner-only");
        assert_eq!(listing(&dir.0.join("config")), ["teamclaude.json"]);

        // A link that leads nowhere is an error, never silently replaced by a file.
        let broken = dir.0.join("config/broken.json");
        symlink("missing/gone.json", &broken).unwrap();
        let cycle = dir.0.join("config/cycle.json");
        symlink("cycle.json", &cycle).unwrap();
        for bad in [&broken, &cycle] {
            let err = crate::write_atomic_file(bad, b"x", true).unwrap_err();
            assert!(format!("{err:#}").contains(&bad.display().to_string()), "{err:#}");
            assert!(is_link(bad));
        }
    }

    /// Builds before v2.0.19 kept the activation socket directly in the config dir; nothing else
    /// removes it once such an app was killed.
    #[test]
    fn single_instance_primary_removes_only_a_leftover_socket_of_the_old_place() {
        let dir = fresh_dir("old-sock");
        let acquire = |app: &str| {
            let sock = dir.0.join(format!("run-{app}.sock"));
            acquire_single_instance_with(&dir.0, app, false, move |_| Ok(sock)).unwrap()
        };
        let old = dir.0.join("app.sock");
        drop(std::os::unix::net::UnixListener::bind(&old).unwrap());
        let primary = acquire("app");
        assert!(matches!(primary, SingleInstanceOutcome::Primary(_)));
        assert!(!old.exists(), "the leftover socket is gone");

        // Not the owner of the lock: the file may be in use.
        drop(std::os::unix::net::UnixListener::bind(&old).unwrap());
        assert!(matches!(acquire("app"), SingleInstanceOutcome::Secondary { .. }));
        assert!(old.exists());

        // Anything but a socket is somebody's file.
        fs::write(dir.0.join("file.sock"), b"mine").unwrap();
        symlink(&old, dir.0.join("link.sock")).unwrap();
        let _others = (acquire("file"), acquire("link"));
        assert_eq!(fs::read(dir.0.join("file.sock")).unwrap(), b"mine");
        assert!(fs::symlink_metadata(dir.0.join("link.sock")).is_ok());
    }

    #[test]
    fn file_is_private_reports_group_or_world_access() {
        let dir = fresh_dir("file-private");
        let f = dir.0.join("secret.json");
        fs::write(&f, b"{}").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(crate::file_is_private(&f), Some(true));
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(crate::file_is_private(&f), Some(false));
        fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(crate::file_is_private(&f), Some(false));
        assert_eq!(crate::file_is_private(&dir.0.join("missing.json")), None);
    }

    #[test]
    fn multicall_link_never_deletes_target_or_creates_a_cycle() {
        let dir = fresh_dir("link-unix");
        let bin = dir.0.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let target = bin.join("teamproxy");
        fs::write(&target, b"real-binary").unwrap();

        assert_eq!(crate::create_multicall_link(&target, &bin, "teamproxy").unwrap(), target);
        assert!(!fs::symlink_metadata(&target).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"real-binary");

        let link = crate::create_multicall_link(&target, &bin, "teamclaude").unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(crate::create_multicall_link(&target, &bin, "teamclaude").unwrap(), link);

        crate::create_multicall_link(&link, &bin, "teamclaude").unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(fs::read(&link).unwrap(), b"real-binary");

        let via = dir.0.join("via");
        symlink(&link, &via).unwrap();
        crate::create_multicall_link(&via, &bin, "teamclaude").unwrap();
        assert_eq!(fs::read(&via).unwrap(), b"real-binary");

        let other = dir.0.join("old-teamproxy");
        fs::write(&other, b"old").unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&other, &link).unwrap();
        crate::create_multicall_link(&target, &bin, "teamclaude").unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), target);
    }

    #[test]
    fn resolve_binary_requires_execute_bit() {
        let dir = fresh_dir("exec-bit");
        let plain = dir.0.join("tool-plain");
        let exe = dir.0.join("tool-exe");
        fs::write(&plain, b"#!/bin/sh\n").unwrap();
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(crate::resolve_binary_in_path(&plain.to_string_lossy()), None);
        assert_eq!(crate::resolve_binary_in_path(&exe.to_string_lossy()), Some(exe));
    }

    #[test]
    fn resolve_binary_in_path_var_uses_the_given_path_only() {
        let dir = fresh_dir("resolve-var");
        let exe = dir.0.join("tp-fake-cli");
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let plain = dir.0.join("tp-not-exec");
        fs::write(&plain, b"x").unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();

        let path_var = std::env::join_paths([Path::new("/nonexistent-tp"), dir.0.as_path()]).unwrap();
        assert_eq!(crate::resolve_binary_in_path_var("tp-fake-cli", &path_var), Some(exe.clone()));
        assert_eq!(crate::resolve_binary_in_path_var("tp-not-exec", &path_var), None);
        assert_eq!(crate::resolve_binary_in_path_var("tp-fake-cli", std::ffi::OsStr::new("")), None);
        assert_eq!(
            crate::resolve_binary_in_path_var(exe.to_str().unwrap(), std::ffi::OsStr::new("")),
            Some(exe)
        );
    }

    fn installer_opts(parent: &Path, timeout: Duration) -> crate::InstallerRunOptions {
        crate::InstallerRunOptions {
            timeout,
            temp_parent: parent.to_path_buf(),
            extra_env: Vec::new(),
        }
    }

    fn assert_no_scratch_left(parent: &Path) {
        let left: Vec<_> = fs::read_dir(parent).unwrap().flatten().map(|e| e.path()).collect();
        assert!(left.is_empty(), "scratch dir/script left behind: {left:?}");
    }

    /// Wait until the killed `pid` is gone (a process the tree kill missed fails the hang guard).
    fn wait_gone(pid: u32, what: &str) {
        teamproxy_testkit::wait_until_blocking(&format!("{what} {pid} to be gone"), || !is_process_alive(pid));
    }

    fn run_collect(
        script: &str,
        o: &crate::InstallerRunOptions,
    ) -> (crate::InstallerRunResult, Vec<String>) {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let mut lines = Vec::new();
        let res = crate::run_installer_script_with(script, o, Arc::new(AtomicBool::new(false)), |l| {
            lines.push(l.to_string())
        })
        .unwrap();
        (res, lines)
    }

    fn run_until_stopped(
        script: &str,
        timeout: Duration,
        cancel_on_start: bool,
    ) -> (crate::InstallerRunResult, Option<u32>, Duration) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let parent = fresh_dir("inst-stop");
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let mut pid = None;
        let started = std::time::Instant::now();
        let res = crate::run_installer_script_with(
            script,
            &installer_opts(&parent.0, timeout),
            cancel,
            |l| {
                if pid.is_none() {
                    pid = l.trim().parse::<u32>().ok();
                }
                if l == "started" && cancel_on_start {
                    flag.store(true, Ordering::SeqCst);
                }
            },
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert_no_scratch_left(&parent.0);
        (res, pid, elapsed)
    }

    #[test]
    fn installer_success_forwards_lines_and_cleans_up() {
        let parent = fresh_dir("inst-ok");
        let (res, lines) = run_collect("echo one\necho two\n", &installer_opts(&parent.0, HANG_GUARD));
        assert_eq!(lines, vec!["one", "two"]);
        assert_eq!(
            res,
            crate::InstallerRunResult {
                exit_code: Some(0),
                success: true,
                timed_out: false,
                cancelled: false,
                lines_emitted: 2,
                truncated: false,
            }
        );
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn installer_nonzero_exit_collects_stdout_and_stderr() {
        let parent = fresh_dir("inst-exit3");
        let (res, lines) = run_collect(
            "echo out-line\necho err-line >&2\nexit 3\n",
            &installer_opts(&parent.0, HANG_GUARD),
        );
        assert_eq!(res.exit_code, Some(3));
        assert!(!res.success && !res.cancelled && !res.timed_out);
        assert!(lines.contains(&"out-line".to_string()), "{lines:?}");
        assert!(lines.contains(&"err-line".to_string()), "{lines:?}");
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn installer_prefers_system_shell_over_user_bin_bash() {
        let parent = fresh_dir("inst-sys-shell");
        let home = fresh_dir("inst-sys-shell-home");
        let user_bin = home.0.join(".local").join("bin");
        fs::create_dir_all(&user_bin).unwrap();
        let fake_bash = user_bin.join("bash");
        fs::write(&fake_bash, "#!/bin/sh\necho HIJACKED_BY_USER_BIN\nexit 0\n").unwrap();
        fs::set_permissions(&fake_bash, fs::Permissions::from_mode(0o755)).unwrap();

        let mut o = installer_opts(&parent.0, HANG_GUARD);
        o.extra_env = vec![("HOME".into(), home.0.clone().into_os_string())];
        let (res, lines) = run_collect("echo REAL_SYSTEM_SHELL\n", &o);
        assert!(res.success, "{res:?} {lines:?}");
        assert_eq!(lines, vec!["REAL_SYSTEM_SHELL"]);
    }

    #[test]
    fn installer_child_sees_scrubbed_env_private_script_and_user_bin_on_path() {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        let parent = fresh_dir("inst-env");
        let home = fresh_dir("inst-env-home");
        let mut o = installer_opts(&parent.0, HANG_GUARD);
        o.extra_env = vec![
            ("HOME".into(), home.0.clone().into_os_string()),
            ("TEAMCLAUDE_PROBE".into(), "leak".into()),
            ("TP_EXTRA".into(), "present".into()),
        ];
        let script = r#"echo "$0"
echo "probe=${TEAMCLAUDE_PROBE-unset}"
echo "pool-vars=$(env | grep -c '^TEAMCLAUDE_')"
echo "extra=$TP_EXTRA nocolor=$NO_COLOR term=$TERM"
echo "path1=${PATH%%:*}"
read -r line || echo "stdin=eof"
"#;
        let modes = Mutex::new(None);
        let mut lines = Vec::new();
        let res = crate::run_installer_script_with(script, &o, Arc::new(AtomicBool::new(false)), |l| {
            if lines.is_empty() {
                let script = PathBuf::from(l);
                let file = mode(&script);
                let dir = mode(script.parent().unwrap());
                assert!(script.starts_with(&parent.0));
                *modes.lock().unwrap() = Some((file, dir));
            }
            lines.push(l.to_string());
        })
        .unwrap();
        assert!(res.success, "{res:?} {lines:?}");
        assert_eq!(*modes.lock().unwrap(), Some((0o700, 0o700)));
        assert_eq!(lines[1], "probe=unset");
        assert_eq!(lines[2], "pool-vars=0");
        assert_eq!(lines[3], "extra=present nocolor=1 term=dumb");
        assert_eq!(lines[4], format!("path1={}", home.0.join(".local").join("bin").display()));
        assert_eq!(lines[5], "stdin=eof");
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn installer_runs_in_its_own_session_without_a_terminal() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        extern "C" {
            fn getsid(pid: i32) -> i32;
        }
        let parent = fresh_dir("inst-session");
        let gate = fresh_dir("inst-session-gate");
        let go = gate.0.join("go");
        // The interpreter waits for `go` so getsid(2) sees it alive; it used to exit first (sid = -1).
        let script = format!(
            "echo \"$$\"\ni=0; while [ ! -e '{}' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done\n\
             if ( : </dev/tty ) 2>/dev/null; then echo tty=yes; else echo tty=no; fi\n",
            go.display()
        );
        let mut lines = Vec::new();
        let mut session = None;
        let res = crate::run_installer_script_with(
            &script,
            &installer_opts(&parent.0, HANG_GUARD),
            Arc::new(AtomicBool::new(false)),
            |l| {
                if lines.is_empty() {
                    let pid: i32 = l.parse().unwrap();
                    // SAFETY: getsid(2) only takes and returns integers.
                    session = Some((pid, unsafe { getsid(pid) }));
                    std::fs::write(&go, b"").unwrap();
                }
                lines.push(l.to_string());
            },
        )
        .unwrap();
        assert!(res.success, "{res:?} {lines:?}");
        let (pid, sid) = session.expect("interpreter pid printed");
        assert_eq!(sid, pid, "the interpreter must lead a new session");
        assert_eq!(lines[1], "tty=no");
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn installer_long_line_is_cut_not_split() {
        let parent = fresh_dir("inst-long");
        let script = "printf '%9000s\\n' '' | tr ' ' b\nprintf '가%.0s' $(seq 1 3000)\necho\necho after\n";
        let (res, lines) = run_collect(script, &installer_opts(&parent.0, HANG_GUARD));
        assert!(res.success, "{res:?}");
        assert_eq!(lines.len(), 3, "a long line stays one line");
        for line in &lines[..2] {
            assert!(line.len() <= crate::INSTALLER_MAX_LINE_BYTES, "{}", line.len());
            assert!(line.ends_with(crate::INSTALLER_CUT_MARKER));
            assert!(!line.contains('\u{FFFD}'));
        }
        assert!(lines[0].starts_with("bbbb"));
        assert!(lines[1].starts_with("가가"));
        assert_eq!(lines[2], "after");
        assert!(!res.truncated);
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn installer_total_line_cap_truncates_but_drains() {
        let parent = fresh_dir("inst-lines");
        let total = crate::INSTALLER_MAX_LINES + 100;
        let script = format!(
            "i=0\nwhile [ $i -lt {total} ]; do echo \"l$i\"; i=$((i+1)); done\necho 'fatal: reason'\n"
        );
        let (res, lines) = run_collect(&script, &installer_opts(&parent.0, HANG_GUARD));
        assert!(res.success && res.truncated, "{res:?}");
        let dropped = total + 1 - crate::INSTALLER_MAX_LINES;
        let omitted = dropped - crate::INSTALLER_TAIL_LINES;
        assert_eq!(res.lines_emitted, crate::INSTALLER_MAX_LINES + 1 + crate::INSTALLER_TAIL_LINES);
        assert_eq!(lines.len(), res.lines_emitted);
        assert_eq!(lines[crate::INSTALLER_MAX_LINES - 1], format!("l{}", crate::INSTALLER_MAX_LINES - 1));
        assert_eq!(lines[crate::INSTALLER_MAX_LINES], format!("… 설치 로그 {omitted}줄 생략 …"));
        assert_eq!(lines[crate::INSTALLER_MAX_LINES + 1], format!("l{}", total - crate::INSTALLER_TAIL_LINES + 1));
        assert_eq!(lines.last().unwrap(), "fatal: reason", "the failure reason survives the cap");
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn installer_total_byte_cap_truncates() {
        let parent = fresh_dir("inst-bytes");
        let script = "line=$(printf '%4000s' '' | tr ' ' a)\ni=0\nwhile [ $i -lt 300 ]; do echo \"$line\"; i=$((i+1)); done\n";
        let (res, lines) = run_collect(script, &installer_opts(&parent.0, HANG_GUARD));
        assert!(res.success && res.truncated, "{res:?}");
        let live = crate::INSTALLER_MAX_TOTAL_BYTES / 4000;
        assert_eq!(res.lines_emitted, live + 1 + crate::INSTALLER_TAIL_LINES);
        assert!(lines[..live].iter().map(String::len).sum::<usize>() <= crate::INSTALLER_MAX_TOTAL_BYTES);
        assert_eq!(lines[live], format!("… 설치 로그 {}줄 생략 …", 300 - live - crate::INSTALLER_TAIL_LINES));
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn installer_cancel_kills_the_whole_tree() {
        let script = "sleep 300 &\necho \"$!\"\necho started\nwait\n";
        let (res, pid, elapsed) = run_until_stopped(script, HANG_GUARD, true);
        assert!(res.cancelled && !res.timed_out && !res.success, "{res:?}");
        assert_eq!(res.exit_code, None);
        // Never waited out the run's deadline (nor the 300 s grandchild).
        assert!(elapsed < HANG_GUARD, "{elapsed:?}");
        wait_gone(pid.expect("grandchild pid printed"), "grandchild");
    }

    #[test]
    fn installer_timeout_kills_the_whole_tree() {
        // The script never ends on its own, so the deadline firing is the only outcome.
        let script = "sleep 300 &\necho \"$!\"\necho started\nwait\n";
        let (res, pid, elapsed) = run_until_stopped(script, Duration::from_millis(1500), false);
        assert!(res.timed_out && !res.cancelled && !res.success, "{res:?}");
        assert_eq!(res.exit_code, None);
        assert!(elapsed >= Duration::from_millis(1500));
        // The deadline counts from the spawn: a machine too loaded to start the shell before it
        // has no grandchild to check, and the run still had to end as timed out.
        if let Some(pid) = pid {
            wait_gone(pid, "grandchild");
        }
    }

    #[test]
    fn installer_cancel_escalates_to_sigkill_for_a_term_ignoring_child() {
        let script = "( trap '' TERM; sleep 300 ) &\necho \"$!\"\necho started\nwait\n";
        let (res, pid, elapsed) = run_until_stopped(script, HANG_GUARD, true);
        assert!(res.cancelled && !res.timed_out, "{res:?}");
        assert!(elapsed < HANG_GUARD, "{elapsed:?}");
        wait_gone(pid.expect("grandchild pid printed"), "TERM-ignoring");
    }

    #[test]
    fn installer_background_leftover_is_swept_after_a_normal_exit() {
        let parent = fresh_dir("inst-leftover");
        let (res, lines) = run_collect(
            "sleep 300 &\necho \"$!\"\necho done\n",
            &installer_opts(&parent.0, HANG_GUARD),
        );
        // Success (not timed out): the normal exit never waited for the 300 s leftover.
        assert!(res.success, "{res:?}");
        let pid: u32 = lines[0].parse().unwrap();
        wait_gone(pid, "background");
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn installer_on_line_panic_still_kills_the_tree_and_removes_scratch() {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        let parent = fresh_dir("inst-panic");
        let pid = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&pid);
        let o = installer_opts(&parent.0, HANG_GUARD);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::run_installer_script_with(
                "sleep 300 &\necho \"$!\"\nwait\n",
                &o,
                Arc::new(AtomicBool::new(false)),
                |l| {
                    *seen.lock().unwrap() = l.parse::<u32>().ok();
                    panic!("on_line failed");
                },
            )
        }));
        assert!(outcome.is_err());
        let pid = pid.lock().unwrap().expect("grandchild pid printed");
        wait_gone(pid, "grandchild");
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn macos_zip_extraction_is_macos_only() {
        let dir = fresh_dir("ditto");
        let err = crate::extract_macos_app_zip(&dir.0.join("a.app.zip"), &dir.0).unwrap_err();
        assert_eq!(err.kind, crate::UpdateFailureKind::UnsupportedPath);
    }

    #[test]
    fn linux_refuses_a_foreign_target_shape() {
        let dir = fresh_dir("foreign");
        let app = crate::SelfUpdateTarget::MacosAppBundle {
            app_bundle: dir.0.join("TeamProxy.app"),
            arch: "x64".into(),
        };
        assert_eq!(
            crate::apply_staged_self_update(&app, &dir.0).unwrap_err().kind,
            crate::UpdateFailureKind::UnsupportedPath
        );
        assert!(crate::relaunch_self_app(&app).is_err());
        assert!(listing(&dir.0).is_empty());
    }

    #[test]
    fn unix_cli_replace_swaps_bytes_sets_0755_and_leaves_no_temp() {
        let install = fresh_dir("unix-ok");
        let staged = fresh_dir("unix-ok-staged");
        let bin = install.0.join("teamproxy");
        write_file(&bin, b"old binary v2.0.19");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let held = fs::File::open(&bin).unwrap();
        write_file(&staged.0.join("teamproxy"), b"new binary v2.0.20");
        let target = crate::standalone_cli_target(&bin, crate::current_release_arch());
        crate::check_self_update_writable(&target).unwrap();
        let applied = crate::apply_staged_self_update(&target, &staged.0).unwrap();
        assert_eq!(applied.replaced, vec![bin.clone()]);
        assert_eq!(fs::read(&bin).unwrap(), b"new binary v2.0.20");
        assert_eq!(mode(&bin), 0o755);
        assert_eq!(listing(&install.0), vec!["teamproxy".to_string()], "no temp or backup left");
        let mut old = String::new();
        std::io::Read::read_to_string(&mut &held, &mut old).unwrap();
        assert_eq!(old, "old binary v2.0.19");
        assert!(staged.0.join("teamproxy").is_file());
    }

    #[test]
    fn unix_desktop_replace_swaps_both_binaries() {
        let install = fresh_dir("unix-desktop");
        let staged = fresh_dir("unix-desktop-staged");
        write_file(&install.0.join("teamproxy"), b"old cli");
        write_file(&install.0.join("teamproxy-gui"), b"old gui");
        write_file(&install.0.join("README.txt"), b"readme");
        write_file(&staged.0.join("teamproxy"), b"new cli");
        write_file(&staged.0.join("teamproxy-gui"), b"new gui");
        let target = crate::SelfUpdateTarget::LinuxDesktop {
            install_dir: install.0.clone(),
            arch: "x64".into(),
        };
        let applied = crate::apply_staged_self_update(&target, &staged.0).unwrap();
        assert_eq!(applied.replaced, vec![install.0.join("teamproxy"), install.0.join("teamproxy-gui")]);
        assert_eq!(fs::read(install.0.join("teamproxy")).unwrap(), b"new cli");
        assert_eq!(fs::read(install.0.join("teamproxy-gui")).unwrap(), b"new gui");
        assert_eq!(mode(&install.0.join("teamproxy-gui")), 0o755);
        assert_eq!(listing(&install.0), vec!["README.txt", "teamproxy", "teamproxy-gui"]);
    }

    #[test]
    fn unix_replace_with_a_missing_staged_file_touches_nothing() {
        let install = fresh_dir("unix-missing");
        let staged = fresh_dir("unix-missing-staged");
        write_file(&install.0.join("teamproxy"), b"old cli");
        write_file(&install.0.join("teamproxy-gui"), b"old gui");
        write_file(&staged.0.join("teamproxy"), b"new cli");
        let target = crate::SelfUpdateTarget::LinuxDesktop {
            install_dir: install.0.clone(),
            arch: "x64".into(),
        };
        let err = crate::apply_staged_self_update(&target, &staged.0).unwrap_err();
        assert_eq!(err.kind, crate::UpdateFailureKind::Other);
        assert!(err.message.contains("teamproxy-gui"), "{}", err.message);
        assert_eq!(fs::read(install.0.join("teamproxy")).unwrap(), b"old cli");
        assert_eq!(fs::read(install.0.join("teamproxy-gui")).unwrap(), b"old gui");
        assert_eq!(listing(&install.0), vec!["teamproxy", "teamproxy-gui"]);
        let cli_target =
            crate::standalone_cli_target(&install.0.join("teamproxy"), crate::current_release_arch());
        let dir_staged = fresh_dir("unix-missing-dir");
        fs::create_dir_all(dir_staged.0.join("teamproxy")).unwrap();
        assert_eq!(
            crate::apply_staged_self_update(&cli_target, &dir_staged.0).unwrap_err().kind,
            crate::UpdateFailureKind::Other
        );
        assert_eq!(fs::read(install.0.join("teamproxy")).unwrap(), b"old cli");
    }
}
