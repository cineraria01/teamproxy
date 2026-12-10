#![cfg(target_os = "macos")]

use crate::launchd::{
    exit_wait, find_entry, legacy_running_detail, legacy_services_from, parse_launchctl_list,
    plan_install_rollback, plan_restart_legacy, plan_retire_legacy, plan_service_install,
    plan_service_start, plan_service_stop, plan_stop_legacy, plist_env_value,
    pool_for_service_label, render_plist, restarted_labels, step_labels, xml_escape,
    LaunchctlEntry, LaunchctlStep,
    RetirePlan, RunningJob,
};
use crate::{ProcessIdentity, ServiceConfig, ServiceStatus};
use anyhow::{anyhow, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// Rows of `launchctl list` for the user's GUI domain.
fn launchctl_entries() -> Result<Vec<LaunchctlEntry>> {
    let out = Command::new("launchctl")
        .arg("list")
        .output()
        .context("failed to run launchctl list")?;
    if !out.status.success() {
        return Err(anyhow!(
            "launchctl list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_launchctl_list(&String::from_utf8_lossy(&out.stdout)))
}

/// Plist of `label` in `~/Library/LaunchAgents`, when it exists.
fn existing_plist(label: &str) -> Option<PathBuf> {
    let path = plist_path(label);
    path.exists().then_some(path)
}

fn launchctl_run(args: &[&str]) -> Result<()> {
    let out = Command::new("launchctl")
        .args(args)
        .output()
        .with_context(|| format!("failed to run launchctl {}", args.join(" ")))?;
    if !out.status.success() {
        return Err(anyhow!(
            "launchctl {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// `launchctl bootout gui/<uid>/<label>`; a label launchd no longer knows counts as already booted out.
fn launchctl_bootout(label: &str) -> Result<()> {
    let target = format!("{}/{label}", gui_domain());
    let out = Command::new("launchctl")
        .args(["bootout", &target])
        .output()
        .context("failed to run launchctl bootout")?;
    if out.status.success() {
        return Ok(());
    }
    let still_loaded = launchctl_entries()
        .map(|entries| find_entry(&entries, label).is_some())
        .unwrap_or(true);
    if still_loaded {
        return Err(anyhow!(
            "launchctl bootout {target} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// Execute one planned step (plans come from `crate::launchd::plan_*`, which are unit-tested).
fn run_step(step: &LaunchctlStep) -> Result<()> {
    let domain = gui_domain();
    match step {
        LaunchctlStep::WritePlist { path, contents } => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            write_atomic_file(path, contents.as_bytes(), false)
        }
        LaunchctlStep::Bootout { label } => launchctl_bootout(label),
        LaunchctlStep::Enable { label } => launchctl_run(&["enable", &format!("{domain}/{label}")]),
        LaunchctlStep::Bootstrap { plist } => {
            launchctl_run(&["bootstrap", &domain, &plist.to_string_lossy()])
        }
        LaunchctlStep::Kickstart { label, restart } => {
            let target = format!("{domain}/{label}");
            if *restart {
                launchctl_run(&["kickstart", "-k", &target])
            } else {
                launchctl_run(&["kickstart", &target])
            }
        }
        LaunchctlStep::WaitExit { label, pid, timeout } => {
            let deadline = Instant::now() + *timeout;
            while is_process_alive(*pid) {
                if Instant::now() >= deadline {
                    return Err(anyhow!(
                        "{label} (pid {pid}) is still running {}s after bootout",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            }
            Ok(())
        }
        LaunchctlStep::MovePlist { label, from, to } => {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(from, to).with_context(|| {
                format!("failed to move {label} plist {} to {}", from.display(), to.display())
            })
        }
        LaunchctlStep::RemovePlist { path } => match fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(anyhow!(e).context(format!("failed to remove {}", path.display())))
            }
            _ => Ok(()),
        },
    }
}

fn run_steps(steps: &[LaunchctlStep]) -> Result<()> {
    steps.iter().try_for_each(run_step)
}

/// Run `steps` in order; on failure also report how many steps had already succeeded, so the
/// caller can revert exactly those.
fn run_steps_counted(steps: &[LaunchctlStep]) -> std::result::Result<(), (usize, anyhow::Error)> {
    for (i, step) in steps.iter().enumerate() {
        run_step(step).map_err(|e| (i, e))?;
    }
    Ok(())
}

/// Run a rollback plan to the end even when one step fails (each later step still helps), and
/// summarize the outcome for the error message.
fn run_rollback(steps: &[LaunchctlStep], what: &str) -> String {
    let failures: Vec<String> = steps
        .iter()
        .filter_map(|step| run_step(step).err().map(|e| format!("{e:#}")))
        .collect();
    if failures.is_empty() {
        format!("{what} restored")
    } else {
        format!("restoring {what} failed: {}", failures.join("; "))
    }
}

/// The live process of `label` (from `entries`) and how long to wait for it after `bootout`.
fn running_job(entries: &[LaunchctlEntry], label: &str, plist: Option<&Path>) -> Option<RunningJob> {
    let pid = find_entry(entries, label)?.pid?;
    let text = plist.and_then(|p| fs::read_to_string(p).ok());
    Some(RunningJob {
        pid,
        exit_timeout: exit_wait(text.as_deref()),
    })
}

/// `ExitTimeOut`-based wait for a legacy job's process (launchd default when the plist has none).
fn legacy_exit_wait(svc: &crate::LegacyService) -> Duration {
    let text = svc.path.as_deref().and_then(|p| fs::read_to_string(p).ok());
    exit_wait(text.as_deref())
}

/// Plan retiring `pool`'s legacy LaunchAgents (other than `keep`): bootout, wait for the process to
/// exit so the port is free, and move the plists out of `LaunchAgents` so launchd never loads them again.
fn plan_retire_for(pool: &str, keep: Option<&str>) -> Result<RetirePlan> {
    let entries = launchctl_entries()?;
    let legacy = legacy_services_from(pool, keep, &entries, existing_plist);
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(plan_retire_legacy(
        &legacy,
        &legacy_backup_dir(),
        secs,
        legacy_exit_wait,
        Path::exists,
    ))
}

/// Run the retire steps; when one fails, revert exactly the steps that already ran (last first)
/// so no legacy agent is left half-retired (booted out with its plist still moved away).
fn run_retire(plan: &RetirePlan) -> Result<()> {
    if let Err((executed, err)) = run_steps_counted(&plan.steps) {
        let undo = plan.undo_after(executed);
        if undo.is_empty() {
            return Err(err.context("failed to retire legacy LaunchAgent"));
        }
        let restore = run_rollback(&undo, "legacy LaunchAgent");
        return Err(err.context(format!("failed to retire legacy LaunchAgent; {restore}")));
    }
    Ok(())
}

fn retire_legacy_except(pool: &str, keep: Option<&str>) -> Result<Vec<crate::LegacyService>> {
    let plan = plan_retire_for(pool, keep)?;
    run_retire(&plan)?;
    Ok(plan.retired)
}

/// Legacy services of `pool` (fresh `launchctl list`) restricted to `labels`.
fn legacy_state_of(pool: &str, labels: &[String]) -> Vec<crate::LegacyService> {
    detect_legacy_services(pool)
        .into_iter()
        .filter(|svc| labels.contains(&svc.label))
        .collect()
}

pub fn stop_legacy_services(pool: &str) -> Result<Vec<crate::LegacyService>> {
    let legacy = legacy_services_from(pool, None, &launchctl_entries()?, existing_plist);
    let steps = plan_stop_legacy(&legacy, legacy_exit_wait);
    run_steps(&steps).context("failed to stop legacy LaunchAgent")?;
    Ok(legacy_state_of(pool, &step_labels(&steps)))
}

pub fn restart_legacy_services(pool: &str) -> Result<Vec<crate::LegacyService>> {
    let legacy = legacy_services_from(pool, None, &launchctl_entries()?, existing_plist);
    let steps = plan_restart_legacy(&legacy, legacy_exit_wait);
    run_steps(&steps).context("failed to restart legacy LaunchAgent")?;
    // Only the agent that was kickstarted/bootstrapped: duplicates that were just booted out
    // were not restarted.
    Ok(legacy_state_of(pool, &restarted_labels(&steps)))
}

/// Backups of retired legacy plists (outside `LaunchAgents`, which launchd loads wholesale at login).
fn legacy_backup_dir() -> PathBuf {
    home_dir()
        .join("Library")
        .join("Application Support")
        .join("teamproxy")
        .join("legacy-launchagents")
}

/// Environment value `key` recorded in the installed plist of `label` (see `render_plist`).
pub(crate) fn service_env_value(label: &str, key: &str) -> Option<String> {
    let text = fs::read_to_string(plist_path(label)).ok()?;
    plist_env_value(&text, key)
}

pub fn detect_legacy_services(pool: &str) -> Vec<crate::LegacyService> {
    let entries = launchctl_entries().unwrap_or_default();
    legacy_services_from(pool, None, &entries, existing_plist)
}

pub fn retire_legacy_services(pool: &str) -> Result<Vec<crate::LegacyService>> {
    retire_legacy_except(pool, None)
}

pub fn service_install(config: &ServiceConfig) -> Result<ServiceStatus> {
    // Before launchd opens `StandardOutPath` with its own umask (0644): directory 0700, log 0600.
    crate::prepare_service_log(config)?;
    // A legacy agent on the same port would make the new KeepAlive service crash-loop on EADDRINUSE.
    let retire = plan_retire_for(&config.pool, Some(&config.label))?;
    run_retire(&retire)?;
    let retired = retire.retired.clone();
    let path = plist_path(&config.label);
    // Our own job's old process (reinstall) must be gone before the new one binds the port.
    let running = running_job(&launchctl_entries()?, &config.label, existing_plist(&config.label).as_deref());
    let steps = plan_service_install(&retire, &config.label, &path, render_plist(config), running);
    if let Err(err) = run_steps(&steps[retire.steps.len()..]) {
        if retire.steps.is_empty() {
            return Err(err);
        }
        // Put the retired legacy agents back so the pool is not left without any server — after
        // removing our half-installed job, which would otherwise fight them at the next login.
        let backups: Vec<String> = retired
            .iter()
            .filter_map(|r| r.path.as_ref().map(|p| format!("{} → {}", r.label, p.display())))
            .collect();
        let restore = run_rollback(
            &plan_install_rollback(&retire, &config.label, &path),
            "legacy LaunchAgent",
        );
        return Err(err.context(format!(
            "service install failed after retiring legacy LaunchAgent (backups: {}); {restore}",
            backups.join(", ")
        )));
    }
    let mut status = service_status(&config.label)?;
    if !retired.is_empty() {
        let names: Vec<String> = retired
            .iter()
            .map(|r| match &r.path {
                Some(backup) => format!("{} (plist backed up to {})", r.label, backup.display()),
                None => r.label.clone(),
            })
            .collect();
        let note = format!("retired legacy LaunchAgent: {}", names.join(", "));
        status.detail = Some(match status.detail.take() {
            Some(d) => format!("{d}; {note}"),
            None => note,
        });
    }
    Ok(status)
}

pub fn service_uninstall(label: &str) -> Result<()> {
    launchctl_bootout(label)?;
    let path = plist_path(label);
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

pub fn service_status(label: &str) -> Result<ServiceStatus> {
    let installed = plist_path(label).exists();
    let entries = launchctl_entries()?;
    let entry = find_entry(&entries, label);
    let loaded = entry.is_some();
    let pid = entry.and_then(|e| e.pid);
    let legacy = pool_for_service_label(label)
        .map(|pool| legacy_services_from(pool, Some(label), &entries, existing_plist))
        .unwrap_or_default();
    let mut detail = if loaded {
        Some("launchd loaded".to_string())
    } else if installed {
        Some("plist present (not loaded)".to_string())
    } else {
        None
    };
    if pid.is_none() {
        if let Some(note) = legacy_running_detail(&legacy) {
            detail = Some(match detail {
                Some(d) => format!("{d}; {note}"),
                None => note,
            });
        }
    }
    Ok(ServiceStatus {
        label: label.to_string(),
        installed,
        enabled: loaded || installed,
        running: pid.is_some(),
        pid,
        detail,
        legacy,
    })
}

pub fn service_start(label: &str) -> Result<()> {
    let path = plist_path(label);
    let loaded = find_entry(&launchctl_entries()?, label).is_some();
    run_steps(&plan_service_start(label, loaded, &path, path.exists())?)
}

pub fn service_stop(label: &str) -> Result<()> {
    let entries = launchctl_entries()?;
    let loaded = find_entry(&entries, label).is_some();
    let running = running_job(&entries, label, existing_plist(label).as_deref());
    run_steps(&plan_service_stop(label, loaded, running))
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
    // Only the symlink `create_multicall_link` makes is ours: a real file of that name (another
    // install, the binary itself) is never deleted.
    if link_path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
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

/// `bash` (looked up on the child's `PATH`, then `/bin/bash`), else `/bin/sh`, running `script`
/// as the leader of a new session: no controlling terminal, so an installer prompt that opens
/// `/dev/tty` fails at once (ENXIO) instead of stopping the run with `SIGTTIN`; and its process
/// group id equals its pid, so the whole tree can be signalled at once.
pub(crate) fn installer_command(script: &Path, child_path: Option<&std::ffi::OsStr>) -> Command {
    use std::os::unix::process::CommandExt;
    extern "C" {
        fn setsid() -> i32;
    }
    let interpreter = child_path
        .and_then(|p| resolve_binary_in_path_var("bash", p))
        .or_else(|| {
            let bash = PathBuf::from("/bin/bash");
            is_executable_file(&bash).then_some(bash)
        })
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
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
    let deadline = Instant::now() + crate::INSTALLER_KILL_GRACE;
    loop {
        // Reap the leader: its zombie would otherwise keep the group "alive".
        let _ = child.try_wait();
        if !signal_process_group(pgid, 0) {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    signal_process_group(pgid, SIGKILL);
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

/// Longest socket path used (`sun_path` is 104 bytes on macOS, NUL included; kept with margin).
const SOCKET_PATH_MAX: usize = 92;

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

pub(crate) const INSTALL_OS: crate::InstallOs = crate::InstallOs::Macos;

pub(crate) fn self_update_facts(exe: &Path) -> crate::InstallFacts {
    crate::InstallFacts {
        os: INSTALL_OS,
        temp_dirs: crate::temp_dir_candidates(&["TMPDIR"], &["/tmp", "/private/tmp"], true),
        read_only_volume: volume_is_read_only(exe),
        // Same facts as Linux; the macOS rules decide by the `.app` layout, not by siblings.
        siblings: crate::existing_siblings(exe, &[crate::UNIX_GUI_NAME, crate::UNIX_CLI_NAME]),
    }
}

/// `statfs(2)` says the file system holding `path` is mounted read-only (`MNT_RDONLY`).
/// A path statfs cannot read counts as writable (the write probe decides later).
fn volume_is_read_only(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut buf = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated string and `buf` is a writable `statfs`.
    if unsafe { libc::statfs(c_path.as_ptr(), buf.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: statfs returned 0, so it filled `buf`.
    let stat = unsafe { buf.assume_init() };
    stat.f_flags & (libc::MNT_RDONLY as u32) != 0
}

/// `MacosAppBundle`: verify the staged `TeamProxy.app` (codesign + SuyaLabs team), copy it next
/// to the running bundle and swap the two directory entries in one `renamex_np(RENAME_SWAP)`.
/// `UnixCliBinary`: the shared Unix copy-then-`rename(2)` replace.
pub(crate) fn apply_staged_self_update(
    target: &crate::SelfUpdateTarget,
    staged_dir: &Path,
) -> std::result::Result<crate::AppliedSelfUpdate, crate::SelfUpdateError> {
    match target {
        crate::SelfUpdateTarget::MacosAppBundle { app_bundle, .. } => {
            swap_app_bundle(app_bundle, &staged_dir.join(crate::MACOS_APP_NAME))
        }
        other => crate::apply_unix_binaries(other, staged_dir),
    }
}

fn swap_app_bundle(
    current: &Path,
    staged_app: &Path,
) -> std::result::Result<crate::AppliedSelfUpdate, crate::SelfUpdateError> {
    use crate::{SelfUpdateError, UpdateFailureKind};
    if !staged_app.is_dir() {
        return Err(SelfUpdateError::new(
            UpdateFailureKind::Other,
            format!("업데이트 파일에 TeamProxy.app이 없습니다 ({}). 기존 앱은 그대로입니다.", staged_app.display()),
        ));
    }
    verify_release_codesign(staged_app)?;
    // Same folder as the running bundle: renamex_np only swaps entries on one volume.
    let stage = crate::sibling_update_path(current, "stage");
    let copied = Command::new("/usr/bin/ditto")
        .arg(staged_app)
        .arg(&stage)
        .stdin(Stdio::null())
        .output();
    let copy_error = match copied {
        Ok(out) if out.status.success() => None,
        Ok(out) => Some(SelfUpdateError::new(
            UpdateFailureKind::Other,
            format!(
                "새 앱을 설치 폴더에 복사하지 못했습니다 (ditto, exit {:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        )),
        Err(err) => Some(crate::self_update_io_error("ditto 실행", &stage, &err)),
    };
    if let Some(err) = copy_error {
        let _ = fs::remove_dir_all(&stage);
        return Err(err);
    }
    if let Err(err) = rename_swap(&stage, current) {
        let _ = fs::remove_dir_all(&stage);
        return Err(crate::self_update_io_error("앱 번들 원자 교체(renamex_np)", current, &err));
    }
    // `stage` now holds the previous bundle (a running process keeps its open files).
    let _ = fs::remove_dir_all(&stage);
    Ok(crate::AppliedSelfUpdate { replaced: vec![current.to_path_buf()] })
}

/// Atomically exchange two directory entries (`renamex_np(a, b, RENAME_SWAP)`).
fn rename_swap(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))
    };
    let (a, b) = (c(a)?, c(b)?);
    // SAFETY: both are valid NUL-terminated strings that outlive the call.
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// `codesign --verify --deep --strict` must pass and `codesign -dv --verbose=4` must name only
/// SuyaLabs' team (`crate::verify_suyalabs_team_identifier`). Any failure is `Security`.
fn verify_release_codesign(app: &Path) -> std::result::Result<(), crate::SelfUpdateError> {
    use crate::{SelfUpdateError, UpdateFailureKind};
    let run = |args: &[&str]| {
        Command::new("/usr/bin/codesign")
            .args(args)
            .arg(app)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| {
                SelfUpdateError::new(UpdateFailureKind::Security, format!("codesign 실행 실패: {err}"))
            })
    };
    let verify = run(&["--verify", "--deep", "--strict"])?;
    if !verify.status.success() {
        return Err(SelfUpdateError::new(
            UpdateFailureKind::Security,
            format!(
                "보안 차단: 새 버전의 코드 서명 검증에 실패했습니다 (codesign --verify): {}",
                String::from_utf8_lossy(&verify.stderr).trim()
            ),
        ));
    }
    let details = run(&["-dv", "--verbose=4"])?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&details.stdout),
        String::from_utf8_lossy(&details.stderr)
    );
    if !details.status.success() {
        return Err(SelfUpdateError::new(
            UpdateFailureKind::Security,
            format!("보안 차단: 새 버전의 서명 정보를 읽지 못했습니다 (codesign -dv): {}", text.trim()),
        ));
    }
    crate::verify_suyalabs_team_identifier(&text)
}

/// `open -n <app>`: a fresh instance of the (new) bundle through LaunchServices.
pub(crate) fn relaunch_self_app(target: &crate::SelfUpdateTarget) -> Result<()> {
    let crate::SelfUpdateTarget::MacosAppBundle { app_bundle, .. } = target else {
        return Err(crate::foreign_target_error(target).into());
    };
    let out = Command::new("/usr/bin/open")
        .arg("-n")
        .arg(app_bundle)
        .stdin(Stdio::null())
        .output()
        .context("open -n 실행 실패")?;
    if !out.status.success() {
        return Err(anyhow!(
            "새 TeamProxy 앱 실행 실패 (open -n {}, exit {:?}): {}",
            app_bundle.display(),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// `ditto -x -k <zip> <dest>`: keeps the code signature, symlinks and xattrs of the bundle.
pub(crate) fn extract_macos_app_zip(
    zip_path: &Path,
    dest_dir: &Path,
) -> std::result::Result<(), crate::SelfUpdateError> {
    use crate::{SelfUpdateError, UpdateFailureKind};
    let out = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(zip_path)
        .arg(dest_dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| crate::self_update_io_error("ditto 실행", zip_path, &err))?;
    if !out.status.success() {
        return Err(SelfUpdateError::new(
            UpdateFailureKind::Other,
            format!(
                "앱 압축을 풀지 못했습니다 (ditto -x -k, exit {:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
