#![cfg(target_os = "macos")]

use crate::app_bundle::{replace_bundle, sync_path, BundleOps};
use crate::launchd::{
    exit_wait, find_entry, install_undo_outcome, job_labels, legacy_running_detail, legacy_services_from, loaded_job_definition,
    loaded_job_entry, plan_install_rollback, plan_restart_legacy, plan_retire_legacy,
    plan_service_install, plan_service_start, plan_service_stop, plan_service_uninstall,
    plan_stop_legacy, plist_definition, plist_env_value, pool_for_service_label, render_plist, restarted_labels, step_label, step_labels,
    xml_escape, ExistingServiceSnapshot, LaunchctlEntry, LaunchctlStep, RetirePlan, RunningJob,
};
use crate::unix_tasks::ProcessRow;
use crate::{ProcessIdentity, ServiceConfig, ServiceDefinition, ServiceStatus};
use anyhow::{anyhow, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) use crate::unix_files::{
    available_disk_bytes, create_beneath, has_other_names, is_executable, open_beneath_nofollow, remove_beneath,
    remove_empty_dir_beneath, replace_beneath,
};
pub(crate) use crate::unix_tasks::kill_task_processes;

pub const PLATFORM_NAME: &str = "macos";

/// Minimum restart interval launchd enforces via `ThrottleInterval` in installed plists.
pub const SUPERVISOR_RESTART_INTERVAL: Duration =
    Duration::from_secs(crate::launchd::LAUNCHD_THROTTLE_INTERVAL_SECS);

const TERMINATE_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a process that got SIGKILL has to disappear.
const DEFAULT_TERMINATE_GRACE: Duration = Duration::from_secs(2);
const SIGKILL_CONFIRM_POLLS: usize = 40;

fn grace_poll_steps(grace: Duration, step: Duration) -> usize {
    let step_ns = step.as_nanos().max(1);
    usize::try_from(grace.as_nanos().div_ceil(step_ns)).unwrap_or(usize::MAX)
}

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
    let uid = Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "501".to_string());
    format!("gui/{uid}")
}

/// Success, stdout and stderr of `launchctl print gui/<uid>/<label>`: the domain services are
/// installed in and `bootout` acts on. `launchctl list` misses it from an SSH session.
fn launchctl_print(label: &str) -> Result<(bool, String, String)> {
    let out = Command::new("/bin/launchctl")
        .args(["print", &format!("{}/{label}", gui_domain())])
        .stdin(Stdio::null())
        .output()
        .context("failed to run launchctl print")?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    Ok((out.status.success(), text(&out.stdout), text(&out.stderr)))
}

/// Those of `labels` launchd has loaded.
fn launchctl_entries(labels: &[String]) -> Result<Vec<LaunchctlEntry>> {
    let mut entries = Vec::new();
    for label in labels {
        let (success, stdout, stderr) = launchctl_print(label)?;
        entries.extend(loaded_job_entry(label, success, &stdout, &stderr)?);
    }
    Ok(entries)
}

/// The job `label`, when launchd has it loaded.
fn launchctl_entry(label: &str) -> Result<Option<LaunchctlEntry>> {
    Ok(launchctl_entries(&[label.to_string()])?.pop())
}

/// Plist of `label` in `~/Library/LaunchAgents`, when it exists.
fn existing_plist(label: &str) -> Option<PathBuf> {
    let path = plist_path(label);
    path.exists().then_some(path)
}

fn launchctl_run(args: &[&str]) -> Result<()> {
    let out = Command::new("/bin/launchctl")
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
    let out = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .output()
        .context("failed to run launchctl bootout")?;
    if out.status.success() {
        return Ok(());
    }
    let still_loaded = launchctl_entry(label).map(|entry| entry.is_some()).unwrap_or(true);
    if still_loaded {
        return Err(anyhow!(
            "launchctl bootout {target} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// Seam around macOS `launchctl` and user LaunchAgents directories so `service_install` and
/// rollback can be exercised against real temp plists with a fake command runner (never touching
/// the real `launchd` session in tests).
trait LaunchdEnv {
    fn launch_agents_dir(&self) -> PathBuf;
    fn backup_dir(&self) -> PathBuf;
    /// Those of `labels` launchd has loaded.
    fn list_entries(&mut self, labels: &[String]) -> Result<Vec<LaunchctlEntry>>;
    fn bootout(&mut self, label: &str) -> Result<()>;
    fn enable(&mut self, label: &str) -> Result<()>;
    fn bootstrap(&mut self, plist: &Path) -> Result<()>;
    fn kickstart(&mut self, label: &str, restart: bool) -> Result<()>;
    fn wait_exit(&mut self, label: &str, pid: u32, timeout: Duration) -> Result<()>;
}

struct RealLaunchd;

impl LaunchdEnv for RealLaunchd {
    fn launch_agents_dir(&self) -> PathBuf {
        launch_agents_dir()
    }

    fn backup_dir(&self) -> PathBuf {
        legacy_backup_dir()
    }

    fn list_entries(&mut self, labels: &[String]) -> Result<Vec<LaunchctlEntry>> {
        launchctl_entries(labels)
    }

    fn bootout(&mut self, label: &str) -> Result<()> {
        launchctl_bootout(label)
    }

    fn enable(&mut self, label: &str) -> Result<()> {
        let domain = gui_domain();
        launchctl_run(&["enable", &format!("{domain}/{label}")])
    }

    fn bootstrap(&mut self, plist: &Path) -> Result<()> {
        let domain = gui_domain();
        launchctl_run(&["bootstrap", &domain, &plist.to_string_lossy()])
    }

    fn kickstart(&mut self, label: &str, restart: bool) -> Result<()> {
        let target = format!("{}/{label}", gui_domain());
        if restart {
            launchctl_run(&["kickstart", "-k", &target])
        } else {
            launchctl_run(&["kickstart", &target])
        }
    }

    fn wait_exit(&mut self, label: &str, pid: u32, timeout: Duration) -> Result<()> {
        // At `timeout` launchd sends SIGKILL: leave that kill the time to take effect.
        let deadline = Instant::now() + timeout + DEFAULT_TERMINATE_GRACE;
        while is_process_alive(pid) {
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
}

/// Execute one planned step (plans come from `crate::launchd::plan_*`, which are unit-tested).
fn run_step_with(step: &LaunchctlStep, env: &mut dyn LaunchdEnv) -> Result<()> {
    match step {
        LaunchctlStep::WritePlist { path, contents, mode } => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            match mode {
                Some(m) => write_atomic_file_mode(path, contents, *m, true),
                None => write_atomic_file(path, contents, false),
            }
        }
        LaunchctlStep::Bootout { label } => env.bootout(label),
        LaunchctlStep::Enable { label } => env.enable(label),
        LaunchctlStep::Bootstrap { plist } => env.bootstrap(plist),
        LaunchctlStep::Kickstart { label, restart } => env.kickstart(label, *restart),
        LaunchctlStep::WaitExit { label, pid, timeout } => env.wait_exit(label, *pid, *timeout),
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

fn run_steps_with(steps: &[LaunchctlStep], env: &mut dyn LaunchdEnv) -> Result<()> {
    for step in steps {
        run_step_with(step, env)?;
    }
    Ok(())
}

fn run_steps(steps: &[LaunchctlStep]) -> Result<()> {
    run_steps_with(steps, &mut RealLaunchd)
}

/// Run `steps` in order; on failure also report how many steps had already succeeded, so the
/// caller can revert exactly those.
fn run_steps_counted_with(
    steps: &[LaunchctlStep],
    env: &mut dyn LaunchdEnv,
) -> std::result::Result<(), (usize, anyhow::Error)> {
    for (i, step) in steps.iter().enumerate() {
        run_step_with(step, env).map_err(|e| (i, e))?;
    }
    Ok(())
}

/// Run a rollback plan to the end even when one step fails (each later step still helps); what
/// failed, by label.
fn run_rollback_steps(steps: &[LaunchctlStep], env: &mut dyn LaunchdEnv) -> Vec<String> {
    let failed = |step| run_step_with(step, env).err().map(|e| format!("{}: {e:#}", step_label(step)));
    steps.iter().filter_map(failed).collect()
}

/// [`run_rollback_steps`], summarized for the error message.
fn run_rollback_with(steps: &[LaunchctlStep], what: &str, env: &mut dyn LaunchdEnv) -> String {
    let failures = run_rollback_steps(steps, env);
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
fn plan_retire_with(
    pool: &str,
    keep: Option<&str>,
    entries: &[LaunchctlEntry],
    env: &dyn LaunchdEnv,
) -> RetirePlan {
    let agents_dir = env.launch_agents_dir();
    let existing_in = |label: &str| {
        let p = agents_dir.join(format!("{label}.plist"));
        p.exists().then_some(p)
    };
    let legacy = legacy_services_from(pool, keep, entries, existing_in);
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    plan_retire_legacy(&legacy, &env.backup_dir(), secs, legacy_exit_wait, Path::exists)
}

/// Run the retire steps; when one fails, revert exactly the steps that already ran (last first)
/// so no legacy agent is left half-retired (booted out with its plist still moved away).
fn run_retire_with(plan: &RetirePlan, env: &mut dyn LaunchdEnv) -> Result<()> {
    if let Err((executed, err)) = run_steps_counted_with(&plan.steps, env) {
        let undo = plan.undo_after(executed);
        if undo.is_empty() {
            return Err(err.context("failed to retire legacy LaunchAgent"));
        }
        let restore = run_rollback_with(&undo, "legacy LaunchAgent", env);
        return Err(err.context(format!("failed to retire legacy LaunchAgent; {restore}")));
    }
    Ok(())
}

fn retire_legacy_except(pool: &str, keep: Option<&str>) -> Result<Vec<crate::LegacyService>> {
    let mut env = RealLaunchd;
    let entries = env.list_entries(&job_labels(pool, keep))?;
    let plan = plan_retire_with(pool, keep, &entries, &env);
    run_retire_with(&plan, &mut env)?;
    Ok(plan.retired)
}

/// Legacy services of `pool` (asked afresh) restricted to `labels`.
fn legacy_state_of(pool: &str, labels: &[String]) -> Vec<crate::LegacyService> {
    detect_legacy_services(pool)
        .into_iter()
        .filter(|svc| labels.contains(&svc.label))
        .collect()
}

pub fn stop_legacy_services(pool: &str) -> Result<Vec<crate::LegacyService>> {
    let legacy = legacy_services_from(pool, None, &launchctl_entries(&job_labels(pool, None))?, existing_plist);
    let steps = plan_stop_legacy(&legacy, legacy_exit_wait);
    run_steps(&steps).context("failed to stop legacy LaunchAgent")?;
    Ok(legacy_state_of(pool, &step_labels(&steps)))
}

pub fn restart_legacy_services(pool: &str) -> Result<Vec<crate::LegacyService>> {
    let legacy = legacy_services_from(pool, None, &launchctl_entries(&job_labels(pool, None))?, existing_plist);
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

pub fn service_definition(label: &str) -> ServiceDefinition {
    let Ok((success, stdout, stderr)) = launchctl_print(label) else {
        return ServiceDefinition::Unknown;
    };
    loaded_job_definition(success, &stdout, &stderr).unwrap_or_else(|| {
        let path = plist_path(label);
        match fs::read_to_string(&path) {
            Ok(text) => plist_definition(Some(&path), plist_env_value(&text, crate::SERVICE_CONFIG_ENV)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ServiceDefinition::Absent,
            Err(_) => ServiceDefinition::Unknown,
        }
    })
}

pub fn detect_legacy_services(pool: &str) -> Vec<crate::LegacyService> {
    let entries = launchctl_entries(&job_labels(pool, None)).unwrap_or_default();
    legacy_services_from(pool, None, &entries, existing_plist)
}

pub fn retire_legacy_services(pool: &str) -> Result<Vec<crate::LegacyService>> {
    retire_legacy_except(pool, None)
}

fn read_optional_plist_bytes_and_mode(path: &Path) -> Result<Option<(Vec<u8>, Option<u32>)>> {
    match fs::read(path) {
        Ok(bytes) => {
            let mode = fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o777);
            Ok(Some((bytes, mode)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow!(e).context(format!("failed to read existing plist {}", path.display()))),
    }
}

/// What an install replaced ([`crate::ServiceInstallUndo`]). [`plan_install_rollback`] puts it
/// back, for an install that fails part-way and for a finished one alike.
#[derive(Debug)]
pub(crate) struct InstallUndo {
    pool: String,
    label: String,
    path: PathBuf,
    previous: Option<ExistingServiceSnapshot>,
    retire: RetirePlan,
}

impl InstallUndo {
    /// The rollback from what launchd runs now.
    fn rollback(&self, env: &mut dyn LaunchdEnv) -> Vec<LaunchctlStep> {
        let running = env
            .list_entries(&job_labels(&self.pool, Some(&self.label)))
            .ok()
            .and_then(|entries| running_job(&entries, &self.label, self.path.exists().then_some(self.path.as_path())));
        plan_install_rollback(&self.retire, &self.label, &self.path, self.previous.as_ref(), running)
    }

    pub(crate) fn undo(self) -> Result<Vec<String>> {
        self.undo_with(&mut RealLaunchd)
    }

    fn undo_with(&self, env: &mut dyn LaunchdEnv) -> Result<Vec<String>> {
        let failures = run_rollback_steps(&self.rollback(env), env);
        let own = self.previous.is_some().then_some(self.label.as_str());
        install_undo_outcome(own, &self.retire, failures, Path::exists)
    }
}

fn service_install_with(config: &ServiceConfig, env: &mut dyn LaunchdEnv) -> Result<(ServiceStatus, InstallUndo)> {
    // Before launchd opens `StandardOutPath` with its own umask (0644): directory 0700, log 0600.
    crate::prepare_service_log(config)?;
    let agents_dir = env.launch_agents_dir();
    let path = agents_dir.join(format!("{}.plist", config.label));
    let labels = job_labels(&config.pool, Some(&config.label));
    let initial_entries = env.list_entries(&labels)?;
    let existing_entry = find_entry(&initial_entries, &config.label);
    let previous = read_optional_plist_bytes_and_mode(&path)?.map(|(plist_bytes, mode)| {
        ExistingServiceSnapshot {
            plist_bytes,
            mode,
            was_loaded: existing_entry.is_some(),
            was_running: existing_entry.and_then(|e| e.pid).is_some(),
        }
    });
    // A legacy agent on the same port would make the new KeepAlive service crash-loop on EADDRINUSE.
    let retire = plan_retire_with(&config.pool, Some(&config.label), &initial_entries, env);
    run_retire_with(&retire, env)?;
    let retired = retire.retired.clone();
    // Our own job's old process (reinstall) must be gone before the new one binds the port.
    let entries_for_own = if retire.steps.is_empty() {
        initial_entries
    } else {
        env.list_entries(&labels)?
    };
    let existing_own = path.exists().then_some(path.as_path());
    let running = running_job(&entries_for_own, &config.label, existing_own);
    let steps = plan_service_install(&retire, &config.label, &path, render_plist(config), running);
    let undo = InstallUndo { pool: config.pool.clone(), label: config.label.clone(), path, previous, retire };
    if let Err((executed, err)) = run_steps_counted_with(&steps[undo.retire.steps.len()..], env) {
        // When `WritePlist` (step 0) itself failed atomically, our own plist and job were never
        // mutated; only undo legacy retirement if any legacy agents were retired.
        let rollback = if executed == 0 {
            undo.retire.undo_after(undo.retire.steps.len())
        } else {
            undo.rollback(env)
        };
        if rollback.is_empty() {
            return Err(err);
        }
        if undo.retire.steps.is_empty() {
            let what = if undo.previous.is_some() {
                "previous LaunchAgent"
            } else {
                "pre-install LaunchAgent state"
            };
            let restore = run_rollback_with(&rollback, what, env);
            return Err(err.context(format!("service install failed; {restore}")));
        }
        let backups: Vec<String> = retired
            .iter()
            .filter_map(|r| r.path.as_ref().map(|p| format!("{} → {}", r.label, p.display())))
            .collect();
        let what = if executed > 0 && undo.previous.is_some() {
            "previous and legacy LaunchAgent"
        } else {
            "legacy LaunchAgent"
        };
        let restore = run_rollback_with(&rollback, what, env);
        return Err(err.context(format!(
            "service install failed after retiring legacy LaunchAgent (backups: {}); {restore}",
            backups.join(", ")
        )));
    }
    let mut status = service_status_with(&config.label, env)?;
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
    Ok((status, undo))
}

pub fn service_install(config: &ServiceConfig) -> Result<(ServiceStatus, InstallUndo)> {
    service_install_with(config, &mut RealLaunchd)
}

pub fn service_uninstall(label: &str) -> Result<()> {
    let entries = launchctl_entries(&[label.to_string()])?;
    let path = plist_path(label);
    let running = running_job(&entries, label, existing_plist(label).as_deref());
    run_steps(&plan_service_uninstall(label, running, &path))
}

fn service_status_with(label: &str, env: &mut dyn LaunchdEnv) -> Result<ServiceStatus> {
    let agents_dir = env.launch_agents_dir();
    let installed = agents_dir.join(format!("{label}.plist")).exists();
    let pool = pool_for_service_label(label);
    let entries = env.list_entries(&job_labels(pool.unwrap_or_default(), Some(label)))?;
    let entry = find_entry(&entries, label);
    let loaded = entry.is_some();
    let pid = entry.and_then(|e| e.pid);
    let existing_in = |l: &str| {
        let p = agents_dir.join(format!("{l}.plist"));
        p.exists().then_some(p)
    };
    let legacy = pool
        .map(|pool| legacy_services_from(pool, Some(label), &entries, existing_in))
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

pub fn service_status(label: &str) -> Result<ServiceStatus> {
    service_status_with(label, &mut RealLaunchd)
}

pub fn service_status_for_display(label: &str) -> Result<ServiceStatus> {
    service_status(label)
}

pub fn service_start(label: &str) -> Result<()> {
    let path = plist_path(label);
    let loaded = launchctl_entry(label)?.is_some();
    run_steps(&plan_service_start(label, loaded, &path, path.exists())?)
}

pub fn service_stop(label: &str) -> Result<()> {
    let entries = launchctl_entries(&[label.to_string()])?;
    let loaded = find_entry(&entries, label).is_some();
    let running = running_job(&entries, label, existing_plist(label).as_deref());
    run_steps(&plan_service_stop(label, loaded, running))
}

pub fn service_definition_problem(_label: &str) -> Option<String> {
    None
}

pub fn service_restart(config: &ServiceConfig) -> Result<()> {
    let label = config.label.as_str();
    let target = format!("{}/{label}", gui_domain());
    // End the old server within the config's grace first: `kickstart -k` gives it only the
    // `ExitTimeOut` of the plist launchd has loaded, 20s in one installed before that key was
    // written. `KeepAlive` brings it back; `kickstart` alone just skips the throttle wait.
    let pid = launchctl_entry(label).ok().flatten().and_then(|entry| entry.pid);
    let stopped = pid.is_some_and(|pid| {
        let id = ProcessIdentity { pid, start_token: process_start_token(pid), command_contains: None };
        terminate_verified_process_with_grace(&id, config.stop_grace).unwrap_or(false)
    });
    let args: &[&str] = if stopped { &["kickstart", &target] } else { &["kickstart", "-k", &target] };
    let out = Command::new("/bin/launchctl")
        .args(args)
        .output()
        .context("launchctl kickstart failed")?;
    if !out.status.success() {
        service_stop(label)?;
        service_start(label)?;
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
    Command::new("/usr/bin/open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to launch macOS open")?;
    Ok(())
}

pub fn show_notification(title: &str, body: &str) -> Result<()> {
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.args(crate::notify::osascript_args(title, body));
    crate::notify::run(cmd, crate::notify::LIMIT)
}

/// True when macOS `ps -o stat=` output describes a running (non-zombie/non-dead) process.
fn ps_stat_is_alive(stat: &str) -> bool {
    let trimmed = stat.trim();
    !trimmed.is_empty() && !matches!(trimmed.chars().next(), Some('Z' | 'X'))
}

pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // `/bin/kill -0` succeeds even for an unreaped zombie (`Z`) child.
    // `/bin/ps -o stat= -p <pid>` reports `Z`/`Z+` for zombies and exits non-zero when gone.
    match Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(out) => out.status.success() && ps_stat_is_alive(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
    }
}

pub fn file_dev_ino(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

pub fn process_start_token(pid: u32) -> Option<String> {
    process_start_token_for(pid, "utc:")
}

pub fn process_start_token_for_old_builds(pid: u32) -> Option<String> {
    process_lstart(pid, crate::LstartZone::System)
}

pub(crate) fn process_start_token_for(pid: u32, recorded: &str) -> Option<String> {
    crate::mac_start_token_for(recorded, |zone| process_lstart(pid, zone))
}

fn process_lstart(pid: u32, zone: crate::LstartZone) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // System tools by absolute path: a server started with a bare PATH must still record, verify
    // and stop its process.
    let mut ps = Command::new("/bin/ps");
    ps.args(["-o", "lstart=", "-p", &pid.to_string()]).env("LC_ALL", "C").env("LC_TIME", "C");
    match zone {
        crate::LstartZone::Utc => ps.env("TZ", "UTC"),
        crate::LstartZone::System => ps.env_remove("TZ"),
        crate::LstartZone::Inherited => &mut ps,
    };
    let out = ps.output().ok()?;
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
    let out = Command::new("/bin/ps")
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

pub fn process_env_values(pid: u32, keys: &[&str]) -> Vec<(String, String)> {
    let Ok(out) = Command::new("/bin/ps")
        .args(["eww", "-o", "command=", "-p", &pid.to_string()])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    crate::parse_ps_eww_env_values(&String::from_utf8_lossy(&out.stdout), keys)
}

fn process_ppid(pid: u32) -> Option<u32> {
    let out = Command::new("/bin/ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse::<u32>().ok()
}

/// What `/bin/ps` prints. It also fails, without a word, when every process asked about is gone.
fn ps_text(args: &[&str]) -> Option<String> {
    let out = Command::new("/bin/ps").args(args).stdin(Stdio::null()).output().ok()?;
    if !out.status.success() && !out.stderr.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Every process there is. `None` when the list cannot be read.
pub(crate) fn process_table() -> Option<Vec<ProcessRow>> {
    // SAFETY: geteuid(2) takes nothing and cannot fail.
    let user = unsafe { libc::geteuid() };
    let text = ps_text(&["-ax", "-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "uid=", "-o", "stat="])?;
    crate::unix_tasks::parse_ps_table(&text, user)
}

/// Which of `pids` were started with `key=value` in their environment (or were given it as an
/// argument: `ps` shows both in one line).
pub(crate) fn marked_processes(pids: &[u32], key: &str, value: &str) -> Option<Vec<u32>> {
    crate::unix_tasks::find_marked(pids, key, value, &mut |pids| {
        let list = pids.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
        ps_text(&["eww", "-o", "command=", "-p", &list])
    })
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
        || process_start_token_for(expected.pid, expected.start_token.as_deref().unwrap_or_default()),
        || process_command_line(expected.pid),
    )
}

pub(crate) fn verify_process_identity(expected: &ProcessIdentity) -> Result<()> {
    verify_process_identity_outcome(expected).into_result()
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
    // `kill -KILL` returns asynchronously before the kernel finishes reaping; callers rebind the
    // port right after, so confirm the process is gone (matching Windows `terminate_verified_process`).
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
            Command::new("/bin/kill")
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
    let status = Command::new("/bin/kill")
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

fn write_atomic_file_mode(path: &Path, content: &[u8], mode: u32, enforce_mode: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let path = &crate::atomic_write_target(path)?;
    let tmp = crate::atomic_temp_path(path);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    let written = f
        .write_all(content)
        .and_then(|()| f.sync_all())
        .and_then(|()| if enforce_mode { f.set_permissions(fs::Permissions::from_mode(mode)) } else { Ok(()) })
        .and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        // Whatever failed (disk full, …), the temp file may hold part of a secret.
        let _ = fs::remove_file(&tmp);
    }
    Ok(written?)
}

pub fn write_atomic_file(path: &Path, content: &[u8], secret_mode: bool) -> Result<()> {
    let mode = if secret_mode { 0o600 } else { 0o644 };
    write_atomic_file_mode(path, content, mode, secret_mode)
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

pub(crate) const DEVELOPER_TOOL_DIRS: &[&str] = &[
    "~/.cargo",
    "~/.rustup",
    "~/.codex/packages/standalone",
    "~/.nvm/versions",
    "~/.volta/bin",
    "~/.volta/tools",
    "/opt/homebrew/bin",
    "/opt/homebrew/lib",
    "/opt/homebrew/opt",
    "/opt/homebrew/Cellar",
    "/usr/local/bin",
    "/usr/local/lib",
    "/usr/local/opt",
    "/usr/local/Cellar",
    "/Library/Developer/CommandLineTools",
    "/Applications/Xcode.app",
];
pub(crate) const DEVELOPER_BIN_DIRS: &[&str] =
    &["~/.cargo/bin", "~/.volta/bin", "/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"];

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
/// (the same folder as on Linux, not `~/Library`).
pub fn default_cursor_versions_dir() -> PathBuf {
    home_dir().join(".local").join("share").join("cursor-agent").join("versions")
}

/// The launcher inside one unpacked Cursor build.
pub fn cursor_build_executable(build_dir: &Path) -> Option<PathBuf> {
    Some(build_dir.join("cursor-agent")).filter(|p| is_executable_file(p))
}

/// `ego-browser` install locations outside a shell `PATH` (an app launched from Finder has
/// only the system `PATH`): the user bin dir, then Homebrew's prefixes.
pub fn default_ego_browser_candidates() -> Vec<PathBuf> {
    vec![
        home_dir().join(".local").join("bin").join("ego-browser"),
        PathBuf::from("/opt/homebrew/bin/ego-browser"),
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

fn render_gui_autostart_plist(gui_bin: &Path, log_path: &Path) -> String {
    let prog = xml_escape(&gui_bin.to_string_lossy());
    let log_str = xml_escape(&log_path.to_string_lossy());
    format!(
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
  <key>Umask</key>
  <integer>63</integer>
  <key>StandardOutPath</key>
  <string>{log_str}</string>
  <key>StandardErrorPath</key>
  <string>{log_str}</string>
</dict>
</plist>
"#
    )
}

fn autostart_enable_at(gui_bin: &Path, plist_path: &Path, log_path: &Path) -> Result<()> {
    crate::open_private_log_file(log_path).map(drop)?;
    let content = render_gui_autostart_plist(gui_bin, log_path);
    write_atomic_file(plist_path, content.as_bytes(), false)
}

pub fn autostart_enable(gui_bin: &Path) -> Result<()> {
    autostart_enable_at(
        gui_bin,
        &gui_autostart_plist_path(),
        &default_log_dir().join("teamproxy-gui.log"),
    )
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

/// How a directory on the way to a file is opened.
pub(crate) const DIR_WALK_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY;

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

/// `MacosAppBundle`: copy the staged `TeamProxy.app` onto the target volume, verify that staged
/// copy right before swap (codesign + SuyaLabs designated requirement & team), and swap the two
/// directory entries in one `renamex_np(RENAME_SWAP)`.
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
    swap_app_bundle_with(current, staged_app, verify_release_codesign)
}

/// Internal test seam behind [`swap_app_bundle`]: copies `staged_app` onto the same volume as
/// `current`; [`replace_bundle`] commits that copy to the disk, runs `verify_bundle` on it right
/// before `renamex_np` (closing the TOCTOU window) and cleans up the stage directory.
fn swap_app_bundle_with<F>(
    current: &Path,
    staged_app: &Path,
    mut verify_bundle: F,
) -> std::result::Result<crate::AppliedSelfUpdate, crate::SelfUpdateError>
where
    F: FnMut(&Path) -> std::result::Result<(), crate::SelfUpdateError>,
{
    use crate::{SelfUpdateError, UpdateFailureKind};
    if !staged_app.is_dir() {
        return Err(SelfUpdateError::new(
            UpdateFailureKind::Other,
            format!(
                "업데이트 파일에 TeamProxy.app이 없습니다 ({}). 기존 앱은 그대로입니다.",
                staged_app.display()
            ),
        ));
    }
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
    replace_bundle(
        current,
        &stage,
        BundleOps { verify: &mut verify_bundle, swap: &rename_swap, sync: &sync_path },
    )?;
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

/// Inline `codesign -R` requirement string (`=` prefix tells codesign to compile literal requirement
/// text rather than treat the argument as a file path).
fn codesign_designated_requirement() -> String {
    format!(
        "=anchor apple generic and certificate leaf[subject.OU] = \"{}\"",
        crate::SELF_UPDATE_REQUIRED_TEAM
    )
}

/// `codesign --verify --deep --strict -R <SuyaLabs requirement>` must pass and
/// `codesign -dv --verbose=4` must name only SuyaLabs' team
/// (`crate::verify_suyalabs_team_identifier`). Any failure is `Security`.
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
    let requirement = codesign_designated_requirement();
    let verify = run(&["--verify", "--deep", "--strict", "-R", &requirement])?;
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
    use crate::{
        apply_staged_self_update, check_self_update_writable, create_multicall_link,
        create_private_dir_all, current_release_arch, file_is_private, resolve_binary_in_path,
        resolve_binary_in_path_var, run_installer_script_with, standalone_cli_target,
        InstallerRunOptions, InstallerRunResult, SelfUpdateError, SelfUpdateTarget, TempDirGuard,
        UpdateFailureKind, INSTALLER_CUT_MARKER, INSTALLER_MAX_LINES, INSTALLER_MAX_LINE_BYTES,
        INSTALLER_MAX_TOTAL_BYTES, INSTALLER_TAIL_LINES,
    };
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use teamproxy_testkit::{wait_until_blocking, HANG_GUARD};

    fn fresh_dir(tag: &str) -> TempDirGuard {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tp-macos-{tag}-{}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            crate::random_hex_suffix()
        ));
        fs::create_dir_all(&dir).unwrap();
        TempDirGuard(dir)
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

    fn write_fake_bundle(app_dir: &Path, version_tag: &str) {
        write_file(
            &app_dir.join("Contents").join("Info.plist"),
            format!("<plist>{version_tag}</plist>").as_bytes(),
        );
        let gui = app_dir.join("Contents").join("MacOS").join("teamproxy-gui");
        let cli = app_dir.join("Contents").join("MacOS").join("teamproxy");
        write_file(&gui, format!("{version_tag}-gui").as_bytes());
        write_file(&cli, format!("{version_tag}-cli").as_bytes());
        fs::set_permissions(&gui, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        write_file(
            &app_dir.join("Contents").join("Resources").join(format!("{version_tag}-marker.txt")),
            version_tag.as_bytes(),
        );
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
                // PENDIN is the kernel's own state: macOS sets it whenever ICANON comes back.
                now.assume_init().c_lflag & !libc::PENDIN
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
    fn create_private_dir_all_is_owner_only() {
        let base = fresh_dir("private-dir");
        let leaf = base.0.join("a").join("b");
        create_private_dir_all(&leaf).unwrap();
        assert_eq!(mode(&leaf), 0o700);
        assert_eq!(mode(&base.0.join("a")), 0o700);
        // An existing, looser folder is tightened.
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir_all(&leaf).unwrap();
        assert_eq!(mode(&leaf), 0o700);
    }

    #[test]
    fn file_is_private_reports_group_or_world_access() {
        let dir = fresh_dir("file-private");
        let f = dir.0.join("secret.json");
        fs::write(&f, b"{}").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(file_is_private(&f), Some(true));
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(file_is_private(&f), Some(false));
        fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(file_is_private(&f), Some(false));
        assert_eq!(file_is_private(&dir.0.join("missing.json")), None);
    }

    #[test]
    fn gui_autostart_sets_private_umask_and_prepares_0600_log() {
        let dir = fresh_dir("gui-autostart");
        let gui_bin = Path::new("/Applications/TeamProxy.app/Contents/MacOS/teamproxy-gui");
        let plist = dir.0.join("LaunchAgents").join("com.teamproxy.gui.plist");
        let log_dir = dir.0.join("logs");
        let log_path = log_dir.join("teamproxy-gui.log");

        // Pre-create a looser 0755 dir and 0644 log file to verify in-place tightening too.
        fs::create_dir_all(&log_dir).unwrap();
        fs::set_permissions(&log_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&log_path, b"old gui log\n").unwrap();
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).unwrap();

        autostart_enable_at(gui_bin, &plist, &log_path).unwrap();

        let xml = fs::read_to_string(&plist).unwrap();
        assert!(
            xml.contains("<key>Umask</key>\n  <integer>63</integer>"),
            "GUI autostart plist must set Umask 63 (0077):\n{xml}"
        );
        assert_eq!(mode(&log_dir), 0o700, "GUI log dir must be 0700");
        assert_eq!(mode(&log_path), 0o600, "GUI log file must be tightened to 0600");
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "old gui log\n");
    }

    #[test]
    fn terminate_verified_process_polls_after_sigkill_and_errors_if_still_alive() {
        let id = ProcessIdentity {
            pid: 99999,
            start_token: None,
            command_contains: None,
        };
        // Process that ignores SIGTERM and exits on the 3rd poll after SIGKILL → Ok(true).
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
        assert_eq!(kill_polls_left, 0, "must keep polling after SIGKILL until process exits");

        // Process that remains alive even after SIGKILL polling expires → Err.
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
        // Drains for 60 polls (3s at 50ms/poll): exceeds the default 2s (40 polls) cutoff,
        // but exits cleanly well within a 10s drain grace.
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

        // Same 3s drain under the default 2s path escalates to SIGKILL after 40 polls.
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

        // Still alive past the full 10s grace → escalates to SIGKILL and confirms exit.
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
        assert_eq!(SUPERVISOR_RESTART_INTERVAL, Duration::from_secs(10));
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
    fn ps_stat_is_alive_rejects_zombies_dead_and_empty() {
        for alive in ["R", "S", "Ss", "Rs+", "U", "T", "I", "  S+  \n"] {
            assert!(ps_stat_is_alive(alive), "expected alive for {alive:?}");
        }
        for dead in ["", "   ", "\n", "Z", "Z+", "ZN", "X", "  Z+\n"] {
            assert!(!ps_stat_is_alive(dead), "expected not alive for {dead:?}");
        }
    }

    #[test]
    fn zombie_child_is_not_alive() {
        assert!(is_process_alive(std::process::id()));
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        teamproxy_testkit::wait_until_blocking("child becomes a zombie before being reaped", || {
            Command::new("/bin/ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .ok()
                .is_some_and(|out| {
                    out.status.success()
                        && String::from_utf8_lossy(&out.stdout).trim().starts_with('Z')
                })
        });
        assert!(
            !is_process_alive(pid),
            "unreaped zombie child (pid {pid}) must not be reported alive"
        );
        let _ = child.wait();
        assert!(!is_process_alive(pid));
    }

    #[test]
    fn multicall_link_never_deletes_target_or_creates_a_cycle() {
        let dir = fresh_dir("link-unix");
        let bin = dir.0.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let target = bin.join("teamproxy");
        fs::write(&target, b"real-binary").unwrap();

        // alias == target file name in the same dir: the binary is left untouched (not deleted/relinked).
        assert_eq!(create_multicall_link(&target, &bin, "teamproxy").unwrap(), target);
        assert!(!fs::symlink_metadata(&target).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"real-binary");

        // Normal link, then an idempotent re-run.
        let link = create_multicall_link(&target, &bin, "teamclaude").unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(create_multicall_link(&target, &bin, "teamclaude").unwrap(), link);

        // Target given through the alias link itself (`teamclaude install` run via the link): no self-loop.
        create_multicall_link(&link, &bin, "teamclaude").unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(fs::read(&link).unwrap(), b"real-binary");

        // Target reached through another link that points at the alias: still resolves, no cycle.
        let via = dir.0.join("via");
        symlink(&link, &via).unwrap();
        create_multicall_link(&via, &bin, "teamclaude").unwrap();
        assert_eq!(fs::read(&via).unwrap(), b"real-binary");

        // A stale link to some other file is replaced.
        let other = dir.0.join("old-teamproxy");
        fs::write(&other, b"old").unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&other, &link).unwrap();
        create_multicall_link(&target, &bin, "teamclaude").unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), target);
    }

    #[test]
    fn foreign_symlinks_are_protected_from_self_link_and_multicall_removal() {
        let dir = fresh_dir("foreign-symlink");
        let bin = dir.0.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let foreign_target = dir.0.join("unrelated-tool");
        fs::write(&foreign_target, b"foreign").unwrap();
        let foreign_self = bin.join("teamproxy");
        symlink(&foreign_target, &foreign_self).unwrap();
        let our_exe = dir.0.join("app").join("teamproxy");
        fs::create_dir_all(our_exe.parent().unwrap()).unwrap();
        fs::write(&our_exe, b"ours").unwrap();

        assert!(
            !crate::self_link_removable_at(&foreign_self, &foreign_self),
            "foreign symlink must not be removable"
        );
        assert_eq!(
            crate::plan_self_link_at(&our_exe, &foreign_self, &foreign_self),
            crate::SelfLinkPlan::KeepExistingBinary,
            "foreign symlink must not be overwritten by self-link install"
        );
        assert!(
            !remove_multicall_link(&bin, "teamproxy").unwrap(),
            "remove_multicall_link must leave foreign symlink untouched"
        );
        assert_eq!(fs::read_link(&foreign_self).unwrap(), foreign_target);

        let foreign_alias = bin.join("teamclaude");
        symlink(&foreign_target, &foreign_alias).unwrap();
        assert!(
            create_multicall_link(&our_exe, &bin, "teamclaude").is_err(),
            "create_multicall_link must refuse to overwrite a foreign symlink"
        );
        assert_eq!(fs::read_link(&foreign_alias).unwrap(), foreign_target);
        assert!(!remove_multicall_link(&bin, "teamclaude").unwrap());
        assert_eq!(fs::read_link(&foreign_alias).unwrap(), foreign_target);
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
        assert_eq!(resolve_binary_in_path(&plain.to_string_lossy()), None);
        assert_eq!(resolve_binary_in_path(&exe.to_string_lossy()), Some(exe));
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
        assert_eq!(resolve_binary_in_path_var("tp-fake-cli", &path_var), Some(exe.clone()));
        assert_eq!(resolve_binary_in_path_var("tp-not-exec", &path_var), None);
        assert_eq!(resolve_binary_in_path_var("tp-fake-cli", std::ffi::OsStr::new("")), None);
        // An explicit path ignores PATH entirely.
        assert_eq!(
            resolve_binary_in_path_var(exe.to_str().unwrap(), std::ffi::OsStr::new("")),
            Some(exe)
        );
    }

    // ── POSIX shell installer runs ──

    fn installer_opts(parent: &Path, timeout: Duration) -> InstallerRunOptions {
        InstallerRunOptions {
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
        wait_until_blocking(&format!("{what} {pid} to be gone"), || !is_process_alive(pid));
    }

    fn run_collect(script: &str, o: &InstallerRunOptions) -> (InstallerRunResult, Vec<String>) {
        let mut lines = Vec::new();
        let res = run_installer_script_with(script, o, Arc::new(AtomicBool::new(false)), |l| {
            lines.push(l.to_string())
        })
        .unwrap();
        (res, lines)
    }

    fn run_until_stopped(
        script: &str,
        timeout: Duration,
        cancel_on_start: bool,
    ) -> (InstallerRunResult, Option<u32>, Duration) {
        let parent = fresh_dir("inst-stop");
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let mut pid = None;
        let started = Instant::now();
        let res = run_installer_script_with(script, &installer_opts(&parent.0, timeout), cancel, |l| {
            if pid.is_none() {
                pid = l.trim().parse::<u32>().ok();
            }
            if l == "started" && cancel_on_start {
                flag.store(true, Ordering::SeqCst);
            }
        })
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
            InstallerRunResult {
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
        let res = run_installer_script_with(script, &o, Arc::new(AtomicBool::new(false)), |l| {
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
        let res = run_installer_script_with(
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
            assert!(line.len() <= INSTALLER_MAX_LINE_BYTES, "{}", line.len());
            assert!(line.ends_with(INSTALLER_CUT_MARKER));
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
        let total = INSTALLER_MAX_LINES + 100;
        let script = format!(
            "i=0\nwhile [ $i -lt {total} ]; do echo \"l$i\"; i=$((i+1)); done\necho 'fatal: reason'\n"
        );
        let (res, lines) = run_collect(&script, &installer_opts(&parent.0, HANG_GUARD));
        assert!(res.success && res.truncated, "{res:?}");
        let dropped = total + 1 - INSTALLER_MAX_LINES;
        let omitted = dropped - INSTALLER_TAIL_LINES;
        assert_eq!(res.lines_emitted, INSTALLER_MAX_LINES + 1 + INSTALLER_TAIL_LINES);
        assert_eq!(lines.len(), res.lines_emitted);
        assert_eq!(lines[INSTALLER_MAX_LINES - 1], format!("l{}", INSTALLER_MAX_LINES - 1));
        assert_eq!(lines[INSTALLER_MAX_LINES], format!("… 설치 로그 {omitted}줄 생략 …"));
        assert_eq!(lines[INSTALLER_MAX_LINES + 1], format!("l{}", total - INSTALLER_TAIL_LINES + 1));
        assert_eq!(lines.last().unwrap(), "fatal: reason", "the failure reason survives the cap");
        assert_no_scratch_left(&parent.0);
    }

    #[test]
    fn installer_total_byte_cap_truncates() {
        let parent = fresh_dir("inst-bytes");
        let script = "line=$(printf '%4000s' '' | tr ' ' a)\ni=0\nwhile [ $i -lt 300 ]; do echo \"$line\"; i=$((i+1)); done\n";
        let (res, lines) = run_collect(script, &installer_opts(&parent.0, HANG_GUARD));
        assert!(res.success && res.truncated, "{res:?}");
        let live = INSTALLER_MAX_TOTAL_BYTES / 4000;
        assert_eq!(res.lines_emitted, live + 1 + INSTALLER_TAIL_LINES);
        assert!(lines[..live].iter().map(String::len).sum::<usize>() <= INSTALLER_MAX_TOTAL_BYTES);
        assert_eq!(lines[live], format!("… 설치 로그 {}줄 생략 …", 300 - live - INSTALLER_TAIL_LINES));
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
        let parent = fresh_dir("inst-panic");
        let pid = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&pid);
        let o = installer_opts(&parent.0, HANG_GUARD);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_installer_script_with(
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

    // ── Unix & macOS self-update ──

    #[test]
    fn unix_cli_replace_swaps_bytes_sets_0755_and_leaves_no_temp() {
        let install = fresh_dir("unix-ok");
        let staged = fresh_dir("unix-ok-staged");
        let bin = install.0.join("teamproxy");
        write_file(&bin, b"old binary v2.0.19");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let held = fs::File::open(&bin).unwrap();
        write_file(&staged.0.join("teamproxy"), b"new binary v2.0.20");
        let target = standalone_cli_target(&bin, current_release_arch());
        check_self_update_writable(&target).unwrap();
        let applied = apply_staged_self_update(&target, &staged.0).unwrap();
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
        let target = SelfUpdateTarget::LinuxDesktop { install_dir: install.0.clone(), arch: "x64".into() };
        let applied = apply_staged_self_update(&target, &staged.0).unwrap();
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
        let target = SelfUpdateTarget::LinuxDesktop { install_dir: install.0.clone(), arch: "x64".into() };
        let err = apply_staged_self_update(&target, &staged.0).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Other);
        assert!(err.message.contains("teamproxy-gui"), "{}", err.message);
        assert_eq!(fs::read(install.0.join("teamproxy")).unwrap(), b"old cli");
        assert_eq!(fs::read(install.0.join("teamproxy-gui")).unwrap(), b"old gui");
        assert_eq!(listing(&install.0), vec!["teamproxy", "teamproxy-gui"]);
        let cli_target = standalone_cli_target(&install.0.join("teamproxy"), current_release_arch());
        let dir_staged = fresh_dir("unix-missing-dir");
        fs::create_dir_all(dir_staged.0.join("teamproxy")).unwrap();
        assert_eq!(apply_staged_self_update(&cli_target, &dir_staged.0).unwrap_err().kind, UpdateFailureKind::Other);
        assert_eq!(fs::read(install.0.join("teamproxy")).unwrap(), b"old cli");
    }

    #[test]
    fn swap_app_bundle_replaces_bundle_atomically_and_cleans_up_stage() {
        let install = fresh_dir("bundle-swap-ok");
        let staged = fresh_dir("bundle-swap-staged");
        let app_bundle = install.0.join(crate::MACOS_APP_NAME);
        let staged_bundle = staged.0.join(crate::MACOS_APP_NAME);
        write_fake_bundle(&app_bundle, "v1");
        write_fake_bundle(&staged_bundle, "v2");

        let mut verified_path = None;
        let applied = swap_app_bundle_with(&app_bundle, &staged_bundle, |stage| {
            // Verification must run on the on-volume stage copy, closing the TOCTOU window.
            assert_ne!(stage, staged_bundle.as_path());
            assert_eq!(stage.parent(), app_bundle.parent());
            assert_eq!(
                fs::read(stage.join("Contents").join("MacOS").join("teamproxy-gui")).unwrap(),
                b"v2-gui"
            );
            verified_path = Some(stage.to_path_buf());
            Ok(())
        })
        .unwrap();

        assert_eq!(applied.replaced, vec![app_bundle.clone()]);
        assert!(verified_path.is_some());
        assert_eq!(
            fs::read(app_bundle.join("Contents").join("MacOS").join("teamproxy-gui")).unwrap(),
            b"v2-gui"
        );
        assert_eq!(
            fs::read(app_bundle.join("Contents").join("MacOS").join("teamproxy")).unwrap(),
            b"v2-cli"
        );
        assert!(app_bundle.join("Contents").join("Resources").join("v2-marker.txt").is_file());
        assert!(!app_bundle.join("Contents").join("Resources").join("v1-marker.txt").exists());
        assert_eq!(
            listing(&install.0),
            vec![crate::MACOS_APP_NAME.to_string()],
            "no stage or previous bundle leftovers"
        );
    }

    #[test]
    fn swap_app_bundle_preserves_original_and_cleans_stage_on_verification_or_swap_failure() {
        let install = fresh_dir("bundle-swap-fail");
        let staged = fresh_dir("bundle-swap-fail-staged");
        let app_bundle = install.0.join(crate::MACOS_APP_NAME);
        let staged_bundle = staged.0.join(crate::MACOS_APP_NAME);
        write_fake_bundle(&app_bundle, "v1");
        write_fake_bundle(&staged_bundle, "v2");

        // 1. Injected codesign verification failure: original v1 stays intact, stage is removed.
        let err = swap_app_bundle_with(&app_bundle, &staged_bundle, |_| {
            Err(SelfUpdateError::new(UpdateFailureKind::Security, "모의 codesign 검증 실패"))
        })
        .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security);
        assert_eq!(
            fs::read(app_bundle.join("Contents").join("MacOS").join("teamproxy-gui")).unwrap(),
            b"v1-gui"
        );
        assert!(app_bundle.join("Contents").join("Resources").join("v1-marker.txt").is_file());
        assert!(!app_bundle.join("Contents").join("Resources").join("v2-marker.txt").exists());
        assert_eq!(
            listing(&install.0),
            vec![crate::MACOS_APP_NAME.to_string()],
            "stage copy must be removed when verification fails"
        );

        // 2. Swap target does not exist (`renamex_np(RENAME_SWAP)` fails): stage is removed.
        let missing_dir = fresh_dir("bundle-swap-missing");
        let missing_app = missing_dir.0.join(crate::MACOS_APP_NAME);
        let err = swap_app_bundle_with(&missing_app, &staged_bundle, |_| Ok(())).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Other);
        assert!(listing(&missing_dir.0).is_empty(), "stage copy must be removed when renamex_np fails");

        // 3. Staged bundle missing: original v1 untouched, no stage created.
        let err = swap_app_bundle_with(&app_bundle, &staged.0.join("absent.app"), |_| Ok(())).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Other);
        assert_eq!(
            fs::read(app_bundle.join("Contents").join("MacOS").join("teamproxy-gui")).unwrap(),
            b"v1-gui"
        );
        assert_eq!(listing(&install.0), vec![crate::MACOS_APP_NAME.to_string()]);
    }

    #[test]
    fn extract_macos_app_zip_unpacks_bundle_intact() {
        let src = fresh_dir("app-zip-src");
        let out = fresh_dir("app-zip-out");
        let src_app = src.0.join(crate::MACOS_APP_NAME);
        write_fake_bundle(&src_app, "v2");
        let link = src_app.join("Contents").join("Resources").join("info-link");
        symlink("../Info.plist", &link).unwrap();

        let zip_path = src.0.join("TeamProxy-test.app.zip");
        let status = Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(&src_app)
            .arg(&zip_path)
            .status()
            .unwrap();
        assert!(status.success(), "ditto -c -k failed");

        crate::extract_macos_app_zip(&zip_path, &out.0).unwrap();
        let unpacked = out.0.join(crate::MACOS_APP_NAME);
        assert_eq!(
            fs::read(unpacked.join("Contents").join("MacOS").join("teamproxy-gui")).unwrap(),
            b"v2-gui"
        );
        assert_eq!(
            fs::read(unpacked.join("Contents").join("Info.plist")).unwrap(),
            b"<plist>v2</plist>"
        );
        let unpacked_link = unpacked.join("Contents").join("Resources").join("info-link");
        assert!(fs::symlink_metadata(&unpacked_link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&unpacked_link).unwrap(), PathBuf::from("../Info.plist"));
    }

    #[test]
    fn verify_release_codesign_requirement_syntax_compiles_on_macos() {
        let req = codesign_designated_requirement();
        assert!(req.starts_with("=anchor apple generic"));
        assert!(req.contains(crate::SELF_UPDATE_REQUIRED_TEAM));
        // `/usr/bin/true` is Apple-signed (not SuyaLabs), so `-R` must reject it as a requirement
        // mismatch rather than a syntax/file-not-found error.
        let err = verify_release_codesign(Path::new("/usr/bin/true")).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security);
        assert!(
            !err.message.contains("invalid requirement specification"),
            "codesign -R requirement syntax must be valid: {}",
            err.message
        );
    }

    // ── service_install rollback with fake LaunchdEnv ──

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FakeLaunchctlCall {
        Bootout(String),
        Enable(String),
        Bootstrap { plist: PathBuf, disk_bytes: Option<Vec<u8>> },
        Kickstart { label: String, restart: bool },
        WaitExit { label: String, pid: u32 },
    }

    struct FakeLaunchd {
        agents_dir: PathBuf,
        backup_dir: PathBuf,
        entries: Vec<LaunchctlEntry>,
        bootstrap_fail_times: usize,
        calls: Vec<FakeLaunchctlCall>,
    }

    impl FakeLaunchd {
        fn new(root: &Path, entries: Vec<LaunchctlEntry>, bootstrap_fail_times: usize) -> Self {
            Self {
                agents_dir: root.join("LaunchAgents"),
                backup_dir: root.join("legacy-backup"),
                entries,
                bootstrap_fail_times,
                calls: Vec::new(),
            }
        }
    }

    impl LaunchdEnv for FakeLaunchd {
        fn launch_agents_dir(&self) -> PathBuf {
            self.agents_dir.clone()
        }

        fn backup_dir(&self) -> PathBuf {
            self.backup_dir.clone()
        }

        fn list_entries(&mut self, labels: &[String]) -> Result<Vec<LaunchctlEntry>> {
            Ok(self.entries.iter().filter(|e| labels.contains(&e.label)).cloned().collect())
        }

        fn bootout(&mut self, label: &str) -> Result<()> {
            self.calls.push(FakeLaunchctlCall::Bootout(label.to_string()));
            self.entries.retain(|e| e.label != label);
            Ok(())
        }

        fn enable(&mut self, label: &str) -> Result<()> {
            self.calls.push(FakeLaunchctlCall::Enable(label.to_string()));
            Ok(())
        }

        fn bootstrap(&mut self, plist: &Path) -> Result<()> {
            let disk_bytes = fs::read(plist).ok();
            self.calls.push(FakeLaunchctlCall::Bootstrap {
                plist: plist.to_path_buf(),
                disk_bytes,
            });
            if self.bootstrap_fail_times > 0 {
                self.bootstrap_fail_times -= 1;
                return Err(anyhow!("simulated launchctl bootstrap failure"));
            }
            Ok(())
        }

        fn kickstart(&mut self, label: &str, restart: bool) -> Result<()> {
            self.calls.push(FakeLaunchctlCall::Kickstart {
                label: label.to_string(),
                restart,
            });
            Ok(())
        }

        fn wait_exit(&mut self, label: &str, pid: u32, _timeout: Duration) -> Result<()> {
            self.calls.push(FakeLaunchctlCall::WaitExit {
                label: label.to_string(),
                pid,
            });
            Ok(())
        }
    }

    fn test_service_config(root: &Path) -> ServiceConfig {
        ServiceConfig {
            pool: "claude".into(),
            label: "com.teamproxy.claude".into(),
            program: PathBuf::from("/usr/local/bin/teamproxy"),
            args: vec!["server".into()],
            env: vec![("TEAMCLAUDE_PROVIDER".into(), "anthropic".into())],
            log_path: root.join("logs").join("teamclaude.log"),
            stop_grace: Duration::from_secs(45),
        }
    }

    #[test]
    fn service_install_rollback_restores_running_plist_and_restarts_on_bootstrap_failure() {
        let dir = fresh_dir("svc-rollback-running");
        let cfg = test_service_config(&dir.0);
        let agents_dir = dir.0.join("LaunchAgents");
        fs::create_dir_all(&agents_dir).unwrap();
        let plist_path = agents_dir.join("com.teamproxy.claude.plist");
        let original_bytes = b"<?xml version=\"1.0\"?><!-- original running v1 --><plist><dict/></plist>".to_vec();
        fs::write(&plist_path, &original_bytes).unwrap();

        let mut env = FakeLaunchd::new(
            &dir.0,
            vec![LaunchctlEntry {
                pid: Some(4242),
                label: "com.teamproxy.claude".into(),
            }],
            1,
        );

        let err = service_install_with(&cfg, &mut env).unwrap_err();
        assert!(format!("{err:#}").contains("simulated launchctl bootstrap failure"), "{err:#}");

        // Original plist must survive on disk with its exact original bytes.
        assert_eq!(
            fs::read(&plist_path).unwrap(),
            original_bytes,
            "failed reinstall must restore the exact original plist bytes"
        );

        let new_bytes = render_plist(&cfg).into_bytes();
        assert_eq!(
            env.calls,
            vec![
                // Forward install attempt
                FakeLaunchctlCall::Bootout("com.teamproxy.claude".into()),
                FakeLaunchctlCall::WaitExit {
                    label: "com.teamproxy.claude".into(),
                    pid: 4242,
                },
                FakeLaunchctlCall::Enable("com.teamproxy.claude".into()),
                FakeLaunchctlCall::Bootstrap {
                    plist: plist_path.clone(),
                    disk_bytes: Some(new_bytes),
                },
                // Rollback: clean half-installed state, write original bytes, bootstrap + kickstart
                FakeLaunchctlCall::Bootout("com.teamproxy.claude".into()),
                FakeLaunchctlCall::Bootstrap {
                    plist: plist_path,
                    disk_bytes: Some(original_bytes),
                },
                FakeLaunchctlCall::Kickstart {
                    label: "com.teamproxy.claude".into(),
                    restart: false,
                },
            ]
        );
    }

    #[test]
    fn service_install_rollback_restores_stopped_plist_and_bootstraps_without_kickstart() {
        let dir = fresh_dir("svc-rollback-stopped");
        let cfg = test_service_config(&dir.0);
        let agents_dir = dir.0.join("LaunchAgents");
        fs::create_dir_all(&agents_dir).unwrap();
        let plist_path = agents_dir.join("com.teamproxy.claude.plist");
        // Raw non-UTF8 bytes verify binary-safe restoration.
        let original_bytes = b"bplist00\x00\xff\xfeoriginal-stopped-v1".to_vec();
        fs::write(&plist_path, &original_bytes).unwrap();

        let mut env = FakeLaunchd::new(
            &dir.0,
            vec![LaunchctlEntry {
                pid: None,
                label: "com.teamproxy.claude".into(),
            }],
            1,
        );

        let err = service_install_with(&cfg, &mut env).unwrap_err();
        assert!(format!("{err:#}").contains("simulated launchctl bootstrap failure"), "{err:#}");

        assert_eq!(
            fs::read(&plist_path).unwrap(),
            original_bytes,
            "failed reinstall must restore the exact original bytes even for non-UTF8 plists"
        );

        let new_bytes = render_plist(&cfg).into_bytes();
        assert_eq!(
            env.calls,
            vec![
                FakeLaunchctlCall::Bootout("com.teamproxy.claude".into()),
                FakeLaunchctlCall::Enable("com.teamproxy.claude".into()),
                FakeLaunchctlCall::Bootstrap {
                    plist: plist_path.clone(),
                    disk_bytes: Some(new_bytes),
                },
                FakeLaunchctlCall::Bootout("com.teamproxy.claude".into()),
                FakeLaunchctlCall::Bootstrap {
                    plist: plist_path,
                    disk_bytes: Some(original_bytes),
                },
            ]
        );
    }

    #[test]
    fn service_install_rollback_removes_plist_on_fresh_install_bootstrap_failure() {
        let dir = fresh_dir("svc-rollback-fresh");
        let cfg = test_service_config(&dir.0);
        let plist_path = dir.0.join("LaunchAgents").join("com.teamproxy.claude.plist");
        let mut env = FakeLaunchd::new(&dir.0, Vec::new(), 1);

        let err = service_install_with(&cfg, &mut env).unwrap_err();
        assert!(format!("{err:#}").contains("simulated launchctl bootstrap failure"), "{err:#}");

        assert!(
            !plist_path.exists(),
            "failed fresh install must remove the half-installed plist"
        );

        let new_bytes = render_plist(&cfg).into_bytes();
        assert_eq!(
            env.calls,
            vec![
                FakeLaunchctlCall::Bootout("com.teamproxy.claude".into()),
                FakeLaunchctlCall::Enable("com.teamproxy.claude".into()),
                FakeLaunchctlCall::Bootstrap {
                    plist: plist_path,
                    disk_bytes: Some(new_bytes),
                },
                FakeLaunchctlCall::Bootout("com.teamproxy.claude".into()),
            ]
        );
    }

    #[test]
    fn service_install_rollback_restores_legacy_agent_on_fresh_install_failure() {
        let dir = fresh_dir("svc-rollback-legacy");
        let cfg = test_service_config(&dir.0);
        let agents_dir = dir.0.join("LaunchAgents");
        fs::create_dir_all(&agents_dir).unwrap();
        let legacy_plist = agents_dir.join("com.hyeongsu.teamclaude.plist");
        let legacy_bytes = b"<plist>legacy-claude</plist>".to_vec();
        fs::write(&legacy_plist, &legacy_bytes).unwrap();
        let own_plist = agents_dir.join("com.teamproxy.claude.plist");

        let mut env = FakeLaunchd::new(
            &dir.0,
            vec![LaunchctlEntry {
                pid: Some(777),
                label: "com.hyeongsu.teamclaude".into(),
            }],
            1,
        );

        let err = service_install_with(&cfg, &mut env).unwrap_err();
        assert!(format!("{err:#}").contains("legacy LaunchAgent restored"), "{err:#}");
        assert!(!own_plist.exists(), "half-installed canonical plist must be removed");
        assert_eq!(
            fs::read(&legacy_plist).unwrap(),
            legacy_bytes,
            "legacy plist must be moved back to LaunchAgents"
        );
        assert!(
            env.calls.contains(&FakeLaunchctlCall::Bootstrap {
                plist: legacy_plist,
                disk_bytes: Some(legacy_bytes),
            }),
            "legacy agent must be bootstrapped back: {:?}",
            env.calls
        );
    }

    /// A finished install whose server never comes up is undone the same way: the earlier plist and
    /// the legacy agent are back, and one that did not start again is named.
    #[test]
    fn undoing_a_finished_install_restores_the_earlier_plist_and_the_legacy_agent() {
        for bootstrap_fails in [false, true] {
            let dir = fresh_dir("svc-undo");
            let cfg = test_service_config(&dir.0);
            let agents_dir = dir.0.join("LaunchAgents");
            fs::create_dir_all(&agents_dir).unwrap();
            let own_plist = agents_dir.join("com.teamproxy.claude.plist");
            let legacy_plist = agents_dir.join("com.hyeongsu.teamclaude.plist");
            fs::write(&own_plist, "<plist>own</plist>").unwrap();
            fs::write(&legacy_plist, "<plist>legacy</plist>").unwrap();
            let loaded = LaunchctlEntry { pid: None, label: "com.hyeongsu.teamclaude".into() };
            let mut env = FakeLaunchd::new(&dir.0, vec![loaded], 0);
            let (_, undo) = service_install_with(&cfg, &mut env).unwrap();
            assert!(!legacy_plist.exists());

            env.calls.clear();
            env.bootstrap_fail_times = usize::from(bootstrap_fails);
            let undone = undo.undo_with(&mut env);
            assert_eq!(fs::read_to_string(&own_plist).unwrap(), "<plist>own</plist>");
            assert_eq!(fs::read_to_string(&legacy_plist).unwrap(), "<plist>legacy</plist>");
            // Only the legacy agent was loaded before.
            assert_eq!(
                env.calls,
                [
                    FakeLaunchctlCall::Bootout("com.teamproxy.claude".into()),
                    FakeLaunchctlCall::Enable("com.hyeongsu.teamclaude".into()),
                    FakeLaunchctlCall::Bootstrap {
                        plist: legacy_plist,
                        disk_bytes: Some(b"<plist>legacy</plist>".to_vec()),
                    },
                ]
            );
            if bootstrap_fails {
                let err = undone.unwrap_err().to_string();
                assert_eq!(err, "com.hyeongsu.teamclaude: simulated launchctl bootstrap failure");
            } else {
                assert_eq!(undone.unwrap(), ["com.teamproxy.claude", "com.hyeongsu.teamclaude"]);
            }
        }
    }

    #[test]
    fn service_install_rollback_restores_unloaded_plist_without_bootstrap_or_kickstart() {
        let dir = fresh_dir("svc-rollback-unloaded");
        let cfg = test_service_config(&dir.0);
        let agents_dir = dir.0.join("LaunchAgents");
        fs::create_dir_all(&agents_dir).unwrap();
        let plist_path = agents_dir.join("com.teamproxy.claude.plist");
        let original_bytes = b"<?xml version=\"1.0\"?><!-- stopped by user via bootout --><plist><dict/></plist>".to_vec();
        fs::write(&plist_path, &original_bytes).unwrap();
        fs::set_permissions(&plist_path, fs::Permissions::from_mode(0o600)).unwrap();

        // Plist is on disk, but `launchctl list` does not contain it (e.g. after `teamproxy stop`).
        let mut env = FakeLaunchd::new(&dir.0, Vec::new(), 1);

        let err = service_install_with(&cfg, &mut env).unwrap_err();
        assert!(format!("{err:#}").contains("simulated launchctl bootstrap failure"), "{err:#}");

        assert_eq!(
            fs::read(&plist_path).unwrap(),
            original_bytes,
            "failed reinstall must restore the exact original plist bytes"
        );
        assert_eq!(
            mode(&plist_path),
            0o600,
            "restored plist must preserve original file permissions"
        );

        let new_bytes = render_plist(&cfg).into_bytes();
        assert_eq!(
            env.calls,
            vec![
                // Forward install attempt
                FakeLaunchctlCall::Bootout("com.teamproxy.claude".into()),
                FakeLaunchctlCall::Enable("com.teamproxy.claude".into()),
                FakeLaunchctlCall::Bootstrap {
                    plist: plist_path,
                    disk_bytes: Some(new_bytes),
                },
                // Rollback: bootout only, restore plist on disk, NEVER bootstrap or kickstart
                FakeLaunchctlCall::Bootout("com.teamproxy.claude".into()),
            ]
        );
    }
}
