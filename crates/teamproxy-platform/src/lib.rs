//! Cross-platform OS isolation layer for teamproxy.
//!
//! All OS-specific implementations (macOS launchd/Keychain, Linux systemd/procfs,
//! Windows schtasks/PowerShell) live exclusively inside `macos.rs`, `linux.rs`,
//! and `windows.rs`. Common crates call only the platform-neutral API here.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod imp;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod imp;
// Pure Windows script/XML renderers: built on every OS so the renderers are checked everywhere.
#[allow(dead_code)]
mod windows_render;
mod notify;
// Only macOS installs an app bundle; the order it is swapped in is tested on every Unix.
#[cfg(any(target_os = "macos", all(test, unix)))]
mod app_bundle;
// What Linux and macOS do the same way; each `imp` names it as its own.
#[cfg(unix)]
mod unix_files;
#[cfg(unix)]
mod unix_tasks;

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
    /// How long the server gets to end by itself when it is stopped, before it may be killed.
    pub stop_grace: std::time::Duration,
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
    /// Legacy services (e.g. `com.hyeongsu.teamclaude`) found for the same pool. They bind the same
    /// port, so a running one keeps this service from starting. Always empty outside macOS.
    #[serde(default)]
    pub legacy: Vec<LegacyService>,
}

/// A legacy (pre-teamproxy, e.g. `com.hyeongsu.teamclaude`) OS service that serves the same pool/port.
///
/// Contract shared by CLI and GUI: detect with [`detect_legacy_services`], retire (unload + back up
/// the definition so it can never fight the new service for the port) with [`retire_legacy_services`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LegacyService {
    pub label: String,
    /// Definition file (plist / unit / task) if it still exists on disk.
    pub path: Option<PathBuf>,
    /// Registered with the OS service manager (e.g. loaded in launchd's `gui/<uid>` domain).
    pub loaded: bool,
    pub running: bool,
    pub pid: Option<u32>,
}

/// Legacy service labels that historically ran `pool` ("claude", "codex", "agy", "grok", "cursor", "gateway").
/// Pure and OS-independent so CLI/GUI tests can rely on it.
pub fn legacy_service_labels(pool: &str) -> Vec<String> {
    let names: &[&str] = match pool {
        "claude" | "anthropic" => &["teamclaude"],
        "codex" => &["teamcodex"],
        "agy" => &["teamagy"],
        "grok" => &["teamgrok"],
        "cursor" | "build" => &["teambuild", "teamcursor"],
        "gateway" => &["teamgateway"],
        _ => &[],
    };
    names.iter().map(|n| format!("com.hyeongsu.{n}")).collect()
}

/// Detect legacy services for `pool` that exist on this machine (empty where the OS never had them).
pub fn detect_legacy_services(pool: &str) -> Vec<LegacyService> {
    imp::detect_legacy_services(pool)
}

/// Unload/stop legacy services for `pool` and move their definitions aside (backup), returning what was retired.
/// Each returned entry's `path` is where the definition was backed up to (if it had one).
/// Permanent (they no longer start at login): meant for install, not for stop/restart.
pub fn retire_legacy_services(pool: &str) -> Result<Vec<LegacyService>> {
    imp::retire_legacy_services(pool)
}

/// Stop `pool`'s loaded legacy services for this login session only (macOS `launchctl bootout`,
/// waiting for the process to exit); their definitions stay, so they start again at next login.
/// Returns the stopped services as they are afterwards. Always empty outside macOS.
pub fn stop_legacy_services(pool: &str) -> Result<Vec<LegacyService>> {
    imp::stop_legacy_services(pool)
}

/// Restart `pool`'s legacy service: exactly one is restarted (running > loaded > first with a
/// definition on disk); every other loaded one is only stopped first, since they share the port.
/// A loaded one is `kickstart -k`ed; an unloaded one is bootstrapped and kickstarted (never
/// re-enabled). Returns the touched services as they are afterwards. Always empty outside macOS.
pub fn restart_legacy_services(pool: &str) -> Result<Vec<LegacyService>> {
    imp::restart_legacy_services(pool)
}

/// Pure `launchctl print` / legacy-LaunchAgent logic. Built on every OS so the parsing is checked
/// by the Linux/Windows verification too.
#[allow(dead_code)]
pub(crate) mod launchd {
    use super::{legacy_service_labels, LegacyService, ServiceConfig, ServiceDefinition};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    pub(crate) fn xml_escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    fn xml_unescape(value: &str) -> String {
        value
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    }

    /// `ThrottleInterval` (seconds) written into installed macOS LaunchAgent plists.
    pub(crate) const LAUNCHD_THROTTLE_INTERVAL_SECS: u64 = 10;

    pub(crate) fn render_plist(config: &ServiceConfig) -> String {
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
    <integer>{throttle}</integer>
    <key>ExitTimeOut</key>
    <integer>{exit_timeout}</integer>
    <key>Umask</key>
    <integer>63</integer>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
            label = xml_escape(&config.label),
            throttle = LAUNCHD_THROTTLE_INTERVAL_SECS,
            exit_timeout = config.stop_grace.as_millis().div_ceil(1_000).max(1),
        )
    }

    /// Value of `key` inside the plist's `EnvironmentVariables` dict (the inverse of [`render_plist`]).
    pub(crate) fn plist_env_value(plist: &str, key: &str) -> Option<String> {
        let start = plist.find("<key>EnvironmentVariables</key>")?;
        let rest = &plist[start..];
        let dict_open = rest.find("<dict>")? + "<dict>".len();
        let dict_close = rest[dict_open..].find("</dict>")? + dict_open;
        let mut body = &rest[dict_open..dict_close];
        let mut found = None;
        while let Some(k_start) = body.find("<key>") {
            let after_key = &body[k_start + "<key>".len()..];
            let k_end = after_key.find("</key>")?;
            let name = xml_unescape(after_key[..k_end].trim());
            let after = &after_key[k_end + "</key>".len()..];
            let s_start = after.find("<string>")? + "<string>".len();
            let s_end = after[s_start..].find("</string>")? + s_start;
            if name == key {
                found = Some(xml_unescape(&after[s_start..s_end]));
            }
            body = &after[s_end + "</string>".len()..];
        }
        found
    }

    /// What the plist at `path` runs, given the `TEAMCLAUDE_CONFIG` value it carries. Without one the
    /// server opens the defaults of the home whose `Library/LaunchAgents` holds the plist.
    pub(crate) fn plist_definition(path: Option<&Path>, config: Option<String>) -> ServiceDefinition {
        let home = path
            .and_then(Path::parent)
            .filter(|dir| dir.ends_with("Library/LaunchAgents"))
            .and_then(|dir| dir.ancestors().nth(2));
        ServiceDefinition::new(config, home.map(|h| h.join(".config")))
    }

    /// The definition launchd itself holds, from `launchctl print gui/<uid>/<label>` (its `path = …`
    /// line and its `environment = { KEY => VALUE }` block). `None`: launchd has no such job loaded.
    pub(crate) fn loaded_job_definition(success: bool, stdout: &str, stderr: &str) -> Option<ServiceDefinition> {
        if !success {
            let absent = stderr.contains("Could not find service") || stdout.contains("Could not find service");
            return (!absent).then_some(ServiceDefinition::Unknown);
        }
        let mut path = None;
        let mut config = None;
        let mut in_env = false;
        for line in stdout.lines().map(str::trim) {
            if in_env {
                if line == "}" {
                    in_env = false;
                } else if let Some((key, value)) = line.split_once(" => ") {
                    if key == super::SERVICE_CONFIG_ENV {
                        config = Some(value.to_string());
                    }
                }
            } else if line == "environment = {" {
                in_env = true;
            } else if path.is_none() {
                path = line.strip_prefix("path = ").map(PathBuf::from);
            }
        }
        Some(plist_definition(path.as_deref(), config))
    }

    /// Pool keys that own a service (see [`legacy_service_labels`]).
    const SERVICE_POOLS: [&str; 6] = ["claude", "codex", "agy", "grok", "cursor", "gateway"];

    /// One loaded launchd job, with its live process.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct LaunchctlEntry {
        pub(crate) pid: Option<u32>,
        pub(crate) label: String,
    }

    /// The job `label` as `launchctl print gui/<uid>/<label>` shows it: `None` when launchd has no
    /// such job loaded, an error when launchd did not say. Its live process is the `pid = …` line
    /// of the job itself; the blocks inside it (endpoints, event channels) have lines of their own.
    pub(crate) fn loaded_job_entry(
        label: &str,
        success: bool,
        stdout: &str,
        stderr: &str,
    ) -> anyhow::Result<Option<LaunchctlEntry>> {
        if !success {
            // No GUI session (`Could not find domain`): nothing is loaded in it either.
            if ["Could not find service", "Could not find domain"].iter().any(|m| stderr.contains(m) || stdout.contains(m)) {
                return Ok(None);
            }
            anyhow::bail!("launchctl print {label} failed: {}", stderr.trim());
        }
        let mut depth = 0u32;
        let mut pid = None;
        for line in stdout.lines().map(str::trim) {
            if line.ends_with(" {") {
                depth += 1;
            } else if line == "}" {
                depth = depth.saturating_sub(1);
            } else if let (1, None, Some(value)) = (depth, pid, line.strip_prefix("pid = ")) {
                pid = value.parse::<u32>().ok().filter(|&p| p > 0);
            }
        }
        Ok(Some(LaunchctlEntry { pid, label: label.to_string() }))
    }

    /// Every job label the actions on `pool` look at: `own` and the pool's legacy ones.
    pub(crate) fn job_labels(pool: &str, own: Option<&str>) -> Vec<String> {
        let mut labels = legacy_service_labels(pool);
        if let Some(own) = own.filter(|own| !labels.iter().any(|l| l == own)) {
            labels.push(own.to_string());
        }
        labels
    }

    pub(crate) fn find_entry<'a>(entries: &'a [LaunchctlEntry], label: &str) -> Option<&'a LaunchctlEntry> {
        entries.iter().find(|e| e.label == label)
    }

    /// Pool served by a service label: `com.teamproxy.claude`, `kr.selvi.teamproxy.claude`,
    /// `com.hyeongsu.teamclaude` → `claude`; `com.hyeongsu.teamcursor` → `cursor`.
    pub(crate) fn pool_for_service_label(label: &str) -> Option<&'static str> {
        let last = label.rsplit('.').next()?;
        SERVICE_POOLS.iter().copied().find(|pool| {
            *pool == last
                || legacy_service_labels(pool)
                    .iter()
                    .any(|legacy| legacy.rsplit('.').next() == Some(last))
        })
    }

    /// Legacy services for `pool` that are loaded in launchd or still have a plist (`plist_for`
    /// returns the plist path when it exists). `exclude` skips the label being managed itself.
    pub(crate) fn legacy_services_from(
        pool: &str,
        exclude: Option<&str>,
        entries: &[LaunchctlEntry],
        plist_for: impl Fn(&str) -> Option<PathBuf>,
    ) -> Vec<LegacyService> {
        legacy_service_labels(pool)
            .into_iter()
            .filter(|label| Some(label.as_str()) != exclude)
            .filter_map(|label| {
                let entry = find_entry(entries, &label);
                let path = plist_for(&label);
                if entry.is_none() && path.is_none() {
                    return None;
                }
                let pid = entry.and_then(|e| e.pid);
                Some(LegacyService {
                    label,
                    path,
                    loaded: entry.is_some(),
                    running: pid.is_some(),
                    pid,
                })
            })
            .collect()
    }

    /// Where a retired legacy plist is moved: outside `LaunchAgents` (launchd loads every file there
    /// at login, whatever its extension), named `<label>.plist.teamproxy-legacy-bak-<secs>[-n]`.
    pub(crate) fn legacy_backup_path(
        backup_dir: &Path,
        label: &str,
        unix_secs: u64,
        exists: impl Fn(&Path) -> bool,
    ) -> PathBuf {
        let base = format!("{label}.plist.teamproxy-legacy-bak-{unix_secs}");
        let mut candidate = backup_dir.join(&base);
        let mut n = 1u32;
        while exists(&candidate) {
            candidate = backup_dir.join(format!("{base}-{n}"));
            n += 1;
        }
        candidate
    }

    /// Status detail suffix naming running legacy services, e.g.
    /// `legacy LaunchAgent running: com.hyeongsu.teamclaude (pid 812)`.
    pub(crate) fn legacy_running_detail(legacy: &[LegacyService]) -> Option<String> {
        let running: Vec<String> = legacy
            .iter()
            .filter(|l| l.running)
            .map(|l| match l.pid {
                Some(pid) => format!("{} (pid {pid})", l.label),
                None => l.label.clone(),
            })
            .collect();
        (!running.is_empty()).then(|| format!("legacy LaunchAgent running: {}", running.join(", ")))
    }

    /// launchd's default `ExitTimeOut` (seconds between SIGTERM and SIGKILL when a job is stopped).
    pub(crate) const LAUNCHD_DEFAULT_EXIT_TIMEOUT_SECS: u64 = 20;

    /// `ExitTimeOut` from a plist; `0` means "wait forever" to launchd, which we never do, so it
    /// falls back to the default like a missing key.
    pub(crate) fn plist_exit_timeout_secs(plist: &str) -> Option<u64> {
        let key = plist.find("<key>ExitTimeOut</key>")?;
        let rest = &plist[key + "<key>ExitTimeOut</key>".len()..];
        let open = rest.find("<integer>")?;
        if !rest[..open].trim().is_empty() {
            return None;
        }
        let value = &rest[open + "<integer>".len()..];
        let close = value.find("</integer>")?;
        value[..close].trim().parse::<u64>().ok().filter(|&s| s > 0)
    }

    /// How long to wait for a booted-out job's process to exit: its own `ExitTimeOut`, else launchd's default.
    pub(crate) fn exit_wait(plist: Option<&str>) -> Duration {
        Duration::from_secs(
            plist
                .and_then(plist_exit_timeout_secs)
                .unwrap_or(LAUNCHD_DEFAULT_EXIT_TIMEOUT_SECS),
        )
    }

    /// One `launchctl`/file action. Plans are pure lists of these, so their order is unit-tested on
    /// every OS; `macos.rs` only executes them (`gui/<uid>` is filled in there).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum LaunchctlStep {
        /// Write the service plist (atomically), optionally enforcing a POSIX mode (e.g. `0o600`).
        WritePlist { path: PathBuf, contents: Vec<u8>, mode: Option<u32> },
        /// `launchctl bootout gui/<uid>/<label>` (a job launchd does not know counts as done).
        Bootout { label: String },
        /// `launchctl enable gui/<uid>/<label>` (clears a persisted `disable`).
        Enable { label: String },
        /// `launchctl bootstrap gui/<uid> <plist>`.
        Bootstrap { plist: PathBuf },
        /// `launchctl kickstart [-k] gui/<uid>/<label>`; `restart` kills a running instance first.
        Kickstart { label: String, restart: bool },
        /// Wait until `pid` has exited (port released), failing after `timeout`.
        WaitExit { label: String, pid: u32, timeout: Duration },
        /// Move a plist (retire to backup, or restore from it).
        MovePlist { label: String, from: PathBuf, to: PathBuf },
        /// Delete a plist (a missing file counts as done).
        RemovePlist { path: PathBuf },
    }

    use LaunchctlStep as S;

    /// `service_start`: a loaded job only needs `kickstart`; an unloaded (or disabled) one must be
    /// enabled and bootstrapped from its plist first, which must exist.
    pub(crate) fn plan_service_start(
        label: &str,
        loaded: bool,
        plist: &Path,
        plist_exists: bool,
    ) -> anyhow::Result<Vec<LaunchctlStep>> {
        let mut steps = Vec::new();
        if !loaded {
            if !plist_exists {
                anyhow::bail!("service {label} is not installed ({} missing)", plist.display());
            }
            steps.push(S::Enable { label: label.to_string() });
            steps.push(S::Bootstrap { plist: plist.to_path_buf() });
        }
        steps.push(S::Kickstart { label: label.to_string(), restart: false });
        Ok(steps)
    }

    /// A job's live process as launchd shows it, with how long to wait for it to exit
    /// after `bootout` (its plist `ExitTimeOut`, see [`exit_wait`]).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct RunningJob {
        pub(crate) pid: u32,
        pub(crate) exit_timeout: Duration,
    }

    /// `bootout label`, then — when the job had a live process — wait for that process to exit, so
    /// the port is really free before anything else binds it.
    fn bootout_and_wait(label: &str, running: Option<RunningJob>) -> Vec<LaunchctlStep> {
        let mut steps = vec![S::Bootout { label: label.to_string() }];
        if let Some(job) = running {
            steps.push(S::WaitExit {
                label: label.to_string(),
                pid: job.pid,
                timeout: job.exit_timeout,
            });
        }
        steps
    }

    /// `service_stop`: only a loaded job is booted out (stopping is idempotent); a running one is
    /// also waited for until its process has exited.
    pub(crate) fn plan_service_stop(
        label: &str,
        loaded: bool,
        running: Option<RunningJob>,
    ) -> Vec<LaunchctlStep> {
        if loaded {
            bootout_and_wait(label, running)
        } else {
            Vec::new()
        }
    }

    /// `service_uninstall`: boot out the job (and wait for its live process to exit before
    /// deleting the plist, so callers never observe a port still held after uninstall succeeds).
    pub(crate) fn plan_service_uninstall(
        label: &str,
        running: Option<RunningJob>,
        plist: &Path,
    ) -> Vec<LaunchctlStep> {
        let mut steps = bootout_and_wait(label, running);
        steps.push(S::RemovePlist { path: plist.to_path_buf() });
        steps
    }

    /// Retiring legacy agents (install only): boot out, wait for the process to exit within its
    /// `ExitTimeOut`, then move the plist to its backup. Every step carries its own undo, so a
    /// failure part-way reverts exactly the steps that already ran ([`RetirePlan::undo_after`]).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct RetirePlan {
        pub(crate) steps: Vec<LaunchctlStep>,
        /// `step_undo[i]` reverts `steps[i]` (empty when there is nothing to revert, e.g. `WaitExit`).
        pub(crate) step_undo: Vec<Vec<LaunchctlStep>>,
        /// The legacy services as they will be afterwards (`path` = backup location).
        pub(crate) retired: Vec<LegacyService>,
    }

    impl RetirePlan {
        /// Undo for the first `executed` steps (the ones that succeeded), last step first: a moved
        /// plist goes home before its job is bootstrapped from there again.
        pub(crate) fn undo_after(&self, executed: usize) -> Vec<LaunchctlStep> {
            self.step_undo[..executed.min(self.step_undo.len())]
                .iter()
                .rev()
                .flatten()
                .cloned()
                .collect()
        }
    }

    pub(crate) fn plan_retire_legacy(
        legacy: &[LegacyService],
        backup_dir: &Path,
        unix_secs: u64,
        exit_timeout: impl Fn(&LegacyService) -> Duration,
        exists: impl Fn(&Path) -> bool,
    ) -> RetirePlan {
        let mut plan = RetirePlan {
            steps: Vec::new(),
            step_undo: Vec::new(),
            retired: Vec::new(),
        };
        let mut push = |step: LaunchctlStep, undo: Vec<LaunchctlStep>| {
            plan.steps.push(step);
            plan.step_undo.push(undo);
        };
        let mut retired = Vec::new();
        for svc in legacy {
            let label = svc.label.clone();
            if svc.loaded {
                // A booted-out job comes back only from a plist on disk (its home path: the
                // `MovePlist` undo, which runs first, has put it back there).
                let undo = match &svc.path {
                    Some(plist) => vec![
                        S::Enable { label: label.clone() },
                        S::Bootstrap { plist: plist.clone() },
                    ],
                    None => Vec::new(),
                };
                push(S::Bootout { label: label.clone() }, undo);
            }
            if let Some(pid) = svc.pid {
                push(
                    S::WaitExit {
                        label: label.clone(),
                        pid,
                        timeout: exit_timeout(svc),
                    },
                    Vec::new(),
                );
            }
            let mut after = LegacyService {
                label: label.clone(),
                path: None,
                loaded: false,
                running: false,
                pid: None,
            };
            if let Some(plist) = &svc.path {
                let backup = legacy_backup_path(backup_dir, &label, unix_secs, &exists);
                push(
                    S::MovePlist {
                        label: label.clone(),
                        from: plist.clone(),
                        to: backup.clone(),
                    },
                    vec![S::MovePlist {
                        label: label.clone(),
                        from: backup.clone(),
                        to: plist.clone(),
                    }],
                );
                after.path = Some(backup);
            }
            retired.push(after);
        }
        plan.retired = retired;
        plan
    }

    /// `service_install`: retire same-pool legacy agents (a KeepAlive job fighting for the port would
    /// crash-loop on EADDRINUSE), write the plist, then bootout (and wait for the old process, when
    /// our job was running) → enable → bootstrap our own job.
    pub(crate) fn plan_service_install(
        retire: &RetirePlan,
        label: &str,
        plist: &Path,
        contents: String,
        running: Option<RunningJob>,
    ) -> Vec<LaunchctlStep> {
        let mut steps = retire.steps.clone();
        steps.push(S::WritePlist {
            path: plist.to_path_buf(),
            contents: contents.into_bytes(),
            mode: None,
        });
        steps.extend(bootout_and_wait(label, running));
        steps.push(S::Enable { label: label.to_string() });
        steps.push(S::Bootstrap { plist: plist.to_path_buf() });
        steps
    }

    /// Snapshot of an already-installed canonical LaunchAgent taken before `service_install`
    /// mutates it, so a failed reinstall can restore the original plist, file mode, and load state.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct ExistingServiceSnapshot {
        pub(crate) plist_bytes: Vec<u8>,
        pub(crate) mode: Option<u32>,
        pub(crate) was_loaded: bool,
        pub(crate) was_running: bool,
    }

    /// Rollback when our own job failed to install:
    /// - Boot out any half-installed state (and wait for its process if one is still alive so the
    ///   port is free before anything else binds it).
    /// - When a previous canonical plist existed, restore its original bytes and mode atomically;
    ///   re-bootstrap it only if it was loaded before install, and kickstart it only if it was
    ///   actually running (so a service the user stopped via `bootout` stays stopped).
    /// - Otherwise (fresh install), remove our half-installed plist so it cannot load at the next
    ///   login or fight a restored legacy agent for the port.
    /// - Finally, undo every retired legacy-agent step (if any).
    pub(crate) fn plan_install_rollback(
        retire: &RetirePlan,
        label: &str,
        plist: &Path,
        previous: Option<&ExistingServiceSnapshot>,
        running: Option<RunningJob>,
    ) -> Vec<LaunchctlStep> {
        let mut steps = bootout_and_wait(label, running);
        match previous {
            Some(prev) => {
                steps.push(S::WritePlist {
                    path: plist.to_path_buf(),
                    contents: prev.plist_bytes.clone(),
                    mode: prev.mode,
                });
                if prev.was_loaded {
                    steps.push(S::Bootstrap { plist: plist.to_path_buf() });
                    if prev.was_running {
                        steps.push(S::Kickstart {
                            label: label.to_string(),
                            restart: false,
                        });
                    }
                }
            }
            None => {
                steps.push(S::RemovePlist { path: plist.to_path_buf() });
            }
        }
        steps.extend(retire.undo_after(retire.steps.len()));
        steps
    }

    /// The answer of an undo that ran a whole [`plan_install_rollback`]: `own` is the service's label
    /// when it had an earlier registration, `failures` the steps that failed. A legacy agent that
    /// was loaded without a plist has nothing to come back from; a backup that still `exists` never
    /// went home.
    pub(crate) fn install_undo_outcome(
        own: Option<&str>,
        retire: &RetirePlan,
        mut failures: Vec<String>,
        exists: impl Fn(&Path) -> bool,
    ) -> anyhow::Result<Vec<String>> {
        let mut replaced: Vec<String> = own.map(str::to_string).into_iter().collect();
        let mut moved_away = Vec::new();
        for agent in &retire.retired {
            replaced.push(agent.label.clone());
            match &agent.path {
                Some(backup) if exists(backup) => moved_away.push((agent.label.clone(), backup.clone())),
                Some(_) => {}
                None => failures.push(format!("{}: 정의 파일(plist)이 없어 다시 등록할 수 없습니다", agent.label)),
            }
        }
        super::undo_outcome(replaced, failures, moved_away)
    }

    /// Stopping a pool (`stop`/`restart` without a teamproxy service): boot out loaded legacy agents
    /// for this login session only and wait for their processes; their plists stay, so they come
    /// back at the next login.
    pub(crate) fn plan_stop_legacy(
        legacy: &[LegacyService],
        exit_timeout: impl Fn(&LegacyService) -> Duration,
    ) -> Vec<LaunchctlStep> {
        let mut steps = Vec::new();
        for svc in legacy.iter().filter(|s| s.loaded) {
            steps.push(S::Bootout { label: svc.label.clone() });
            if let Some(pid) = svc.pid {
                steps.push(S::WaitExit {
                    label: svc.label.clone(),
                    pid,
                    timeout: exit_timeout(svc),
                });
            }
        }
        steps
    }

    /// Restarting a pool served by legacy agents: they all bind the same port, so exactly one is
    /// restarted — the running one, else a loaded one, else the first with a plist on disk (e.g.
    /// stopped earlier this session). Every other loaded agent is only booted out (and waited for),
    /// before the chosen one restarts, so it cannot hold the port. A loaded agent is
    /// `kickstart -k`ed; an unloaded one is bootstrapped from its plist and kickstarted — never
    /// `enable`d, so an agent the user disabled stays disabled.
    pub(crate) fn plan_restart_legacy(
        legacy: &[LegacyService],
        exit_timeout: impl Fn(&LegacyService) -> Duration,
    ) -> Vec<LaunchctlStep> {
        let chosen = legacy
            .iter()
            .position(|s| s.running)
            .or_else(|| legacy.iter().position(|s| s.loaded))
            .or_else(|| legacy.iter().position(|s| s.path.is_some()));
        let Some(chosen) = chosen else {
            return Vec::new();
        };
        let mut steps = Vec::new();
        for (i, svc) in legacy.iter().enumerate() {
            if i != chosen && svc.loaded {
                let running = svc.pid.map(|pid| RunningJob {
                    pid,
                    exit_timeout: exit_timeout(svc),
                });
                steps.extend(bootout_and_wait(&svc.label, running));
            }
        }
        let svc = &legacy[chosen];
        let label = svc.label.clone();
        if svc.loaded {
            steps.push(S::Kickstart { label, restart: true });
        } else if let Some(plist) = &svc.path {
            steps.push(S::Bootstrap { plist: plist.clone() });
            steps.push(S::Kickstart { label, restart: false });
        }
        steps
    }

    /// Labels a plan really (re)starts — `kickstart`ed, after a `bootstrap` when unloaded — in
    /// order and without repeats. Agents the plan only boots out (and waits for) are not in it.
    pub(crate) fn restarted_labels(steps: &[LaunchctlStep]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for step in steps {
            if let S::Kickstart { label, .. } = step {
                if !out.contains(label) {
                    out.push(label.clone());
                }
            }
        }
        out
    }

    /// The label a step is about; a step that only names a plist is about the one it is called after.
    pub(crate) fn step_label(step: &LaunchctlStep) -> String {
        match step {
            S::Bootout { label }
            | S::Enable { label }
            | S::Kickstart { label, .. }
            | S::WaitExit { label, .. }
            | S::MovePlist { label, .. } => label.clone(),
            S::WritePlist { path, .. } | S::Bootstrap { plist: path } | S::RemovePlist { path } => {
                path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
            }
        }
    }

    /// Labels a plan acts on, in order and without repeats.
    pub(crate) fn step_labels(steps: &[LaunchctlStep]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for step in steps {
            let label = match step {
                S::Bootout { label }
                | S::Enable { label }
                | S::Kickstart { label, .. }
                | S::WaitExit { label, .. }
                | S::MovePlist { label, .. } => label,
                S::WritePlist { .. } | S::Bootstrap { .. } | S::RemovePlist { .. } => continue,
            };
            if !out.contains(label) {
                out.push(label.clone());
            }
        }
        out
    }
}

/// Where the Unix single-instance activation socket lives, and what its parent directory is.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SocketParent {
    /// `$XDG_RUNTIME_DIR`: already private to the user (checked by the caller before planning).
    Runtime,
    /// A private (0700) directory under the lock's own directory, created with its parents.
    Private(PathBuf),
    /// A per-user 0700 directory created directly under the shared temp dir; because others can
    /// create names there, it must be verified (real directory, ours, 0700) before use.
    SharedTemp(PathBuf),
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SocketPlacement {
    pub(crate) socket: PathBuf,
    pub(crate) parent: SocketParent,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Place the single-instance socket of `app_name` for the lock directory `dir` — never directly
/// in the shared temp dir, where another user could pre-create or race the name. In order:
/// `$XDG_RUNTIME_DIR` (when the caller found it private), a private `teamproxy-run` directory
/// next to the lock, or — when that path exceeds `max_len` (the `sun_path` limit) — a short
/// per-user 0700 directory `tp-<hash>` under `temp_dir`. Socket names in shared parents carry a
/// hash of `dir`, so two lock directories never share a socket. `None` when even the short
/// path is too long.
#[allow(dead_code)]
pub(crate) fn plan_single_instance_socket(
    dir: &Path,
    app_name: &str,
    runtime_dir: Option<&Path>,
    temp_dir: &Path,
    max_len: usize,
) -> Option<SocketPlacement> {
    let h = fnv1a_64(dir.to_string_lossy().as_bytes());
    let fits = |p: &Path| p.as_os_str().len() <= max_len;
    if let Some(runtime) = runtime_dir {
        let socket = runtime.join(format!("{app_name}-{h:016x}.sock"));
        if fits(&socket) {
            return Some(SocketPlacement { socket, parent: SocketParent::Runtime });
        }
    }
    let private = dir.join("teamproxy-run");
    let socket = private.join(format!("{app_name}.sock"));
    if fits(&socket) {
        return Some(SocketPlacement { socket, parent: SocketParent::Private(private) });
    }
    let shared = temp_dir.join(format!("tp-{h:016x}"));
    let socket = shared.join(format!("{app_name}.sock"));
    fits(&socket).then_some(SocketPlacement { socket, parent: SocketParent::SharedTemp(shared) })
}

/// Unique temp file name next to `path` for an atomic write. The per-process sequence keeps two
/// writers in the same process from ever choosing the same name, even within one clock tick.
pub(crate) fn atomic_temp_path(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    path.with_file_name(format!(".{file_name}.tmp-{}-{stamp}-{seq}", std::process::id()))
}

/// `true` when both paths name the same file: same absolute spelling, or same canonical target.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(x), Ok(y)) = (std::path::absolute(a), std::path::absolute(b)) {
        if x == y {
            return true;
        }
    }
    matches!(
        (std::fs::canonicalize(a), std::fs::canonicalize(b)),
        (Ok(x), Ok(y)) if x == y
    )
}

/// What already sits at a multicall link path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExistingLink {
    /// Nothing there yet.
    Absent,
    /// Something unrelated (an old link, a stale shim); safe to replace.
    Replace,
    /// The link path already is, or resolves to, the target binary: it must be left untouched
    /// (removing it would delete the target or break the chain the target is reached through).
    AlreadyTarget,
}

/// `true` when `name` looks like a TeamProxy executable or multicall alias name
/// (e.g. `teamproxy`, `teamproxy.exe`, `real-teamproxy`, `old-teamproxy`, `teamclaude`, …).
pub(crate) fn is_teamproxy_binary_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .unwrap_or(&lower);
    matches!(
        stem,
        "teamproxy"
            | "teamclaude"
            | "teamcodex"
            | "teamagy"
            | "teamgrok"
            | "teambuild"
            | "teamcursor"
            | "teamgateway"
    ) || stem.starts_with("teamproxy-")
        || stem.starts_with("teamproxy_")
        || stem.ends_with("-teamproxy")
        || stem.ends_with("_teamproxy")
}

/// `true` when the symlink at `link_path` targets a TeamProxy binary or alias (checked via
/// `read_link` first so dangling TeamProxy links still count, then via `canonicalize` for
/// symlink chains).
pub(crate) fn symlink_targets_teamproxy(link_path: &Path) -> bool {
    let Ok(raw_target) = std::fs::read_link(link_path) else {
        return false;
    };
    let name_matches = |p: &Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_teamproxy_binary_name)
    };
    if name_matches(&raw_target) {
        return true;
    }
    std::fs::canonicalize(link_path).is_ok_and(|resolved| name_matches(&resolved))
}

/// Check a multicall link before touching it, so installing can never delete the target binary
/// (alias path == target, e.g. `teamclaude install` run through `~/.local/bin/teamclaude`), create
/// a self/cyclic symlink (target resolving through the link), or overwrite a foreign symlink owned
/// by another program. A missing target is an error.
pub(crate) fn plan_multicall_link(target_bin: &Path, link_path: &Path) -> Result<ExistingLink> {
    if std::fs::metadata(target_bin).is_err() {
        anyhow::bail!("link target does not exist: {}", target_bin.display());
    }
    if same_file(target_bin, link_path) {
        return Ok(ExistingLink::AlreadyTarget);
    }
    let Ok(meta) = link_path.symlink_metadata() else {
        return Ok(ExistingLink::Absent);
    };
    if meta.file_type().is_symlink() && !symlink_targets_teamproxy(link_path) {
        anyhow::bail!("refusing to overwrite foreign symlink at {}", link_path.display());
    }
    Ok(ExistingLink::Replace)
}

/// Only `http://` / `https://` URLs without whitespace, quotes or control characters may be handed to
/// the OS opener, so a crafted string can never run a local file/app or break out of an argument.
pub(crate) fn validate_browser_url(url: &str) -> Result<()> {
    let lower = url.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"));
    match rest {
        Some(host) if !host.is_empty() => {}
        _ => anyhow::bail!("refusing to open non-http(s) URL: {url:?}"),
    }
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '"')
    {
        anyhow::bail!("refusing to open URL with whitespace, quote or control characters: {url:?}");
    }
    Ok(())
}

/// Recorded process identity used to verify a process before signalling it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_token: Option<String>,
    pub command_contains: Option<String>,
}

/// What a file on disk is right now: `(dev, ino)` on Unix (a rename-swapped binary gets a new
/// inode), plus length and modification time everywhere (an in-place copy changes those).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileFingerprint {
    pub dev_ino: Option<(u64, u64)>,
    pub len: u64,
    pub modified_ns: Option<u128>,
}

/// [`FileFingerprint`] of `path` (following links), or `None` when it cannot be read.
pub fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileFingerprint {
        dev_ino: imp::file_dev_ino(&meta),
        len: meta.len(),
        modified_ns: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos()),
    })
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
    service_install_with_undo(config).map(|(status, _)| status)
}

/// [`service_install`], keeping what it replaced for a caller that finds out later that the
/// service does not work.
pub fn service_install_with_undo(config: &ServiceConfig) -> Result<(ServiceStatus, ServiceInstallUndo)> {
    imp::service_install(config).map(|(status, undo)| (status, ServiceInstallUndo(undo)))
}

/// The registrations a finished [`service_install_with_undo`] replaced: the service's own earlier
/// one and, on macOS, the legacy agents it moved away.
#[derive(Debug)]
pub struct ServiceInstallUndo(imp::InstallUndo);

impl ServiceInstallUndo {
    /// Stop and remove what was installed and put back what was there before, running again where it
    /// ran. The labels put back (none where the install was the first), or what could not be put
    /// back and where its definition lies now.
    pub fn undo(self) -> Result<Vec<String>> {
        self.0.undo()
    }
}

/// The answer of an undo over the registrations it had to put back (`replaced`): their labels,
/// or an error naming every step that failed and the definitions still `moved_away`.
fn undo_outcome(
    replaced: Vec<String>,
    failures: Vec<String>,
    moved_away: Vec<(String, PathBuf)>,
) -> Result<Vec<String>> {
    if failures.is_empty() {
        return Ok(replaced);
    }
    let backups: Vec<String> =
        moved_away.iter().map(|(label, path)| format!("{label} → {}", path.display())).collect();
    let backups = if backups.is_empty() { String::new() } else { format!(" (백업: {})", backups.join(", ")) };
    Err(anyhow::anyhow!("{}{backups}", failures.join("; ")))
}

/// Stop, disable, and remove an OS-managed user service for a pool.
pub fn service_uninstall(label: &str) -> Result<()> {
    imp::service_uninstall(label)
}

/// Environment variable carrying the pool config path in a service definition.
const SERVICE_CONFIG_ENV: &str = "TEAMCLAUDE_CONFIG";

/// Which pool config the service definition of a label runs.
///
/// Labels are per OS user, not per `HOME`: a process with another `HOME` (a test, a sandbox) still
/// reaches the user's real services. So the definition the service manager holds is asked first
/// (`launchctl print`, `systemctl --user show`, the scheduled task's action); this `HOME`'s own
/// definition file counts only while the manager has none loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceDefinition {
    /// The manager has none loaded and this `HOME` has no definition file.
    Absent,
    /// It names this config (`TEAMCLAUDE_CONFIG`).
    Config(PathBuf),
    /// It names none: the server opens its pool's default config in this directory.
    DefaultsIn(PathBuf),
    /// The manager did not answer, or what it runs cannot be told.
    Unknown,
}

impl ServiceDefinition {
    fn new(config: Option<String>, default_config_dir: Option<PathBuf>) -> Self {
        match (config.filter(|c| !c.is_empty()), default_config_dir) {
            (Some(config), _) => Self::Config(PathBuf::from(config)),
            (None, Some(dir)) => Self::DefaultsIn(dir),
            (None, None) => Self::Unknown,
        }
    }
}

/// The [`ServiceDefinition`] of `label`. Reads only.
pub fn service_definition(label: &str) -> ServiceDefinition {
    imp::service_definition(label)
}

/// Query status of an OS-managed user service.
pub fn service_status(label: &str) -> Result<ServiceStatus> {
    imp::service_status(label)
}

/// The install view can report a failed query. Control paths need every known ownership flag.
pub fn service_status_for_display(label: &str) -> Result<ServiceStatus> {
    imp::service_status_for_display(label)
}

/// Start an installed OS-managed user service.
pub fn service_start(label: &str) -> Result<()> {
    imp::service_start(label)
}

/// Stop an installed OS-managed user service.
pub fn service_stop(label: &str) -> Result<()> {
    imp::service_stop(label)
}

/// Restart an installed OS-managed user service. Windows also brings its `{label}-server.cmd` to
/// the supervised loop rendered from `config` when the existing one is an older or broken wrapper.
pub fn service_restart(config: &ServiceConfig) -> Result<()> {
    imp::service_restart(config)
}

/// Why the installed service definition of `label` cannot start the server (Windows: its
/// `{label}-server.cmd` runs a program that is not a file). Always `None` on macOS and Linux.
pub fn service_definition_problem(label: &str) -> Option<String> {
    imp::service_definition_problem(label)
}

/// When the current server process lacks an explicit supervisor environment variable (such as an
/// already-installed Windows Scheduled Task still running an older one-shot `{label}-server.cmd`),
/// return `Some(label)` if this process is running inside `pool`'s active OS scheduled service.
/// Always `None` on macOS and Linux, where `launchd` and `systemd` expose environment markers.
pub fn detect_current_scheduled_service(pool: &str) -> Option<String> {
    imp::detect_current_scheduled_service(pool)
}

/// Hand over a drained server running under an older one-shot OS scheduled service wrapper to the
/// swapped binary: rewrites the wrapper to the supervised-loop layout and restarts the OS service
/// from a detached helper process so the drained server can exit cleanly.
pub fn hand_over_service_restart(fallback: &ServiceConfig) -> Result<()> {
    imp::hand_over_service_restart(fallback)
}

/// Read a secret from the OS keychain / secret store (macOS Keychain, Linux secret-tool/file, Windows secret file).
pub fn read_keychain_secret(service: &str, account: &str) -> Result<Option<String>> {
    imp::read_keychain_secret(service, account)
}

/// Open an `http(s)://` URL in the user's default browser (non-blocking, best-effort).
/// Any other scheme, or a URL with whitespace/quote/control characters, is refused.
pub fn open_browser(url: &str) -> Result<()> {
    validate_browser_url(url)?;
    imp::open_browser(url)
}

/// Show a desktop notification; `title` and `body` may hold any text. Waits for the OS helper
/// program (at most `notify::LIMIT`), so call it off the UI thread. `Ok` means the OS took it: a
/// focus mode or a notification setting may still hide it.
pub fn show_notification(title: &str, body: &str) -> Result<()> {
    imp::show_notification(title, body)
}

/// Check whether a process with the given PID is currently alive.
pub fn is_process_alive(pid: u32) -> bool {
    imp::is_process_alive(pid)
}

/// Return a stable process start token (`utc:<ps lstart in UTC>` on macOS,
/// `linux:<boot_id>:<starttime>` on Linux, creation time in UTC on Windows).
/// Compare a recorded one with [`process_started_as`], never as text: older builds recorded
/// other forms.
pub fn process_start_token(pid: u32) -> Option<String> {
    imp::process_start_token(pid)
}

/// The start token builds up to 2.0.45 read for `pid`, where it differs from
/// [`process_start_token`] (macOS: `ps lstart` in the Mac's own time zone), for a record they
/// compare as text; `None` on Linux and Windows.
pub fn process_start_token_for_old_builds(pid: u32) -> Option<String> {
    imp::process_start_token_for_old_builds(pid)
}

/// Whether the process that has `pid` now is the one whose start token was `recorded` (by this
/// or an older build). `None` when that cannot be told: no such process, its start cannot be
/// read, or an old macOS record that only another time zone could explain.
pub fn process_started_as(pid: u32, recorded: &str) -> Option<bool> {
    imp::process_start_token_for(pid, recorded).map(|live| live == recorded)
}

/// Which clock `ps -o lstart=` shows a macOS process start in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum LstartZone {
    Utc,
    /// The zone set for the Mac, whatever this process's `TZ` says.
    System,
    /// This process's own `TZ`.
    Inherited,
}

/// Live macOS start token to compare with `recorded`: `utc:<start in UTC>`, which no time zone
/// changes. Builds up to 2.0.45 recorded the bare local time: such a record is compared in the
/// Mac's zone and in this process's own. The same start seen from a third zone (the Mac has
/// travelled since) gives `None` — unproven, not another process.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn mac_start_token_for(
    recorded: &str,
    lstart: impl Fn(LstartZone) -> Option<String>,
) -> Option<String> {
    let utc = lstart(LstartZone::Utc)?;
    if !recorded.starts_with("utc:") {
        for zone in [LstartZone::System, LstartZone::Inherited] {
            if lstart(zone).is_some_and(|local| local == recorded) {
                return Some(recorded.to_string());
            }
        }
        // Zone offsets are whole quarter hours: they never change the rest of the clock time.
        let within_quarter = |lstart: &str| {
            let mut clock = lstart.split_whitespace().nth(3)?.split(':').skip(1);
            let minute: u32 = clock.next()?.parse().ok()?;
            Some((minute % 15, clock.next()?.parse::<u32>().ok()?))
        };
        if within_quarter(recorded).is_some_and(|r| within_quarter(&utc) == Some(r)) {
            return None;
        }
    }
    Some(format!("utc:{utc}"))
}

/// Read selected environment variables of a running same-user process (`ps eww` on macOS,
/// `/proc/<pid>/environ` on Linux, empty on Windows). Used only as a read-only fallback for
/// older server binaries whose `.server.json` predates the `supervision` field.
pub fn process_env_values(pid: u32, keys: &[&str]) -> Vec<(String, String)> {
    if pid == 0 || keys.is_empty() {
        return Vec::new();
    }
    imp::process_env_values(pid, keys)
}

/// `true` when `child_pid` has `ancestor_pid` as a strict ancestor in the OS process tree
/// (`ppid` walk on macOS/Linux, `false` on Windows).
pub fn process_is_descendant_of(child_pid: u32, ancestor_pid: u32) -> bool {
    if child_pid == 0 || ancestor_pid == 0 || child_pid == ancestor_pid {
        return false;
    }
    imp::process_is_descendant_of(child_pid, ancestor_pid)
}

/// Whether process `pid` runs under the OS service `label` — asked where the service manager reports
/// no service pid: a Windows task's wrapper and script loop outlive the task itself, so its state
/// says nothing about the server they keep up. `None` when that cannot be told (always on
/// macOS/Linux, whose [`ServiceStatus::pid`] answers it).
pub fn service_runs_process(label: &str, pid: u32) -> Option<bool> {
    imp::service_runs_process(label, pid)
}

/// Parse `KEY=VALUE` pairs matching `keys` from macOS `ps eww -o command=` output.
/// Because environment entries follow argv, later matches overwrite earlier ones.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_ps_eww_env_values(output: &str, keys: &[&str]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for token in output.split_ascii_whitespace() {
        if let Some((k, v)) = token.split_once('=') {
            if keys.contains(&k) {
                if let Some(slot) = out.iter_mut().find(|(ek, _)| ek == k) {
                    slot.1 = v.to_string();
                } else {
                    out.push((k.to_string(), v.to_string()));
                }
            }
        }
    }
    out
}

/// Parse NUL-separated `KEY=VALUE` pairs matching `keys` from Linux `/proc/<pid>/environ`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_proc_environ_values(bytes: &[u8], keys: &[&str]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for entry in bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(entry);
        if let Some((k, v)) = text.split_once('=') {
            if keys.contains(&k) {
                if let Some(slot) = out.iter_mut().find(|(ek, _)| ek == k) {
                    slot.1 = v.to_string();
                } else {
                    out.push((k.to_string(), v.to_string()));
                }
            }
        }
    }
    out
}

/// Walk `ppid` hops (bounded at 32, stopping at init/0/cycle) to test strict ancestry.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn walk_descendant(
    child_pid: u32,
    ancestor_pid: u32,
    mut get_ppid: impl FnMut(u32) -> Option<u32>,
) -> bool {
    if child_pid == 0 || ancestor_pid == 0 || child_pid == ancestor_pid {
        return false;
    }
    let mut cur = child_pid;
    for _ in 0..32 {
        let Some(ppid) = get_ppid(cur) else {
            return false;
        };
        if ppid == ancestor_pid {
            return true;
        }
        if ppid <= 1 || ppid == cur {
            return false;
        }
        cur = ppid;
    }
    false
}

/// `true` when `expected.pid` is alive and matches `expected` (start token, command line substring)
/// under the same rule [`terminate_verified_process_with_grace`] applies — without signalling the process.
pub fn process_identity_matches(expected: &ProcessIdentity) -> bool {
    is_process_alive(expected.pid) && imp::verify_process_identity(expected).is_ok()
}

/// Outcome of checking a live process's identity: distinguishes a confirmed mismatch (the PID now
/// belongs to another process, so our target already exited) from an unreadable lookup (cannot
/// prove the target exited; must not report success).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProcessIdentityCheck {
    Matched,
    Mismatched(String),
    Unreadable(String),
}

impl ProcessIdentityCheck {
    pub(crate) fn into_result(self) -> Result<()> {
        match self {
            Self::Matched => Ok(()),
            Self::Mismatched(msg) | Self::Unreadable(msg) => Err(anyhow::anyhow!("{msg}")),
        }
    }
}

/// The one identity rule for every OS: a recorded start token must equal the live one, and a
/// recorded command substring must appear in the live command line. The OS supplies how to read
/// both (lazily: a check that is not requested never queries the OS).
pub(crate) fn check_process_identity_outcome(
    expected: &ProcessIdentity,
    start_token: impl FnOnce() -> Option<String>,
    command_line: impl FnOnce() -> Option<String>,
) -> ProcessIdentityCheck {
    if let Some(ref want_token) = expected.start_token {
        let Some(actual) = start_token() else {
            return ProcessIdentityCheck::Unreadable(format!(
                "refused to signal pid {}: could not read start token (expected {:?})",
                expected.pid, want_token
            ));
        };
        if actual.as_str() != want_token.as_str() {
            return ProcessIdentityCheck::Mismatched(format!(
                "refused to signal pid {}: start token mismatch (expected {:?}, actual {:?})",
                expected.pid,
                want_token,
                Some(actual)
            ));
        }
    }
    if let Some(ref needle) = expected.command_contains {
        let Some(actual) = command_line() else {
            return ProcessIdentityCheck::Unreadable(format!(
                "refused to signal pid {}: could not read command line (expected {:?})",
                expected.pid, needle
            ));
        };
        if !actual.contains(needle.as_str()) {
            return ProcessIdentityCheck::Mismatched(format!(
                "refused to signal pid {}: command does not contain {:?}",
                expected.pid, needle
            ));
        }
    }
    ProcessIdentityCheck::Matched
}

/// Restart interval the current OS's installed service supervisor enforces between exit and
/// respawn (macOS launchd `ThrottleInterval` = 10s, Linux systemd `RestartSec` = 3s, Windows
/// Task Scheduler `RestartOnFailure` `PT1M` = 60s).
pub const SUPERVISOR_RESTART_INTERVAL: std::time::Duration = imp::SUPERVISOR_RESTART_INTERVAL;

/// Verify that `pid` matches `expected` identity and terminate it gracefully, waiting up to
/// `grace` after SIGTERM before escalating to SIGKILL (Windows has no graceful signal: the
/// process tree is killed at once). Returns as soon as the process is gone; `Ok(false)` when it
/// already was.
pub fn terminate_verified_process_with_grace(
    expected: &ProcessIdentity,
    grace: std::time::Duration,
) -> Result<bool> {
    imp::terminate_verified_process_with_grace(expected, grace)
}

/// Send SIGHUP to a live process on Unix (returns Ok(false) on Windows where SIGHUP does not exist).
pub fn send_sighup(pid: u32) -> Result<bool> {
    imp::send_sighup(pid)
}

/// Isolate a child process in its own process group / session (Unix `setsid`, Windows
/// `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW`) so [`kill_process_tree`] can terminate
/// both the child and any grandchildren it spawned on timeout or cancellation.
pub fn configure_isolated_process_group(cmd: &mut std::process::Command) {
    imp::configure_isolated_process_group(cmd);
}

/// Force-terminate a process and every descendant spawned inside its isolated process group/tree
/// (Unix `kill(-pgid, SIGKILL)`, Windows `taskkill /PID <pid> /T /F`).
pub fn kill_process_tree(pid: u32) {
    imp::kill_process_tree(pid);
}

/// Force-terminate everything one task started and return how many of its processes still run
/// (0 = all gone; a process list that cannot be read counts as one). The task's processes are
///
/// - `root_pid`, started with [`configure_isolated_process_group`], and its process group;
/// - all its descendants, also in a session or group of their own;
/// - every process of this user whose environment variable `marker.0` was exactly `marker.1` when it
///   started — a value only this task has, which finds what a parent left behind when it ended —
///   with its descendants and group. An empty name or value finds nothing.
///
/// This process, what it runs under and its own group are never touched. The caller makes sure that
/// `root_pid` is still the process it started ([`process_started_as`]) and passes `None` otherwise.
/// Blocks for up to about 3 seconds: call it off the async threads. On Windows only the process tree
/// of `root_pid` is ended, and only that process is counted.
pub fn kill_task_processes(root_pid: Option<u32>, marker: (&str, &str)) -> usize {
    imp::kill_task_processes(root_pid, marker)
}

/// The file an atomic write to `path` must replace: `path` itself, or the file a symlink there
/// leads to, so a config linked into a dotfiles folder stays linked and its original is the one
/// updated. A link that leads nowhere (broken, circular) is an error.
pub(crate) fn atomic_write_target(path: &Path) -> Result<PathBuf> {
    if !path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return Ok(path.to_path_buf());
    }
    let real = anyhow::Context::with_context(std::fs::canonicalize(path), || {
        format!("{} is a link to a file that cannot be found", path.display())
    })?;
    Ok(strip_windows_verbatim(&real))
}

/// Write file atomically via temp file + fsync + rename (with Windows antivirus/indexer retry and Unix 0600 permissions).
/// A symlink at `path` is kept: the file it leads to is replaced ([`atomic_write_target`]).
pub fn write_atomic_file(path: &Path, content: &[u8], secret_mode: bool) -> Result<()> {
    imp::write_atomic_file(path, content, secret_mode)
}

/// Unix permission bits (`mode & 0o777`) of `path`, or `None` on platforms without POSIX modes.
pub fn file_mode_bits(path: &Path) -> Option<u32> {
    imp::file_mode_bits(path)
}

/// Create `path` and its missing parents as private directories (Unix: mode 0700 for the ones
/// created, and `path` itself is set to 0700 even when it already existed; Windows: plain create —
/// the profile ACLs already keep it to the user).
pub fn create_private_dir_all(path: &Path) -> Result<()> {
    imp::create_private_dir_all(path)
}

/// Removes a throwaway directory (e.g. a temporary `CODEX_HOME` holding fresh tokens) on every way
/// out of its scope — an early `?`, a JoinError, task cancellation or a panic. The one guard the
/// CLI and GUI login flows share for [`create_unique_private_dir`] workspaces.
pub struct TempDirGuard(pub PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Create one fresh private directory `parent/<prefix><32 hex>` for a short-lived secret
/// workspace (e.g. a temporary `CODEX_HOME`): `parent` is created privately first, the leaf name
/// carries 128 random bits, and the leaf is created non-recursively (an existing path is never
/// reused) with mode 0700 on Unix. Retries a few names on the (practically impossible) collision.
pub fn create_unique_private_dir(parent: &Path, prefix: &str) -> Result<PathBuf> {
    use rand::RngCore;
    create_private_dir_all(parent)?;
    let mut last_err = None;
    for _ in 0..8 {
        let mut bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut bytes);
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let path = parent.join(format!("{prefix}{hex}"));
        match imp::create_private_dir_exclusive(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last_err = Some(e),
            Err(e) => return Err(anyhow::Error::new(e).context(format!("create {}", path.display()))),
        }
    }
    Err(anyhow::anyhow!(
        "could not create a unique private directory under {}: {}",
        parent.display(),
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// The private scratch root for short-lived secret workspaces: `default_config_dir()/teamproxy/tmp`
/// — teamproxy's own directory, never the shared system temp dir nor a generic `~/.config/tmp`
/// another app may own (its permissions are tightened to 0700). Callers pass it to
/// [`create_unique_private_dir`].
pub fn private_temp_root() -> PathBuf {
    default_config_dir().join("teamproxy").join("tmp")
}

/// Value from `cache`, else from `lookup` — cached only when the lookup succeeded, so a
/// transient failure is retried next time instead of being remembered for the whole process.
#[allow(dead_code)]
pub(crate) fn cached_on_success<T: Clone>(
    cache: &std::sync::Mutex<Option<T>>,
    lookup: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let mut slot = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(value) = slot.as_ref() {
        return Some(value.clone());
    }
    let value = lookup()?;
    *slot = Some(value.clone());
    Some(value)
}

/// Prepare an OS service's log file before the service is registered: the service manager
/// (systemd `append:`, launchd `StandardOutPath`) would otherwise create it with its default
/// umask (0644) and the directory 0755, while daemon logs may carry account e-mails. Uses the
/// single rule of [`open_private_log_file`] (directory 0700, file 0600, an old 0644 file
/// corrected in place, contents kept).
#[allow(dead_code)]
pub(crate) fn prepare_service_log(config: &ServiceConfig) -> Result<()> {
    open_private_log_file(&config.log_path).map(drop)
}

/// Whether `path` is readable/writable by its owner only. Unix: `Some(mode & 0o077 == 0)`;
/// `None` when the file cannot be inspected or on Windows (ACLs, not mode bits — the profile
/// directory already keeps it to the user).
pub fn file_is_private(path: &Path) -> Option<bool> {
    imp::file_is_private(path)
}

/// Open a daemon/server log file for appending, privately: the parent directory is created as a
/// private directory (Unix 0700), the file is created with mode 0600 and an existing file is
/// corrected to 0600 (logs may carry account e-mails). Windows: plain create/append — the
/// profile ACLs already keep it to the user.
pub fn open_private_log_file(path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            create_private_dir_all(parent)?;
        }
    }
    imp::open_private_log_file(path)
}

/// Create a multicall link or launcher shim for `alias_name` pointing to `target_bin` inside `bin_dir`.
/// `target_bin` must exist. Refuses to replace the target binary itself or to create a self/cyclic
/// link; an existing symlink that already resolves to `target_bin` is left as it is.
pub fn create_multicall_link(target_bin: &Path, bin_dir: &Path, alias_name: &str) -> Result<PathBuf> {
    imp::create_multicall_link(target_bin, bin_dir, alias_name)
}

/// Remove a previously created multicall link or shim if present.
pub fn remove_multicall_link(bin_dir: &Path, alias_name: &str) -> Result<bool> {
    imp::remove_multicall_link(bin_dir, alias_name)
}

/// The generic multicall command name `install` links next to the pool aliases.
pub const SELF_LINK_NAME: &str = "teamproxy";

/// What installing does with the `teamproxy` command in a bin directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfLinkPlan {
    /// Nothing there, or an old link/shim: (re)create it for the running binary.
    Create,
    /// The running binary already is the `teamproxy` command there (installed straight into the
    /// bin directory): leave it.
    AlreadyTarget,
    /// A real `teamproxy` binary that is some other copy sits there: it is never replaced,
    /// deleted or shadowed by a shim.
    KeepExistingBinary,
}

/// The path of the `teamproxy` link/shim this OS creates in `bin_dir` (`teamproxy` symlink on
/// Unix, `teamproxy.cmd` shim on Windows).
pub fn self_link_path(bin_dir: &Path) -> PathBuf {
    imp::multicall_link_path(bin_dir, SELF_LINK_NAME)
}

/// The path a real `teamproxy` executable would have in `bin_dir` (`teamproxy`, `teamproxy.exe`).
pub fn self_binary_path(bin_dir: &Path) -> PathBuf {
    bin_dir.join(format!("{SELF_LINK_NAME}{}", std::env::consts::EXE_SUFFIX))
}

/// Decide [`SelfLinkPlan`] for the running `exe` and `bin_dir` — the single rule the CLI
/// `install` and the GUI installer share.
pub fn plan_self_link(exe: &Path, bin_dir: &Path) -> SelfLinkPlan {
    plan_self_link_at(exe, &self_binary_path(bin_dir), &self_link_path(bin_dir))
}

/// [`plan_self_link`] over explicit paths: `binary` is where a real executable would sit, `shim`
/// where the link/shim goes (the same path on Unix).
pub(crate) fn plan_self_link_at(exe: &Path, binary: &Path, shim: &Path) -> SelfLinkPlan {
    if same_file(exe, binary) || same_file(exe, shim) {
        return SelfLinkPlan::AlreadyTarget;
    }
    let real_file = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.file_type().is_file());
    // A real binary under the command name: Unix would replace it with the link, Windows would
    // shadow it (or be shadowed) with a shim — never touch it.
    if real_file(binary) {
        return SelfLinkPlan::KeepExistingBinary;
    }
    // A foreign symlink or non-teamproxy `.cmd` already occupies the command slot: keep it.
    if shim.symlink_metadata().is_ok() && !self_link_removable_at(binary, shim) {
        return SelfLinkPlan::KeepExistingBinary;
    }
    SelfLinkPlan::Create
}

/// `uninstall` may remove the `teamproxy` command in `bin_dir` only when it is the link/shim an
/// install created — never a real binary or another program's link/shim placed there.
/// Nothing there → `false`.
pub fn self_link_removable(bin_dir: &Path) -> bool {
    self_link_removable_at(&self_binary_path(bin_dir), &self_link_path(bin_dir))
}

pub(crate) fn self_link_removable_at(binary: &Path, shim: &Path) -> bool {
    match shim.symlink_metadata() {
        Ok(m) if m.file_type().is_symlink() => symlink_targets_teamproxy(shim),
        // A launcher shim with its own name (`teamproxy.cmd`) next to — not instead of — the binary.
        Ok(m) => {
            m.file_type().is_file()
                && shim != binary
                && std::fs::read_to_string(shim)
                    .is_ok_and(|content| windows_render::is_teamproxy_multicall_shim(&content))
        }
        Err(_) => false,
    }
}

/// Remove a stale TeamProxy-owned `teamproxy.cmd` shim left next to a real `teamproxy.exe`
/// (e.g. when [`plan_self_link`] returns [`SelfLinkPlan::KeepExistingBinary`] on Windows).
/// On Unix, where the link and binary share one path, this is a no-op returning `Ok(false)`.
/// Foreign `.cmd` files are never removed.
pub fn remove_stale_self_shim(bin_dir: &Path) -> Result<bool> {
    remove_stale_self_shim_at(&self_binary_path(bin_dir), &self_link_path(bin_dir))
}

pub(crate) fn remove_stale_self_shim_at(binary: &Path, shim: &Path) -> Result<bool> {
    if shim == binary {
        return Ok(false);
    }
    let Ok(meta) = shim.symlink_metadata() else {
        return Ok(false);
    };
    if !meta.file_type().is_file() {
        return Ok(false);
    }
    let Ok(content) = std::fs::read_to_string(shim) else {
        return Ok(false);
    };
    if !windows_render::is_teamproxy_multicall_shim(&content) {
        return Ok(false);
    }
    std::fs::remove_file(shim)?;
    Ok(true)
}

/// Resolve a binary name against `PATH`: Unix requires an execute bit; Windows tries
/// `.exe`, `.com`, `.cmd`, `.bat` before the bare name (an npm POSIX shim is not runnable there).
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

/// Folders with compilers and other development tools on this computer (`~/…` or absolute; only
/// those that exist): what a locked-in task may read besides its own files. Only programs and
/// what they come with belong here, never a folder with settings, data or logins.
pub fn developer_tool_dirs() -> Vec<String> {
    let there = |dir: &&&str| expand_tilde(dir).exists();
    imp::DEVELOPER_TOOL_DIRS.iter().filter(there).map(|dir| dir.to_string()).collect()
}

/// The folders among those tools whose programs are run by name (only those that exist).
pub fn developer_bin_dirs() -> Vec<PathBuf> {
    imp::DEVELOPER_BIN_DIRS.iter().map(|dir| expand_tilde(dir)).filter(|dir| dir.is_dir()).collect()
}

/// Return the platform-specific default codex binary candidates.
pub fn default_codex_bin_candidates() -> Vec<PathBuf> {
    imp::default_codex_bin_candidates()
}

/// Return the platform-specific default Claude Code CLI (`claude`) binary candidates — the
/// directories the official installer writes to, so a fresh install is found before `PATH` is
/// refreshed.
pub fn default_claude_bin_candidates() -> Vec<PathBuf> {
    imp::default_claude_bin_candidates()
}

/// Return the platform-specific default xAI Grok CLI (`grok`) binary candidates (`$GROK_HOME/bin`
/// first, then the user bin dir).
pub fn default_grok_bin_candidates() -> Vec<PathBuf> {
    imp::default_grok_bin_candidates()
}

/// Return the platform-specific default Cursor CLI (`cursor-agent`, then `agent`) binary candidates.
pub fn default_cursor_bin_candidates() -> Vec<PathBuf> {
    imp::default_cursor_bin_candidates()
}

/// The folder where the official Cursor installer keeps its unpacked builds, one
/// `<YYYY.MM.DD-hash>` folder each.
pub fn default_cursor_versions_dir() -> PathBuf {
    imp::default_cursor_versions_dir()
}

/// The runnable Cursor CLI inside one unpacked build folder; `None` when it is not there.
pub fn cursor_build_executable(build_dir: &Path) -> Option<PathBuf> {
    imp::cursor_build_executable(build_dir)
}

/// Environment override for the `ego-browser` executable (an absolute path; tests and unusual
/// installs). When set, it alone decides.
pub const EGO_BROWSER_ENV: &str = "TEAMPROXY_EGO_BROWSER";

/// The installed EGO browser CLI (`ego-browser`): [`EGO_BROWSER_ENV`] when set, else `PATH`,
/// else the per-OS install locations — so an app started without a shell `PATH` (macOS Finder)
/// still finds it.
pub fn find_ego_browser() -> Option<PathBuf> {
    find_ego_browser_from(
        std::env::var_os(EGO_BROWSER_ENV),
        std::env::var_os("PATH"),
        &imp::default_ego_browser_candidates(),
    )
}

/// [`find_ego_browser`] over explicit inputs.
pub fn find_ego_browser_from(
    override_path: Option<std::ffi::OsString>,
    path_var: Option<std::ffi::OsString>,
    candidates: &[PathBuf],
) -> Option<PathBuf> {
    let runnable = |p: &Path| {
        p.is_absolute() && p.to_str().is_some_and(|s| imp::resolve_binary_in_path_var(s, std::ffi::OsStr::new("")).is_some())
    };
    if let Some(raw) = override_path.filter(|v| !v.is_empty()) {
        let p = PathBuf::from(raw);
        return runnable(&p).then_some(p);
    }
    path_var
        .and_then(|pv| imp::resolve_binary_in_path_var("ego-browser", &pv))
        .or_else(|| candidates.iter().find(|c| runnable(c)).cloned())
}

/// [`resolve_binary_in_path`] against an explicit `PATH` value instead of the process one (same
/// per-OS rules: execute bit on Unix, runnable extensions first on Windows).
pub fn resolve_binary_in_path_var(name: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    imp::resolve_binary_in_path_var(name, path_var)
}

// ── External CLI installer runner ────────────────────────────────────────

/// Which official installer flavour this OS runs (`install.sh` vs `install.ps1`). Keeps the OS
/// branch inside the platform crate so `core`/`cli`/`gui` never grow a `#[cfg(windows)]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InstallerKind {
    /// macOS / Linux: a POSIX shell script run by `bash` (fallback `/bin/sh`).
    PosixShell,
    /// Windows: a PowerShell script run by `powershell.exe` (fallback `pwsh.exe`).
    PowerShell,
}

/// The installer flavour of the OS this binary was built for.
pub fn current_os_installer_kind() -> InstallerKind {
    imp::current_os_installer_kind()
}

/// Maximum bytes of one forwarded installer output line (longer lines are cut, never split).
pub const INSTALLER_MAX_LINE_BYTES: usize = 4 * 1024;
/// Maximum number of installer output lines forwarded live to `on_line` (the rest is drained,
/// flagged by [`InstallerRunResult::truncated`]; only its last [`INSTALLER_TAIL_LINES`] follow at
/// the end).
pub const INSTALLER_MAX_LINES: usize = 5_000;
/// Maximum total bytes of installer output forwarded live to `on_line`.
pub const INSTALLER_MAX_TOTAL_BYTES: usize = 1024 * 1024;
/// Once a total cap is hit, the last this-many dropped lines are still handed to `on_line` when
/// the run ends (after one omission line) — the final lines usually carry the failure reason.
pub const INSTALLER_TAIL_LINES: usize = 20;

/// Knobs for [`run_installer_script_with`]. [`InstallerRunOptions::new`] gives the production
/// defaults (private temp root, no extra env).
#[derive(Debug, Clone)]
pub struct InstallerRunOptions {
    /// Hard wall-clock limit; on expiry the whole process tree is terminated.
    pub timeout: std::time::Duration,
    /// Parent of the per-run `0700` scratch dir (production: [`private_temp_root`]).
    pub temp_parent: PathBuf,
    /// Extra variables set on the installer child only (tests point `HOME` at a temp dir).
    pub extra_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl InstallerRunOptions {
    pub fn new(timeout: std::time::Duration) -> Self {
        Self { timeout, temp_parent: private_temp_root(), extra_env: Vec::new() }
    }
}

/// How one installer run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerRunResult {
    /// Exit code of the interpreter (`None` when killed by a signal / terminated).
    pub exit_code: Option<i32>,
    /// `true` only for a normal exit with code 0 (not cancelled, not timed out).
    pub success: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    /// Lines handed to `on_line` (live lines, plus the omission line and tail when truncated).
    pub lines_emitted: usize,
    /// Output beyond [`INSTALLER_MAX_LINES`] / [`INSTALLER_MAX_TOTAL_BYTES`] was dropped (except
    /// its last [`INSTALLER_TAIL_LINES`]).
    pub truncated: bool,
}

/// Run an official installer script non-interactively: write it into a fresh private scratch dir
/// (removed on every exit path), run it with the OS interpreter detached from any terminal
/// (stdin null, `NO_COLOR=1`, `TERM=dumb`, `TEAMCLAUDE_*` removed, user bin dirs on `PATH`), merge
/// stdout+stderr into `on_line` line by line, and kill the whole tree on `cancel` or `timeout`.
/// Unix runs it as a new session (no controlling terminal, so a `/dev/tty` prompt fails at once
/// instead of stopping the installer) and also sweeps the leader's process group (`kill(-pgid)`)
/// after a normal exit; descendants that move into another process group are not signalled.
/// Windows kills the tree (`taskkill /T`) on cancel/timeout only.
/// The caller redacts secrets in `on_line`.
pub fn run_installer_script(
    script_body: &str,
    timeout: std::time::Duration,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    on_line: impl FnMut(&str) + Send,
) -> Result<InstallerRunResult> {
    run_installer_script_with(script_body, &InstallerRunOptions::new(timeout), cancel, on_line)
}

/// Pick an installer interpreter, checking fixed system paths before user-writable `PATH`
/// directories (such as `~/.local/bin`) so a rogue binary in user PATH cannot hijack execution.
pub(crate) fn select_installer_interpreter(
    fixed_candidates: &[PathBuf],
    path_names: &[&str],
    fallback: &str,
    exists: impl Fn(&Path) -> bool,
    path_lookup: impl Fn(&str) -> Option<PathBuf>,
) -> PathBuf {
    for candidate in fixed_candidates {
        if exists(candidate) {
            return candidate.clone();
        }
    }
    for name in path_names {
        if let Some(found) = path_lookup(name) {
            return found;
        }
    }
    PathBuf::from(fallback)
}

/// Minimum age before an orphaned `cli-install-*` scratch folder is swept at installer startup.
const STALE_CLI_INSTALL_DIR_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

fn is_cli_install_scratch_dir_name(name: &str) -> bool {
    name.strip_prefix("cli-install-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Sweep stale `cli-install-<hex>` scratch directories left behind by a crashed or forcibly killed
/// installer run under `temp_parent`. Never follows symlinks and never touches other scratch dirs.
pub(crate) fn cleanup_stale_cli_install_dirs(
    temp_parent: &Path,
    min_age: std::time::Duration,
) -> usize {
    let Ok(entries) = std::fs::read_dir(temp_parent) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_cli_install_scratch_dir_name(name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let age = meta
            .modified()
            .map(|m| now.duration_since(m).unwrap_or_default())
            .unwrap_or_default();
        if age < min_age {
            continue;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// [`run_installer_script`] with explicit [`InstallerRunOptions`] (test seam for the scratch dir
/// and child-only env).
pub fn run_installer_script_with(
    script_body: &str,
    opts: &InstallerRunOptions,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut on_line: impl FnMut(&str) + Send,
) -> Result<InstallerRunResult> {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::{sync_channel, RecvTimeoutError};
    use std::time::Instant;

    // Best-effort sweep of orphaned scratch directories from previously killed/crashed runs.
    cleanup_stale_cli_install_dirs(&opts.temp_parent, STALE_CLI_INSTALL_DIR_MIN_AGE);

    // Declared before the child so it drops last: a running interpreter (its cwd is the scratch
    // dir) is gone before the dir is removed — on success, error, cancel, timeout and panic alike.
    let scratch = TempDirGuard(create_unique_private_dir(&opts.temp_parent, "cli-install-")?);
    let script = imp::write_installer_script(&scratch.0, script_body)?;

    let inherited = std::env::vars_os().collect::<Vec<_>>();
    let home = extra_env_value(&opts.extra_env, imp::HOME_ENV_KEY)
        .map(PathBuf::from)
        .unwrap_or_else(home_dir);
    let env = installer_child_env(
        inherited,
        &opts.extra_env,
        &[home.join(".local").join("bin")],
        imp::ENV_NAMES_CASE_INSENSITIVE,
    );
    let child_path = extra_env_value(&env, "PATH");
    let mut cmd = imp::installer_command(&script, child_path.as_deref());
    cmd.current_dir(&scratch.0)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = anyhow::Context::with_context(cmd.spawn(), || {
        format!("failed to start installer {}", script.display())
    })?;
    let mut child = InstallerChild(Some(child));

    // Bounded: a slow `on_line` back-pressures the readers (and so the child's pipes) instead of
    // buffering unbounded output in memory.
    let (tx, rx) = sync_channel::<InstallerRawLine>(256);
    if let Some(out) = child.get().stdout.take() {
        spawn_installer_line_reader(out, tx.clone());
    }
    if let Some(err) = child.get().stderr.take() {
        spawn_installer_line_reader(err, tx.clone());
    }
    drop(tx);

    let mut sink = InstallerLineSink::default();
    let started = Instant::now();
    let mut readers_done = false;
    let mut cancelled = false;
    let mut timed_out = false;
    loop {
        match rx.recv_timeout(INSTALLER_POLL) {
            Ok(raw) => sink.push(&raw, &mut on_line),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => readers_done = true,
        }
        if anyhow::Context::context(child.get().try_wait(), "failed to poll installer")?.is_some() {
            // The leader is done. On Unix a leftover background process is swept with the
            // group below; it may still hold the pipes open, so do not wait for EOF first.
            break;
        }
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        if started.elapsed() >= opts.timeout {
            timed_out = true;
            break;
        }
        if readers_done {
            // Pipes closed but the interpreter has not exited yet: keep polling without spinning.
            std::thread::sleep(INSTALLER_POLL);
        }
    }

    let status = child.finish();
    // Output already written to the pipes is still delivered; a process that escaped the tree
    // (its own `setsid`/`setpgid`, or any Windows leftover) and keeps a pipe open cannot stall us
    // past the drain deadline.
    let drain_deadline = Instant::now() + INSTALLER_DRAIN_DEADLINE;
    while !readers_done {
        let left = drain_deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left) {
            Ok(raw) => sink.push(&raw, &mut on_line),
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => readers_done = true,
        }
    }
    drop(rx);
    drop(scratch);
    sink.finish(&mut on_line);

    let exit_code = status.and_then(|s| s.code());
    let clean_exit = !cancelled && !timed_out;
    Ok(InstallerRunResult {
        exit_code: if clean_exit { exit_code } else { None },
        success: clean_exit && exit_code == Some(0),
        timed_out,
        cancelled,
        lines_emitted: sink.lines,
        truncated: sink.truncated,
    })
}

/// How often the installer loop checks cancel / timeout / exit.
const INSTALLER_POLL: std::time::Duration = std::time::Duration::from_millis(50);
/// After the installer ends, how long buffered output may still be collected.
const INSTALLER_DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
/// Grace between the polite and the forced stop of the installer tree (Unix `SIGTERM` →
/// `SIGKILL`; Windows `taskkill /T /F` → `Child::kill`).
pub(crate) const INSTALLER_KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
/// Marker appended to an installer output line cut at [`INSTALLER_MAX_LINE_BYTES`].
pub(crate) const INSTALLER_CUT_MARKER: &str = "…";

/// The installer child; dropping it unfinished (an `on_line` panic, an early `?`) tears the whole
/// process tree down, so no exit path leaves an orphan behind.
struct InstallerChild(Option<std::process::Child>);

impl InstallerChild {
    fn get(&mut self) -> &mut std::process::Child {
        self.0.as_mut().expect("installer child is present until finish")
    }

    /// Terminate whatever is left of the tree (the leader may already have exited) and reap it.
    fn finish(&mut self) -> Option<std::process::ExitStatus> {
        let mut child = self.0.take()?;
        imp::terminate_installer_tree(&mut child);
        child.wait().ok()
    }
}

impl Drop for InstallerChild {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// One raw output line from a reader thread: at most [`INSTALLER_MAX_LINE_BYTES`] bytes (without
/// the newline) plus whether more bytes of that line were dropped.
struct InstallerRawLine {
    bytes: Vec<u8>,
    cut: bool,
}

/// Read `src` to EOF, sending one [`InstallerRawLine`] per `\n`-terminated line (and the final
/// unterminated rest). Memory per reader stays bounded by the line cap, however long a line is.
fn spawn_installer_line_reader(
    mut src: impl std::io::Read + Send + 'static,
    tx: std::sync::mpsc::SyncSender<InstallerRawLine>,
) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut line = Vec::new();
        let mut cut = false;
        loop {
            let n = match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            for piece in buf[..n].split_inclusive(|b| *b == b'\n') {
                let (body, ends) = match piece.split_last() {
                    Some((b'\n', body)) => (body, true),
                    _ => (piece, false),
                };
                let room = INSTALLER_MAX_LINE_BYTES.saturating_sub(line.len());
                if body.len() > room {
                    cut = true;
                }
                line.extend_from_slice(&body[..body.len().min(room)]);
                if ends {
                    let raw = InstallerRawLine { bytes: std::mem::take(&mut line), cut };
                    cut = false;
                    if tx.send(raw).is_err() {
                        return;
                    }
                }
            }
        }
        if !line.is_empty() || cut {
            let _ = tx.send(InstallerRawLine { bytes: line, cut });
        }
    });
}

/// Applies the per-line and total output caps before handing lines to `on_line`; past a total
/// cap it only keeps the last [`INSTALLER_TAIL_LINES`] lines for [`InstallerLineSink::finish`].
#[derive(Default)]
struct InstallerLineSink {
    lines: usize,
    bytes: usize,
    truncated: bool,
    /// Lines dropped after a total cap was hit (including those still in `tail`).
    dropped: usize,
    tail: std::collections::VecDeque<String>,
}

impl InstallerLineSink {
    fn push(&mut self, raw: &InstallerRawLine, on_line: &mut impl FnMut(&str)) {
        let line = installer_display_line(&raw.bytes, raw.cut);
        if !self.truncated
            && (self.lines >= INSTALLER_MAX_LINES
                || self.bytes + line.len() > INSTALLER_MAX_TOTAL_BYTES)
        {
            self.truncated = true;
        }
        if self.truncated {
            // Keep draining the pipes; remember only the most recent lines.
            self.dropped += 1;
            if self.tail.len() == INSTALLER_TAIL_LINES {
                self.tail.pop_front();
            }
            self.tail.push_back(line);
            return;
        }
        self.lines += 1;
        self.bytes += line.len();
        on_line(&line);
    }

    /// After the run: one omission line and the kept tail (the failure reason is usually last).
    fn finish(&mut self, on_line: &mut impl FnMut(&str)) {
        let omitted = self.dropped - self.tail.len();
        if omitted > 0 {
            self.lines += 1;
            on_line(&format!("… 설치 로그 {omitted}줄 생략 …"));
        }
        for line in self.tail.drain(..) {
            self.lines += 1;
            on_line(&line);
        }
    }
}

/// Text form of one raw installer line: lossy UTF-8, trailing `\r` dropped, and at most
/// [`INSTALLER_MAX_LINE_BYTES`] bytes — a cut line ends at a char boundary with
/// [`INSTALLER_CUT_MARKER`] (never split into several lines, never a dangling half character).
fn installer_display_line(bytes: &[u8], cut: bool) -> String {
    let mut bytes = bytes;
    if cut {
        // The cap may have landed inside a multi-byte character: drop that incomplete tail.
        if let Err(e) = std::str::from_utf8(bytes) {
            if e.error_len().is_none() {
                bytes = &bytes[..e.valid_up_to()];
            }
        }
    } else if let Some(stripped) = bytes.strip_suffix(b"\r") {
        bytes = stripped;
    }
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    if cut || text.len() > INSTALLER_MAX_LINE_BYTES {
        let mut end = INSTALLER_MAX_LINE_BYTES - INSTALLER_CUT_MARKER.len();
        end = end.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(INSTALLER_CUT_MARKER);
    }
    text
}

/// Last value of `key` in `env` (`extra_env` order: later wins), names compared the OS way.
fn extra_env_value(
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    key: &str,
) -> Option<std::ffi::OsString> {
    env.iter()
        .rev()
        .find(|(k, _)| {
            k.to_str().is_some_and(|k| {
                if imp::ENV_NAMES_CASE_INSENSITIVE {
                    k.eq_ignore_ascii_case(key)
                } else {
                    k == key
                }
            })
        })
        .map(|(_, v)| v.clone())
}

/// The installer child's complete environment: the inherited one overlaid with `extra`, every
/// `TEAMCLAUDE_*` variable removed (a pool selector must never steer an installer), `NO_COLOR=1`,
/// `TERM=dumb`, and `user_bin_dirs` put in front of `PATH` (skipping ones already on it). Names
/// compare ASCII-case-insensitively where the OS does (Windows).
fn installer_child_env(
    inherited: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    extra: &[(std::ffi::OsString, std::ffi::OsString)],
    user_bin_dirs: &[PathBuf],
    case_insensitive: bool,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    use std::ffi::{OsStr, OsString};
    let same = |a: &OsStr, b: &OsStr| {
        if case_insensitive {
            a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
        } else {
            a == b
        }
    };
    let mut env: Vec<(OsString, OsString)> = Vec::new();
    let set = |env: &mut Vec<(OsString, OsString)>, k: OsString, v: OsString| {
        env.retain(|(old, _)| !same(old, &k));
        env.push((k, v));
    };
    for (k, v) in inherited.into_iter().chain(extra.iter().cloned()) {
        set(&mut env, k, v);
    }
    env.retain(|(k, _)| {
        let name = k.to_string_lossy();
        !name
            .get(..INSTALLER_SCRUB_PREFIX.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(INSTALLER_SCRUB_PREFIX))
    });
    set(&mut env, "NO_COLOR".into(), "1".into());
    set(&mut env, "TERM".into(), "dumb".into());

    let current_path = env
        .iter()
        .find(|(k, _)| same(k, OsStr::new("PATH")))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let existing: Vec<PathBuf> = std::env::split_paths(&current_path).collect();
    let mut dirs: Vec<PathBuf> =
        user_bin_dirs.iter().filter(|d| !existing.contains(d)).cloned().collect();
    dirs.extend(existing);
    if let Ok(joined) = std::env::join_paths(dirs.iter().filter(|d| !d.as_os_str().is_empty())) {
        set(&mut env, "PATH".into(), joined);
    }
    env
}

/// Inherited/extra variables with this prefix never reach an installer child.
const INSTALLER_SCRUB_PREFIX: &str = "TEAMCLAUDE_";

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

/// Run `cmd` as this process's final act, handing the process over to it. On Unix the process
/// becomes `cmd` (`execvp`: same pid, terminal, signals and exit code; this binary no longer
/// runs, so replacing or stopping it never touches the program) and the call returns only when
/// the hand-over failed. Windows has no exec: `cmd` runs to completion and its exit code is
/// returned. Standard output and error are flushed first. Never call it while work in this
/// process (a relay, a server task) must keep running beside `cmd`.
pub fn hand_over_process(cmd: &mut std::process::Command) -> std::io::Result<i32> {
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    imp::hand_over_process(cmd)
}

/// Ask for a secret on the terminal standard input is connected to: `prompt` goes to standard
/// error and nothing typed or pasted is echoed. Call it only when stdin is a terminal. Ctrl-C is
/// an `Interrupted` error, never a signal, so the terminal's own mode is always put back.
pub fn read_hidden_line(prompt: &str) -> std::io::Result<String> {
    use std::io::{Read as _, Write as _};
    let _echo_off = imp::HiddenInput::begin()?;
    let mut err = std::io::stderr();
    let _ = write!(err, "{prompt}");
    let _ = err.flush();
    let line = edit_hidden_line(std::io::stdin().lock().bytes());
    let _ = writeln!(err);
    line
}

/// The line typed as raw terminal `keys` (no line editing by the OS): Enter ends it, Backspace
/// takes back one character, Ctrl-U all of them, Ctrl-C and an end of input before any key are
/// errors; other control keys, and the escape sequences that arrow and function keys or a bracketed
/// paste send (`ESC [ … final`, `ESC O x`), are ignored.
fn edit_hidden_line(keys: impl Iterator<Item = std::io::Result<u8>>) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind};
    const CTRL_C: u8 = 0x03;
    const CTRL_D: u8 = 0x04;
    const CTRL_U: u8 = 0x15;
    const BACKSPACE: u8 = 0x08;
    const DELETE: u8 = 0x7f;
    const ESCAPE: u8 = 0x1b;
    let mut line: Vec<u8> = Vec::new();
    let mut entered = false;
    // The escape sequence under way: ESC, then the `[` or `O` that followed it.
    let mut sequence: Option<u8> = None;
    for key in keys {
        let key = key?;
        match (sequence.take(), key) {
            (_, ESCAPE) | (Some(ESCAPE), b'[' | b'O') => {
                sequence = Some(key);
                continue;
            }
            (Some(b'['), 0x20..=0x3f) => {
                sequence = Some(b'[');
                continue;
            }
            (Some(b'['), 0x40..=0x7e) | (Some(b'O'), 0x20..=0x7e) => continue,
            _ => {}
        }
        match key {
            b'\r' | b'\n' => {
                entered = true;
                break;
            }
            CTRL_C => return Err(Error::new(ErrorKind::Interrupted, "입력을 취소했습니다.")),
            CTRL_D => break,
            CTRL_U => line.clear(),
            // One character: its UTF-8 continuation bytes, then its first byte.
            BACKSPACE | DELETE => while line.pop().is_some_and(|b| b & 0xc0 == 0x80) {},
            b if b < 0x20 => {}
            b => line.push(b),
        }
    }
    if line.is_empty() && !entered {
        return Err(Error::new(ErrorKind::UnexpectedEof, "입력이 없습니다."));
    }
    String::from_utf8(line).map_err(|_| Error::new(ErrorKind::InvalidData, "UTF-8 글자가 아닙니다."))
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
    /// Every signal is caught from this call on, before [`SignalWatcher::next`] is first polled:
    /// one that comes in between is not lost and does not end the process.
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

// ---------------------------------------------------------------------------------------------
// Self-update (TeamProxy's own updater): install-shape detection, 3-OS atomic swap, relaunch.
// The release fetch / signature / checksum / extraction engine lives in `teamproxy_core::updater`;
// everything that touches OS paths, rename semantics, codesign or process spawning lives here.
// ---------------------------------------------------------------------------------------------

/// Why a self-update failed — drives the user-facing guidance in the CLI and GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateFailureKind {
    /// Signature / checksum / codesign / URL allow-list / archive-safety failure. Never retried silently.
    Security,
    Network,
    /// The install location cannot be written by this user.
    Unwritable,
    DiskFull,
    /// The running copy lives somewhere an in-place update must not touch (temp, translocation, dev build).
    UnsupportedPath,
    Other,
}

/// Why the running install cannot be updated in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UnsupportedInstallReason {
    /// Running from a temp folder (e.g. double-clicked inside a ZIP, `/tmp`, `$TMPDIR`).
    TempFolder,
    /// macOS Gatekeeper App Translocation (`/AppTranslocation/`).
    MacAppTranslocation,
    /// Mounted DMG (`/Volumes/...`) or a read-only file system.
    ReadOnlyVolume,
    /// `cargo` build output (`target/debug`, `target/release`).
    DevBuild,
    Unknown,
}

/// A self-update failure: a classified kind plus a Korean, secret-free message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfUpdateError {
    pub kind: UpdateFailureKind,
    pub message: String,
}

impl SelfUpdateError {
    pub fn new(kind: UpdateFailureKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

impl std::fmt::Display for SelfUpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SelfUpdateError {}

/// The shape of the running install, as seen from `current_exe()`.
/// `arch` is the release archive label (`x64` / `arm64`, same as `xtask`'s `arch_label`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfUpdateTarget {
    /// macOS `TeamProxy.app` (the exe is inside `<app>/Contents/MacOS/`).
    MacosAppBundle { app_bundle: PathBuf, arch: String },
    /// macOS standalone CLI binary outside any `.app` (no release asset — guidance only, but the
    /// atomic Unix replace still works when given a staged binary).
    UnixCliBinary { bin_path: PathBuf, arch: String },
    /// Windows unpacked ZIP folder holding `teamproxy-gui.exe` and/or `teamproxy.exe`.
    WindowsDesktop { install_dir: PathBuf, has_gui: bool, has_cli: bool, arch: String },
    /// Linux desktop tarball folder (`teamproxy` + `teamproxy-gui`).
    LinuxDesktop { install_dir: PathBuf, arch: String },
    /// Linux static (musl) CLI tarball: a lone `teamproxy`.
    LinuxStaticCli { bin_path: PathBuf, arch: String },
    Unsupported(UnsupportedInstallReason),
}

/// What [`apply_staged_self_update`] replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedSelfUpdate {
    /// Final paths now holding the new version (the `.app` bundle, or each replaced binary).
    pub replaced: Vec<PathBuf>,
}

/// Release archive architecture label of this build (`x64` / `arm64` / raw arch otherwise).
pub fn current_release_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// Why the running install cannot be updated in place, as a Korean one-line guidance.
impl UnsupportedInstallReason {
    pub fn guidance(self) -> &'static str {
        match self {
            Self::TempFolder => {
                "임시 폴더(압축 파일 안 등)에서 실행 중이라 자동 업데이트를 할 수 없습니다. 압축을 푼 뒤 고정된 폴더로 옮겨 실행하세요."
            }
            Self::MacAppTranslocation => {
                "macOS 격리 실행(App Translocation) 상태라 업데이트할 수 없습니다. TeamProxy.app을 응용 프로그램 폴더로 옮긴 뒤 다시 실행하세요."
            }
            Self::ReadOnlyVolume => {
                "읽기 전용 볼륨(디스크 이미지 등)이나 패키지 관리자(Homebrew·Nix)가 관리하는 경로라 자체 업데이트할 수 없습니다. 패키지 관리자로 업데이트하거나 응용 프로그램 폴더로 복사한 뒤 실행하세요."
            }
            Self::DevBuild => "개발 빌드(target/debug·target/release)는 자동 업데이트하지 않습니다.",
            Self::Unknown => "실행 파일 위치를 확인할 수 없어 자동 업데이트를 할 수 없습니다.",
        }
    }
}

/// Binary / bundle names inside the release archives and installs.
pub(crate) const UNIX_CLI_NAME: &str = "teamproxy";
pub(crate) const UNIX_GUI_NAME: &str = "teamproxy-gui";
pub(crate) const WINDOWS_CLI_NAME: &str = "teamproxy.exe";
pub(crate) const WINDOWS_GUI_NAME: &str = "teamproxy-gui.exe";
pub(crate) const MACOS_APP_NAME: &str = "TeamProxy.app";
/// Every name a swap ever creates a leftover next to (see [`is_self_update_leftover`]).
const SELF_UPDATE_FILE_NAMES: [&str; 5] =
    [UNIX_CLI_NAME, UNIX_GUI_NAME, WINDOWS_CLI_NAME, WINDOWS_GUI_NAME, MACOS_APP_NAME];
/// Leftovers younger than this may belong to an update still running in another process.
const SELF_UPDATE_LEFTOVER_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// The only Apple team a downloaded `TeamProxy.app` may be signed by (SuyaLabs, Hyeongsu Kim).
pub const SELF_UPDATE_REQUIRED_TEAM: &str = "9LNWS9X5P2";
/// Selvi's team: must never sign a SuyaLabs program.
const SELF_UPDATE_FORBIDDEN_TEAM: &str = "22SPZTUMWM";

/// Which OS's install-shape rules apply. Each `imp` names its own (`imp::INSTALL_OS`); the pure
/// classifier takes it as a value so every OS's rules are tested on any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// A build constructs only its own OS's variant (`imp::INSTALL_OS`); the tests construct all three.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum InstallOs {
    Macos,
    Linux,
    Windows,
}

/// OS facts about where an executable lives, gathered by `imp::self_update_facts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstallFacts {
    pub(crate) os: InstallOs,
    /// Temp folders (raw and canonical spellings); an exe under any of them is `TempFolder`.
    pub(crate) temp_dirs: Vec<PathBuf>,
    /// macOS: the exe's file system is mounted read-only (`statfs` `MNT_RDONLY`).
    pub(crate) read_only_volume: bool,
    /// TeamProxy binary names present in the exe's folder (the exe itself included).
    pub(crate) siblings: Vec<String>,
}

/// The standalone-CLI target for this OS (`LinuxStaticCli` on Linux, `UnixCliBinary` on macOS,
/// `WindowsDesktop { has_cli }` on Windows) — lets tests and callers build a CLI target without a `#[cfg]`.
pub fn standalone_cli_target(bin_path: &Path, arch: &str) -> SelfUpdateTarget {
    standalone_cli_target_for(imp::INSTALL_OS, bin_path, arch)
}

pub(crate) fn standalone_cli_target_for(os: InstallOs, bin_path: &Path, arch: &str) -> SelfUpdateTarget {
    let arch = arch.to_string();
    match os {
        InstallOs::Linux => SelfUpdateTarget::LinuxStaticCli { bin_path: bin_path.to_path_buf(), arch },
        InstallOs::Macos => SelfUpdateTarget::UnixCliBinary { bin_path: bin_path.to_path_buf(), arch },
        InstallOs::Windows => SelfUpdateTarget::WindowsDesktop {
            install_dir: parent_dir(bin_path),
            has_gui: false,
            has_cli: true,
            arch,
        },
    }
}

/// Classify the running executable ([`std::env::current_exe`]).
pub fn inspect_self_update_target() -> SelfUpdateTarget {
    match std::env::current_exe() {
        Ok(exe) => inspect_self_update_target_for(&resolve_self_exe(exe)),
        Err(_) => SelfUpdateTarget::Unsupported(UnsupportedInstallReason::Unknown),
    }
}

/// Classify an arbitrary executable path (testable seam behind [`inspect_self_update_target`]).
pub fn inspect_self_update_target_for(exe: &Path) -> SelfUpdateTarget {
    let facts = imp::self_update_facts(exe);
    classify_self_update_target(exe, current_release_arch(), &facts)
}

/// Why the path `exe` does not last — it is gone once a disk image is ejected, the app quits, a
/// temp folder is cleaned or a build is redone — so nothing that outlives this process may name it.
/// `None` for a lasting install, package-managed ones (Homebrew, Nix) included. The one rule for
/// command links, OS services, login autostart and the MCP / relay entries.
pub fn transient_exe_reason(exe: &Path) -> Option<UnsupportedInstallReason> {
    transient_reason_of(exe, &inspect_self_update_target_for(exe))
}

fn transient_reason_of(exe: &Path, target: &SelfUpdateTarget) -> Option<UnsupportedInstallReason> {
    match target {
        SelfUpdateTarget::Unsupported(UnsupportedInstallReason::ReadOnlyVolume) if is_package_manager_path(exe) => None,
        SelfUpdateTarget::Unsupported(reason) => Some(*reason),
        _ => None,
    }
}

/// Refuse to register `exe` for commands, OS services or login autostart when it is not a file
/// (Linux names a replaced binary `… (deleted)`) or does not last ([`transient_exe_reason`]).
/// A development build may be installed: its folder stays.
pub fn check_registrable_exe(exe: &Path) -> Result<()> {
    check_registrable_with(exe, &imp::self_update_facts(exe))
}

/// [`check_registrable_exe`] over explicit facts about where `exe` lives (the test seam).
fn check_registrable_with(exe: &Path, facts: &InstallFacts) -> Result<()> {
    if !exe.is_file() {
        anyhow::bail!(
            "실행 파일 {}이(가) 없어 등록하지 않았습니다. 방금 업데이트했다면 TeamProxy를 다시 켠 뒤 시도하세요.",
            exe.display()
        );
    }
    match transient_reason_of(exe, &classify_self_update_target(exe, current_release_arch(), facts)) {
        Some(reason) => check_registrable_reason(reason),
        None => Ok(()),
    }
}

fn check_registrable_reason(reason: UnsupportedInstallReason) -> Result<()> {
    use UnsupportedInstallReason as R;
    match reason {
        R::DevBuild => Ok(()),
        R::MacAppTranslocation => anyhow::bail!(
            "macOS 격리 실행(App Translocation) 경로는 앱을 끄면 사라져 등록하지 않았습니다. TeamProxy.app을 응용 프로그램 폴더로 옮긴 뒤 다시 켜서 시도하세요."
        ),
        R::ReadOnlyVolume => anyhow::bail!(
            "읽기 전용 볼륨(디스크 이미지 등)의 경로는 꺼내면 사라져 등록하지 않았습니다. 응용 프로그램 폴더로 복사한 뒤 거기서 다시 시도하세요."
        ),
        R::TempFolder => anyhow::bail!(
            "임시 폴더의 실행 파일은 언제든 지워질 수 있어 등록하지 않았습니다. 고정된 폴더로 옮긴 뒤 다시 시도하세요."
        ),
        R::Unknown => anyhow::bail!("실행 파일 위치를 확인할 수 없어 등록하지 않았습니다."),
    }
}

/// Remove a Windows verbatim path prefix (`\\?\C:\…` → `C:\…`, `\\?\UNC\host\share` → `\\host\share`).
/// Safe to call on every OS so pure path helpers behave identically in cross-OS tests.
pub fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn looks_like_windows_path(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || s.starts_with(r"\\")
        || s.contains('\\')
}

/// Component-wise prefix check that normalizes Windows verbatim prefixes (`\\?\`), slash direction,
/// and ASCII case when comparing Windows-shaped paths, while keeping exact `Path::starts_with`
/// semantics on POSIX paths.
pub fn normalized_path_starts_with(path: &Path, prefix: &Path) -> bool {
    let p = strip_windows_verbatim(path);
    let q = strip_windows_verbatim(prefix);
    let ps = p.to_string_lossy();
    let qs = q.to_string_lossy();
    if looks_like_windows_path(&ps) || looks_like_windows_path(&qs) {
        let split = |s: &str| -> Vec<String> {
            s.split(['\\', '/'])
                .filter(|seg| !seg.is_empty())
                .map(|seg| seg.to_ascii_lowercase())
                .collect()
        };
        let p_segs = split(&ps);
        let q_segs = split(&qs);
        !q_segs.is_empty() && p_segs.len() >= q_segs.len() && p_segs[..q_segs.len()] == q_segs[..]
    } else {
        p.starts_with(&q)
    }
}

/// Resolve the current executable path (following Unix multicall symlinks and expanding Windows
/// 8.3 short paths) without retaining a Windows `\\?\` verbatim prefix.
pub fn resolve_current_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(resolve_self_exe(exe))
}

/// `current_exe()` with symlinks / Windows 8.3 short paths resolved and any `\\?\` verbatim prefix
/// stripped so the path matches `%TEMP%`, `.cmd` shims, and `self-update-applied.json` entries.
fn resolve_self_exe(exe: PathBuf) -> PathBuf {
    let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
    strip_windows_verbatim(&resolved)
}

/// The pure install-shape rules (see [`SelfUpdateTarget`]); every OS fact comes from `facts`.
pub(crate) fn classify_self_update_target(exe: &Path, arch: &str, facts: &InstallFacts) -> SelfUpdateTarget {
    use UnsupportedInstallReason as R;
    let ignore_case = facts.os == InstallOs::Windows;
    if is_dev_build_path(exe, ignore_case) {
        return SelfUpdateTarget::Unsupported(R::DevBuild);
    }
    if exe.file_name().is_none() {
        return SelfUpdateTarget::Unsupported(R::Unknown);
    }
    let in_temp = is_temp_folder_path(exe, facts);
    let has_sibling = |name: &str| {
        facts
            .siblings
            .iter()
            .any(|s| if ignore_case { s.eq_ignore_ascii_case(name) } else { s == name })
    };
    let arch = arch.to_string();
    match facts.os {
        InstallOs::Macos => {
            if normal_components(exe).any(|c| c == "AppTranslocation") {
                SelfUpdateTarget::Unsupported(R::MacAppTranslocation)
            } else if exe.starts_with("/Volumes") || facts.read_only_volume || is_package_manager_path(exe) {
                SelfUpdateTarget::Unsupported(R::ReadOnlyVolume)
            } else if in_temp {
                SelfUpdateTarget::Unsupported(R::TempFolder)
            } else if let Some(app_bundle) = macos_app_bundle_of(exe) {
                SelfUpdateTarget::MacosAppBundle { app_bundle, arch }
            } else {
                SelfUpdateTarget::UnixCliBinary { bin_path: exe.to_path_buf(), arch }
            }
        }
        InstallOs::Linux => {
            if is_package_manager_path(exe) {
                SelfUpdateTarget::Unsupported(R::ReadOnlyVolume)
            } else if in_temp {
                SelfUpdateTarget::Unsupported(R::TempFolder)
            } else if has_sibling(UNIX_GUI_NAME) {
                SelfUpdateTarget::LinuxDesktop { install_dir: parent_dir(exe), arch }
            } else {
                SelfUpdateTarget::LinuxStaticCli { bin_path: exe.to_path_buf(), arch }
            }
        }
        InstallOs::Windows => {
            if in_temp {
                SelfUpdateTarget::Unsupported(R::TempFolder)
            } else {
                SelfUpdateTarget::WindowsDesktop {
                    install_dir: parent_dir(exe),
                    has_gui: has_sibling(WINDOWS_GUI_NAME),
                    has_cli: has_sibling(WINDOWS_CLI_NAME),
                    arch,
                }
            }
        }
    }
}

fn normal_components(path: &Path) -> impl Iterator<Item = std::borrow::Cow<'_, str>> {
    path.components().filter_map(|c| match c {
        std::path::Component::Normal(s) => Some(s.to_string_lossy()),
        _ => None,
    })
}

/// `cargo` output: a `target` folder followed by `debug`/`release`, directly or after a target
/// triple (`target/x86_64-pc-windows-msvc/release/…`).
fn is_dev_build_path(exe: &Path, ignore_case: bool) -> bool {
    let eq = |a: &str, b: &str| if ignore_case { a.eq_ignore_ascii_case(b) } else { a == b };
    let dirs: Vec<_> = normal_components(exe.parent().unwrap_or(Path::new(""))).collect();
    let is_profile = |i: usize| dirs.get(i).is_some_and(|c| eq(c, "debug") || eq(c, "release"));
    (0..dirs.len()).any(|i| eq(&dirs[i], "target") && (is_profile(i + 1) || is_profile(i + 2)))
}

/// Package-manager managed install prefixes (Homebrew Cellar, Nix store) whose binaries must not
/// be overwritten in-place by self-update.
pub fn is_package_manager_path(exe: &Path) -> bool {
    const ROOTS: &[&str] = &[
        "/opt/homebrew/Cellar",
        "/usr/local/Cellar",
        "/home/linuxbrew/.linuxbrew/Cellar",
        "/nix/store",
    ];
    ROOTS.iter().any(|root| path_is_under(exe, Path::new(root), false))
}

/// `path` lies inside `dir` (component-wise; case-insensitive on Windows). A `dir` without any
/// named component (empty, `/`, `C:\`) never matches, so a bad `TMPDIR` cannot mark everything.
fn path_is_under(path: &Path, dir: &Path, ignore_case: bool) -> bool {
    if normal_components(dir).next().is_none() {
        return false;
    }
    let mut inner = path.components();
    dir.components().all(|d| {
        inner.next().is_some_and(|p| {
            let (p, d) = (p.as_os_str().to_string_lossy(), d.as_os_str().to_string_lossy());
            if ignore_case { p.eq_ignore_ascii_case(&d) } else { p == d }
        })
    })
}

/// True when `path` lies inside one of the OS temp folders in `facts` (including macOS
/// `/var/folders/<a>/<b>/T/…`).
fn is_temp_folder_path(path: &Path, facts: &InstallFacts) -> bool {
    let ignore_case = facts.os == InstallOs::Windows;
    facts.temp_dirs.iter().any(|dir| path_is_under(path, dir, ignore_case))
        || (facts.os == InstallOs::Macos && is_macos_var_folders_temp(path))
}

/// macOS per-user temp: `/var/folders/<a>/<b>/T/…` (or its `/private` spelling).
fn is_macos_var_folders_temp(path: &Path) -> bool {
    let parts: Vec<_> = normal_components(path).collect();
    let rest = match parts.first().map(|c| c.as_ref()) {
        Some("private") => &parts[1..],
        _ => &parts[..],
    };
    rest.len() > 5 && rest[0] == "var" && rest[1] == "folders" && rest[4] == "T"
}

/// `<x>.app` when `exe` is `<x>.app/Contents/MacOS/<exe>`.
fn macos_app_bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    let contents = macos_dir.parent()?;
    let app = contents.parent()?;
    (macos_dir.file_name()? == "MacOS" && contents.file_name()? == "Contents" && app.extension()? == "app")
        .then(|| app.to_path_buf())
}

/// The folder holding `path` (`.` for a bare file name).
fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Temp-folder candidates: the given env vars, [`std::env::temp_dir`], fixed paths, and (Unix)
/// their canonical spellings (`/var/folders/…` → `/private/var/folders/…`).
pub(crate) fn temp_dir_candidates(env_keys: &[&str], fixed: &[&str], canonicalize: bool) -> Vec<PathBuf> {
    fn push(out: &mut Vec<PathBuf>, p: PathBuf) {
        if !p.as_os_str().is_empty() && !out.contains(&p) {
            out.push(p);
        }
    }
    let mut out = Vec::new();
    for key in env_keys {
        if let Some(v) = std::env::var_os(key) {
            push(&mut out, PathBuf::from(v));
        }
    }
    push(&mut out, std::env::temp_dir());
    for f in fixed {
        push(&mut out, PathBuf::from(f));
    }
    if canonicalize {
        for p in out.clone() {
            if let Ok(c) = std::fs::canonicalize(&p) {
                push(&mut out, strip_windows_verbatim(&c));
            }
        }
    }
    out
}

/// Which of `names` exist as files in `exe`'s folder.
pub(crate) fn existing_siblings(exe: &Path, names: &[&str]) -> Vec<String> {
    let dir = parent_dir(exe);
    names.iter().filter(|n| dir.join(n).is_file()).map(|n| n.to_string()).collect()
}

/// Files a Windows desktop swap replaces, GUI first.
pub(crate) fn windows_desktop_file_names(has_gui: bool, has_cli: bool) -> Vec<&'static str> {
    [(has_gui, WINDOWS_GUI_NAME), (has_cli, WINDOWS_CLI_NAME)]
        .into_iter()
        .filter_map(|(has, name)| has.then_some(name))
        .collect()
}

/// Every path an update of `target` replaces (the `.app` bundle, or each binary).
fn self_update_replace_paths(target: &SelfUpdateTarget) -> Vec<PathBuf> {
    match target {
        SelfUpdateTarget::MacosAppBundle { app_bundle, .. } => vec![app_bundle.clone()],
        SelfUpdateTarget::UnixCliBinary { bin_path, .. } | SelfUpdateTarget::LinuxStaticCli { bin_path, .. } => {
            vec![bin_path.clone()]
        }
        SelfUpdateTarget::LinuxDesktop { install_dir, .. } => {
            vec![install_dir.join(UNIX_CLI_NAME), install_dir.join(UNIX_GUI_NAME)]
        }
        SelfUpdateTarget::WindowsDesktop { install_dir, has_gui, has_cli, .. } => {
            windows_desktop_file_names(*has_gui, *has_cli)
                .into_iter()
                .map(|n| install_dir.join(n))
                .collect()
        }
        SelfUpdateTarget::Unsupported(_) => Vec::new(),
    }
}

pub(crate) fn unsupported_install_error(reason: UnsupportedInstallReason) -> SelfUpdateError {
    SelfUpdateError::new(UpdateFailureKind::UnsupportedPath, reason.guidance())
}

/// A target shape this OS cannot apply (e.g. a `MacosAppBundle` handed to the Linux updater).
pub(crate) fn foreign_target_error(target: &SelfUpdateTarget) -> SelfUpdateError {
    match target {
        SelfUpdateTarget::Unsupported(reason) => unsupported_install_error(*reason),
        other => SelfUpdateError::new(
            UpdateFailureKind::UnsupportedPath,
            format!("이 운영체제({})에서는 이 설치 형태를 업데이트할 수 없습니다: {other:?}", platform_name()),
        ),
    }
}

/// Classify an I/O failure for the user-facing guidance.
fn io_failure_kind(err: &std::io::Error) -> UpdateFailureKind {
    use std::io::ErrorKind as K;
    match err.kind() {
        K::PermissionDenied | K::ReadOnlyFilesystem => UpdateFailureKind::Unwritable,
        K::StorageFull | K::QuotaExceeded => UpdateFailureKind::DiskFull,
        _ => UpdateFailureKind::Other,
    }
}

pub(crate) fn self_update_io_error(what: &str, path: &Path, err: &std::io::Error) -> SelfUpdateError {
    let kind = io_failure_kind(err);
    let hint = match kind {
        UpdateFailureKind::Unwritable => {
            " 관리자 권한으로 실행하거나, 내 계정이 쓸 수 있는 폴더에 TeamProxy를 다시 설치하세요."
        }
        UpdateFailureKind::DiskFull => " 디스크 공간을 확보한 뒤 다시 시도하세요.",
        _ => "",
    };
    SelfUpdateError::new(kind, format!("{what} 실패 ({}): {err}.{hint}", path.display()))
}

pub(crate) fn random_hex_suffix() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `<dir>/.<name>.<tag>-<unix_secs>-<16 hex>` next to `path` (tags: `new`, `old`, `stage`, `probe`).
pub(crate) fn sibling_update_path(path: &Path, tag: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| UNIX_CLI_NAME.to_string());
    parent_dir(path).join(format!(
        ".{name}.{tag}-{}-{}",
        current_unix_secs(),
        random_hex_suffix()
    ))
}

/// Parse `<secs>-<hex>` (returns `Some(Some(secs))`) or legacy `<hex>` (returns `Some(None)`).
fn parse_leftover_suffix(rest: &str) -> Option<Option<u64>> {
    let is_hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some((secs_str, hex_str)) = rest.split_once('-') {
        if !secs_str.is_empty() && secs_str.bytes().all(|b| b.is_ascii_digit()) && is_hex(hex_str) {
            return secs_str.parse::<u64>().ok().map(Some);
        }
        return None;
    }
    is_hex(rest).then_some(None)
}

/// Classify a swap leftover filename, returning `Some(created_unix_secs)` when matched:
/// `.<n>.{new,old,stage,probe}-{<secs>-}<hex>`, Windows `<n>.old` / `<n>.old-{<secs>-}<hex>`,
/// and dot-prefixed custom-named TeamProxy `.app` bundle leftovers (e.g. `.MyTeamProxy.app.stage-*`,
/// `.MyTeamProxy.app.old-*`). Never matches lock files, unrelated apps, a user's `teamproxy.old`,
/// or dotless manual `.app` backups (e.g. `TeamProxy.app.old-1`, `MyTeamProxy.app.old-*`).
fn parse_self_update_leftover(name: &str) -> Option<Option<u64>> {
    parse_self_update_leftover_with_extra(name, &[])
}

fn parse_self_update_leftover_with_extra(name: &str, extra_names: &[&str]) -> Option<Option<u64>> {
    for n in SELF_UPDATE_FILE_NAMES.iter().copied().chain(extra_names.iter().copied()) {
        for tag in ["new", "old", "stage", "probe"] {
            if let Some(ts) = name
                .strip_prefix(&format!(".{n}.{tag}-"))
                .and_then(parse_leftover_suffix)
            {
                return Some(ts);
            }
        }
        if n.ends_with(".exe") {
            if name == format!("{n}.old") {
                return Some(None);
            }
            if let Some(ts) = name
                .strip_prefix(&format!("{n}.old-"))
                .and_then(parse_leftover_suffix)
            {
                return Some(ts);
            }
        }
    }
    if let Some(stripped) = name.strip_prefix('.') {
        let lower = stripped.to_ascii_lowercase();
        for tag in ["new", "old", "stage", "probe"] {
            let marker = format!(".app.{tag}-");
            if let Some(pos) = lower.find(&marker) {
                let bundle_stem = &lower[..pos];
                if bundle_stem.contains("teamproxy") {
                    let rest = &stripped[pos + marker.len()..];
                    if let Some(ts) = parse_leftover_suffix(rest) {
                        return Some(ts);
                    }
                }
            }
        }
    }
    None
}

/// `true` only for names a swap creates: `.<n>.{new,old,stage,probe}-{<secs>-}<hex>` and, for the
/// Windows `.exe` names, `<n>.old` / `<n>.old-{<secs>-}<hex>` — never lock files or user backups.
#[allow(dead_code)]
pub(crate) fn is_self_update_leftover(name: &str) -> bool {
    parse_self_update_leftover(name).is_some()
}

/// Exclusive OS lock held on a private lock file opened by [`try_lock_private_file`].
///
/// Explicitly unlocks the open file description on [`Drop`] before closing the handle: Rust opens
/// the lock file with `O_CLOEXEC` so a child closes it on `exec`, but during the `fork`-to-`exec`
/// window a concurrently spawning child still references the same open file description and
/// `close()` alone would leave the `flock` held past `Drop`.
#[derive(Debug)]
#[must_use = "the OS lock is released immediately if the guard is dropped"]
pub struct PrivateFileLock {
    file: std::fs::File,
}

impl Drop for PrivateFileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Exclusive inter-process lock guard for self-update operations on one install directory.
/// Dropping the inner [`PrivateFileLock`] explicitly unlocks the open file description first.
pub(crate) struct SelfUpdateLockGuard {
    _lock: PrivateFileLock,
}

pub(crate) enum LockAcquireOutcome {
    Acquired(SelfUpdateLockGuard),
    AlreadyLocked,
}

fn is_dir_under_temp(dir: &Path) -> bool {
    let facts = imp::self_update_facts(dir);
    let resolved = std::fs::canonicalize(dir).map(|p| strip_windows_verbatim(&p));
    is_temp_folder_path(dir, &facts)
        || resolved.as_deref().is_ok_and(|p| is_temp_folder_path(p, &facts))
}

fn resolve_self_update_lock_dir(
    dir_in_temp: bool,
    temp_dir: &Path,
    config_dir: &Path,
) -> PathBuf {
    if dir_in_temp {
        temp_dir.join("tp-selfupd-locks")
    } else {
        config_dir.join("teamproxy").join("locks")
    }
}

fn self_update_lock_dir_for(dir: &Path) -> PathBuf {
    resolve_self_update_lock_dir(
        is_dir_under_temp(dir),
        &std::env::temp_dir(),
        &default_config_dir(),
    )
}

fn self_update_lock_key(dir: &Path) -> u64 {
    let resolved = std::fs::canonicalize(dir)
        .or_else(|_| std::path::absolute(dir))
        .unwrap_or_else(|_| dir.to_path_buf());
    let raw = resolved.to_string_lossy();
    if imp::INSTALL_OS == InstallOs::Windows {
        fnv1a_64(raw.to_ascii_lowercase().as_bytes())
    } else {
        fnv1a_64(raw.as_bytes())
    }
}

fn self_update_lock_path(dir: &Path) -> PathBuf {
    self_update_lock_dir_for(dir).join(format!("self-update-{:016x}.lock", self_update_lock_key(dir)))
}

/// Open `path` for reading without following a symlink at its end and without waiting on it (a
/// named pipe or device opens at once), so a path swapped after it was checked is never read
/// through. `Ok(None)` = the path is a symlink. The caller judges type and size by the opened
/// handle.
pub fn open_for_read_nofollow(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    imp::open_for_read_nofollow(path)
}

/// Open the regular file `rel` (one name per element) inside the directory `root` for reading.
///
/// `root` must be the real path (no link in it). No link is followed anywhere, neither in `root`
/// nor on the way down nor at the end, and the opened handle itself is what was checked — so a
/// file or directory swapped for a link after an earlier check is never read through.
/// `Ok(None)` = there is a link on the way, or it is not a regular file.
pub fn open_regular_beneath(root: &Path, rel: &[&str]) -> std::io::Result<Option<std::fs::File>> {
    if !are_plain_names(rel) {
        return Ok(None);
    }
    match imp::open_beneath_nofollow(root, rel)? {
        Some(file) if file.metadata()?.is_file() => Ok(Some(file)),
        _ => Ok(None),
    }
}

/// Whether `rel` is one plain name per element, and at least one: the one rule for every path below
/// a folder that is opened or written.
fn are_plain_names(rel: &[&str]) -> bool {
    !rel.is_empty()
        && rel.iter().all(|name| !name.is_empty() && !matches!(*name, "." | "..") && !name.contains(['/', '\\', '\0']))
}

/// Put `content` in the place of the regular file `rel` inside `root`, in one step and committed to
/// the disk: whoever opens it sees the old file or the whole new one. Its permissions stay, except
/// the execute bits when it was not `executable` as asked (given only to who may read it);
/// set-user/group-ID bits are dropped.
///
/// `root`, `rel` and links are held to the rule of [`open_regular_beneath`]; whatever breaks it — a
/// link anywhere, a name that is not plain, something else than a regular file in the place — is an
/// `InvalidInput` error and nothing is written. An error after the file was put in place (its folder
/// could not be committed) leaves the new content there. Always `Unsupported` on Windows.
pub fn replace_beneath(root: &Path, rel: &[&str], content: &[u8], executable: bool) -> std::io::Result<()> {
    imp::replace_beneath(root, rel, content, executable)
}

/// Create the file `rel` inside `root` with `content`, committed to the disk, with the permissions
/// any new file gets (0666, or 0777 when `executable`, less the umask). Whatever is in the place
/// already, a dangling link included, is never overwritten: `AlreadyExists`. Missing folders on the
/// way are made and returned as `a`, `a/b` (outermost first), to take them away again with
/// [`remove_empty_dir_beneath`]. An error leaves neither the file nor a folder made for it.
///
/// Links and names as in [`replace_beneath`]. The file system must know hard links. Always
/// `Unsupported` on Windows.
pub fn create_beneath(root: &Path, rel: &[&str], content: &[u8], executable: bool) -> std::io::Result<Vec<String>> {
    imp::create_beneath(root, rel, content, executable)
}

/// Remove the regular file `rel` inside `root`. Links and names as in [`replace_beneath`]. Always
/// `Unsupported` on Windows.
pub fn remove_beneath(root: &Path, rel: &[&str]) -> std::io::Result<()> {
    imp::remove_beneath(root, rel)
}

/// Remove the folder `rel` inside `root`; one that still holds something stays and is an error.
/// Links and names as in [`replace_beneath`]. Always `Unsupported` on Windows.
pub fn remove_empty_dir_beneath(root: &Path, rel: &[&str]) -> std::io::Result<()> {
    imp::remove_empty_dir_beneath(root, rel)
}

/// Whether a file is a program to its owner (the bit git keeps); always `false` on Windows.
pub fn is_executable(meta: &std::fs::Metadata) -> bool {
    imp::is_executable(meta)
}

/// Whether a file has another name somewhere (a hard link): what is read here may be a file from
/// elsewhere. Always `true` on Windows, where it is not looked up.
pub fn has_other_names(meta: &std::fs::Metadata) -> bool {
    imp::has_other_names(meta)
}

/// Bytes this user can still write on the file system that holds `path`. `None` when that cannot be
/// told — always on Windows — which a caller must not take for enough.
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    imp::available_disk_bytes(path)
}

/// Try to take the exclusive OS lock on the private lock file `path` (created owner-only when
/// missing; its parent must exist) without blocking. `Ok(None)` while another open handle —
/// in this process or any other — holds it. Dropping the returned [`PrivateFileLock`] explicitly
/// unlocks the open file description before closing the handle (so a concurrently spawning child
/// in the `fork`-to-`exec` window cannot keep the lock held past `Drop`), and the OS releases it
/// if the process ends.
/// A symlink at `path` is refused (`InvalidInput`), never followed: opening makes the file
/// owner-only, which must not change whatever the link points to.
pub fn try_lock_private_file(path: &Path) -> std::io::Result<Option<PrivateFileLock>> {
    if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("lock file is a symlink: {}", path.display()),
        ));
    }
    let file = imp::open_private_lock_file(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(PrivateFileLock { file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

/// Try to acquire the exclusive inter-process self-update lock for `dir` without blocking.
pub(crate) fn try_acquire_self_update_lock(dir: &Path) -> std::io::Result<LockAcquireOutcome> {
    let lock_dir = self_update_lock_dir_for(dir);
    create_private_dir_all(&lock_dir).map_err(std::io::Error::other)?;
    match try_lock_private_file(&self_update_lock_path(dir))? {
        Some(lock) => Ok(LockAcquireOutcome::Acquired(SelfUpdateLockGuard { _lock: lock })),
        None => Ok(LockAcquireOutcome::AlreadyLocked),
    }
}

fn self_update_target_dirs(target: &SelfUpdateTarget) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = self_update_replace_paths(target)
        .into_iter()
        .map(|p| parent_dir(&p))
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

fn acquire_self_update_locks(
    target: &SelfUpdateTarget,
) -> std::result::Result<Vec<SelfUpdateLockGuard>, SelfUpdateError> {
    let dirs = self_update_target_dirs(target);
    let mut guards = Vec::with_capacity(dirs.len());
    for dir in dirs {
        match try_acquire_self_update_lock(&dir) {
            Ok(LockAcquireOutcome::Acquired(guard)) => guards.push(guard),
            Ok(LockAcquireOutcome::AlreadyLocked) => {
                return Err(SelfUpdateError::new(
                    UpdateFailureKind::Other,
                    format!(
                        "다른 프로세스에서 이미 업데이트를 진행 중입니다 ({}). 잠시 후 다시 시도하세요.",
                        dir.display()
                    ),
                ));
            }
            Err(err) => {
                return Err(self_update_io_error(
                    "업데이트 잠금 획득",
                    &self_update_lock_path(&dir),
                    &err,
                ));
            }
        }
    }
    Ok(guards)
}

/// Finish what a Windows swap cut short between its two renames left undone (process killed, power
/// loss): a program that is missing while `<name>.old` / `<name>.old-*` still holds its original
/// gets the newest of those back (a rename keeps the file's own time). The caller holds the
/// folder's update lock, so no swap is between those renames now.
fn restore_windows_originals_in(dir: &Path) {
    for name in windows_desktop_file_names(true, true) {
        let program = dir.join(name);
        if program.symlink_metadata().is_ok() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let original = entries
            .flatten()
            .filter(|e| {
                let file = e.file_name();
                let file = file.to_string_lossy();
                file.starts_with(&format!("{name}.old")) && is_self_update_leftover(&file)
            })
            .filter(|e| e.metadata().is_ok_and(|m| m.is_file()))
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
        if let Some(original) = original {
            let _ = std::fs::rename(original.path(), &program);
        }
    }
}

/// Remove swap leftovers in `dir` at least `min_age` old (younger ones may belong to an update
/// running right now in another process), after [`restore_windows_originals_in`]. Acquires the directory's exclusive self-update lock
/// first; if another process holds the lock, returns quietly without touching anything.
/// Creation timestamp embedded in the leftover filename takes precedence over `mtime` so
/// hard-linked/copied backups of old binaries stay protected for the full `min_age`.
#[cfg(test)]
fn cleanup_self_update_leftovers_in(dir: &Path, min_age: std::time::Duration) {
    cleanup_self_update_leftovers_in_with_extra(dir, min_age, &[]);
}

fn cleanup_self_update_leftovers_in_with_extra(
    dir: &Path,
    min_age: std::time::Duration,
    extra_names: &[&str],
) {
    if !dir.is_dir() {
        return;
    }
    let Ok(LockAcquireOutcome::Acquired(_lock)) = try_acquire_self_update_lock(dir) else {
        return;
    };
    restore_windows_originals_in(dir);
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = std::time::SystemTime::now();
    let now_secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(created_secs) = name
            .to_str()
            .and_then(|n| parse_self_update_leftover_with_extra(n, extra_names))
        else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        let age = match created_secs {
            Some(ts) => std::time::Duration::from_secs(now_secs.saturating_sub(ts)),
            None => meta
                .modified()
                .map(|m| now.duration_since(m).unwrap_or_default())
                .unwrap_or_default(),
        };
        if age < min_age {
            continue;
        }
        let _ = if meta.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
}

/// Check `codesign -dv --verbose=4` output: every `TeamIdentifier=` line must be SuyaLabs'
/// ([`SELF_UPDATE_REQUIRED_TEAM`]) and Selvi's team must not appear anywhere. Ad-hoc / unsigned
/// (`TeamIdentifier=not set`, or no line at all) fails. Failures are `Security`.
pub fn verify_suyalabs_team_identifier(details: &str) -> std::result::Result<(), SelfUpdateError> {
    let deny = |msg: String| Err(SelfUpdateError::new(UpdateFailureKind::Security, msg));
    if details.contains(SELF_UPDATE_FORBIDDEN_TEAM) {
        return deny(format!(
            "보안 차단: 서명에 셀비 팀 ID({SELF_UPDATE_FORBIDDEN_TEAM})가 있습니다. 수야랩스 서명본만 설치합니다."
        ));
    }
    let teams: Vec<&str> = details
        .lines()
        .filter_map(|l| l.trim().strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .collect();
    if teams.is_empty() {
        return deny("보안 차단: 새 버전에 코드 서명 팀 정보(TeamIdentifier)가 없습니다.".to_string());
    }
    if let Some(other) = teams.iter().find(|t| **t != SELF_UPDATE_REQUIRED_TEAM) {
        return deny(format!(
            "보안 차단: 서명 TeamIdentifier={other} — 수야랩스 팀 ID({SELF_UPDATE_REQUIRED_TEAM})여야 합니다."
        ));
    }
    Ok(())
}

/// Probe that every file the update replaces can be written (`Unwritable` otherwise).
pub fn check_self_update_writable(target: &SelfUpdateTarget) -> std::result::Result<(), SelfUpdateError> {
    if let SelfUpdateTarget::Unsupported(reason) = target {
        return Err(unsupported_install_error(*reason));
    }
    let paths = self_update_replace_paths(target);
    if paths.is_empty() {
        return Err(SelfUpdateError::new(
            UpdateFailureKind::Other,
            "설치 폴더에 교체할 TeamProxy 실행 파일이 없습니다.",
        ));
    }
    // A swap creates a temp next to each file and renames it over: the folder must be writable.
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in paths.iter().map(|p| parent_dir(p)) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    for dir in &dirs {
        let probe = sibling_update_path(&dir.join(UNIX_CLI_NAME), "probe");
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
            Ok(file) => {
                drop(file);
                let _ = std::fs::remove_file(&probe);
            }
            Err(err) if io_failure_kind(&err) == UpdateFailureKind::DiskFull => {
                return Err(self_update_io_error("설치 폴더 쓰기 확인", dir, &err));
            }
            Err(err) => {
                return Err(SelfUpdateError::new(
                    UpdateFailureKind::Unwritable,
                    format!(
                        "설치 폴더({})에 쓸 수 없어 업데이트할 수 없습니다: {err}. 관리자 권한으로 실행하거나, 내 계정이 쓸 수 있는 폴더에 TeamProxy를 다시 설치하세요.",
                        dir.display()
                    ),
                ));
            }
        }
    }
    // The current files must at least be readable (a missing one is created by the swap).
    for path in &paths {
        let readable = match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => Err(e),
            Ok(m) if m.is_dir() => std::fs::read_dir(path).map(drop),
            Ok(_) => std::fs::File::open(path).map(drop),
        };
        if let Err(err) = readable {
            return Err(SelfUpdateError::new(
                UpdateFailureKind::Unwritable,
                format!(
                    "현재 설치 파일({})을 열 수 없어 업데이트할 수 없습니다: {err}. 관리자 권한으로 실행하거나 다시 설치하세요.",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Atomically swap the running install for the extracted release in `staged_dir`
/// (archive root: `TeamProxy.app/` for macOS, flat `teamproxy[-gui][.exe]` otherwise).
/// Acquires an exclusive inter-process lock per target folder so concurrent updates or leftover
/// cleanup cannot race. On failure the original install is left byte-for-byte intact.
pub fn apply_staged_self_update(
    target: &SelfUpdateTarget,
    staged_dir: &Path,
) -> std::result::Result<AppliedSelfUpdate, SelfUpdateError> {
    if let SelfUpdateTarget::Unsupported(reason) = target {
        return Err(unsupported_install_error(*reason));
    }
    let _locks = acquire_self_update_locks(target)?;
    imp::apply_staged_self_update(target, staged_dir)
}

/// Every staged source must be a regular file before any original is touched.
fn require_staged_files<'a>(
    sources: impl IntoIterator<Item = &'a PathBuf>,
) -> std::result::Result<(), SelfUpdateError> {
    for src in sources {
        if !src.is_file() {
            let name = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            return Err(SelfUpdateError::new(
                UpdateFailureKind::Other,
                format!("업데이트 파일에 {name}이(가) 없습니다 ({}). 기존 설치는 그대로입니다.", src.display()),
            ));
        }
    }
    Ok(())
}

fn remove_paths<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

/// Copy `src` to a fresh hidden temp next to `dest` (`.<name>.new-<hex>`, 0755 on Unix), fsynced.
/// On failure nothing is left behind.
fn copy_to_sibling_temp(src: &Path, dest: &Path) -> std::result::Result<PathBuf, SelfUpdateError> {
    let tmp = sibling_update_path(dest, "new");
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| self_update_io_error("새 실행 파일 임시 복사", &tmp, &e))?;
    let copied = (|| -> std::io::Result<()> {
        let mut input = std::fs::File::open(src)?;
        std::io::copy(&mut input, &mut out)?;
        imp::set_update_exec_mode(&out)?;
        out.sync_all()
    })();
    drop(out);
    match copied {
        Ok(()) => Ok(tmp),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(self_update_io_error("새 실행 파일 임시 복사", &tmp, &err))
        }
    }
}

/// Unix binary replace shared by macOS (`UnixCliBinary`) and Linux (`LinuxStaticCli`,
/// `LinuxDesktop`): see [`replace_unix_binaries_with`].
#[allow(dead_code)]
pub(crate) fn apply_unix_binaries(
    target: &SelfUpdateTarget,
    staged_dir: &Path,
) -> std::result::Result<AppliedSelfUpdate, SelfUpdateError> {
    let pairs = match target {
        SelfUpdateTarget::UnixCliBinary { bin_path, .. } | SelfUpdateTarget::LinuxStaticCli { bin_path, .. } => {
            vec![(staged_dir.join(UNIX_CLI_NAME), bin_path.clone())]
        }
        SelfUpdateTarget::LinuxDesktop { install_dir, .. } => [UNIX_CLI_NAME, UNIX_GUI_NAME]
            .iter()
            .map(|n| (staged_dir.join(n), install_dir.join(n)))
            .collect(),
        other => return Err(foreign_target_error(other)),
    };
    replace_unix_binaries_with(&pairs, &|from, to| std::fs::rename(from, to))
        .map(|replaced| AppliedSelfUpdate { replaced })
}

/// Replace each `(staged, dest)` binary: (1) copy every new binary next to its destination
/// (0755) before touching any original, (2) hard-link a backup of each existing original,
/// (3) `rename(2)` each copy over its original — atomic per file, so a running process keeps its
/// old inode and a new start sees either the old or the new file, never a partial one. A failure
/// at any step removes every temp, and in step 3 puts the already-replaced originals back, so the
/// install stays byte-for-byte as it was. `rename` is the step-3 seam (tests inject failures).
#[allow(dead_code)]
fn replace_unix_binaries_with(
    pairs: &[(PathBuf, PathBuf)],
    rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::result::Result<Vec<PathBuf>, SelfUpdateError> {
    require_staged_files(pairs.iter().map(|(src, _)| src))?;
    let mut temps = Vec::with_capacity(pairs.len());
    for (src, dest) in pairs {
        match copy_to_sibling_temp(src, dest) {
            Ok(tmp) => temps.push(tmp),
            Err(err) => {
                remove_paths(&temps);
                return Err(err);
            }
        }
    }
    let mut backups: Vec<Option<PathBuf>> = Vec::with_capacity(pairs.len());
    for (_, dest) in pairs {
        if std::fs::symlink_metadata(dest).is_err() {
            backups.push(None);
            continue;
        }
        let backup = sibling_update_path(dest, "old");
        match std::fs::hard_link(dest, &backup).or_else(|_| std::fs::copy(dest, &backup).map(drop)) {
            Ok(()) => backups.push(Some(backup)),
            Err(err) => {
                let _ = std::fs::remove_file(&backup);
                remove_paths(&temps);
                remove_paths(backups.iter().flatten());
                return Err(self_update_io_error("기존 실행 파일 백업", dest, &err));
            }
        }
    }
    for (i, ((_, dest), tmp)) in pairs.iter().zip(&temps).enumerate() {
        if let Err(err) = rename(tmp, dest) {
            for ((_, done), backup) in pairs[..i].iter().zip(&backups) {
                match backup {
                    Some(b) => {
                        let _ = std::fs::rename(b, done);
                    }
                    None => {
                        let _ = std::fs::remove_file(done);
                    }
                }
            }
            remove_paths(&temps[i..]);
            remove_paths(backups[i..].iter().flatten());
            return Err(self_update_io_error("새 실행 파일로 교체", dest, &err));
        }
    }
    remove_paths(backups.iter().flatten());
    Ok(pairs.iter().map(|(_, dest)| dest.clone()).collect())
}

/// Windows swap of `names` in `install_dir` from `staged_dir`. A running `.exe` cannot be
/// overwritten or deleted but can be renamed, so per file: copy the new one to `.<name>.new-<hex>`
/// (all copies first), move the original to `<name>.old` (`<name>.old-<hex>` when an older,
/// still-locked `.old` is in the way), then move the copy into place. Any failure moves every
/// original back and removes the temps. `rename` is the retrying rename of the OS layer (tests
/// inject failures); compiled on every host so the rollback is checked everywhere.
#[allow(dead_code)]
pub(crate) fn swap_windows_binaries_with(
    install_dir: &Path,
    staged_dir: &Path,
    names: &[&str],
    rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::result::Result<Vec<PathBuf>, SelfUpdateError> {
    if names.is_empty() {
        return Err(SelfUpdateError::new(
            UpdateFailureKind::Other,
            "설치 폴더에 교체할 TeamProxy 실행 파일(teamproxy-gui.exe·teamproxy.exe)이 없습니다.",
        ));
    }
    let pairs: Vec<(PathBuf, PathBuf)> =
        names.iter().map(|n| (staged_dir.join(n), install_dir.join(n))).collect();
    require_staged_files(pairs.iter().map(|(src, _)| src))?;
    let mut temps = Vec::with_capacity(pairs.len());
    for (src, dest) in &pairs {
        match copy_to_sibling_temp(src, dest) {
            Ok(tmp) => temps.push(tmp),
            Err(err) => {
                remove_paths(&temps);
                return Err(err);
            }
        }
    }
    // (dest, where its original went — `None` when there was no original)
    let mut done: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(pairs.len());
    let roll_back = |done: &[(PathBuf, Option<PathBuf>)]| {
        for (dest, old) in done.iter().rev() {
            match old {
                Some(old) => {
                    let _ = rename(old, dest);
                }
                None => {
                    let _ = std::fs::remove_file(dest);
                }
            }
        }
    };
    for (i, ((_, dest), tmp)) in pairs.iter().zip(&temps).enumerate() {
        let old = if std::fs::symlink_metadata(dest).is_ok() {
            let old = windows_old_path(dest);
            if let Err(err) = rename(dest, &old) {
                roll_back(&done);
                remove_paths(&temps[i..]);
                return Err(self_update_io_error("기존 실행 파일 이동", dest, &err));
            }
            Some(old)
        } else {
            None
        };
        done.push((dest.clone(), old));
        if let Err(err) = rename(tmp, dest) {
            roll_back(&done);
            remove_paths(&temps[i..]);
            return Err(self_update_io_error("새 실행 파일로 교체", dest, &err));
        }
    }
    // A running exe's `.old` stays locked until it exits; `cleanup_old_update_files` retries later.
    for old in done.iter().filter_map(|(_, old)| old.as_ref()) {
        let _ = std::fs::remove_file(old);
    }
    Ok(pairs.into_iter().map(|(_, dest)| dest).collect())
}

/// `<name>.old` next to `dest`, cleared first; `<name>.old-<unix_secs>-<hex>` when an earlier
/// `.old` cannot be removed (still running from a previous swap).
#[allow(dead_code)]
fn windows_old_path(dest: &Path) -> PathBuf {
    let name = dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let plain = parent_dir(dest).join(format!("{name}.old"));
    if std::fs::symlink_metadata(&plain).is_err() || std::fs::remove_file(&plain).is_ok() {
        plain
    } else {
        parent_dir(dest).join(format!(
            "{name}.old-{}-{}",
            current_unix_secs(),
            random_hex_suffix()
        ))
    }
}

/// Start the (new) GUI as a detached process: `open -n <app>` on macOS, the new exe elsewhere.
pub fn relaunch_self_app(target: &SelfUpdateTarget) -> Result<()> {
    match target {
        SelfUpdateTarget::Unsupported(reason) => anyhow::bail!(reason.guidance()),
        SelfUpdateTarget::UnixCliBinary { .. }
        | SelfUpdateTarget::LinuxStaticCli { .. }
        | SelfUpdateTarget::WindowsDesktop { has_gui: false, .. } => {
            anyhow::bail!("CLI 설치에는 다시 실행할 TeamProxy GUI가 없습니다.")
        }
        _ => imp::relaunch_self_app(target),
    }
}

/// Remove leftovers of earlier swaps in the directories owned by `target` (for callers that
/// already resolved a `SelfUpdateTarget`); errors ignored.
pub fn cleanup_old_update_files_for_target(target: &SelfUpdateTarget) {
    cleanup_old_update_files_inner(None, target);
}

/// Remove leftovers of earlier swaps next to the running exe (Windows `*.exe.old`, stale
/// `.<name>.new-*` temps, macOS `.TeamProxy.app.stage-*`); errors ignored.
pub fn cleanup_old_update_files() {
    let Ok(exe) = std::env::current_exe() else { return };
    let exe = resolve_self_exe(exe);
    let target = inspect_self_update_target_for(&exe);
    cleanup_old_update_files_inner(Some(&exe), &target);
}

fn cleanup_old_update_files_inner(exe: Option<&Path>, target: &SelfUpdateTarget) {
    if matches!(
        target,
        SelfUpdateTarget::Unsupported(UnsupportedInstallReason::DevBuild)
    ) {
        return;
    }
    let replace_paths = self_update_replace_paths(target);
    let extra_owned: Vec<String> = replace_paths
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|n| !SELF_UPDATE_FILE_NAMES.contains(&n.as_str()))
        .collect();
    let extra_refs: Vec<&str> = extra_owned.iter().map(String::as_str).collect();
    let mut dirs = Vec::new();
    if let Some(exe) = exe {
        dirs.push(parent_dir(exe));
    }
    for dir in replace_paths.iter().map(|p| parent_dir(p)) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    for dir in &dirs {
        cleanup_self_update_leftovers_in_with_extra(dir, SELF_UPDATE_LEFTOVER_MIN_AGE, &extra_refs);
    }
}

/// macOS: extract a `.app.zip` with `ditto -x -k` (keeps code signature, symlinks, xattrs).
/// The caller (core) has already validated every entry against zip-slip. Other OSes: error.
pub fn extract_macos_app_zip(zip_path: &Path, dest_dir: &Path) -> std::result::Result<(), SelfUpdateError> {
    imp::extract_macos_app_zip(zip_path, dest_dir)
}

/// The non-macOS answer for [`extract_macos_app_zip`].
#[allow(dead_code)]
pub(crate) fn macos_only_error() -> SelfUpdateError {
    SelfUpdateError::new(
        UpdateFailureKind::UnsupportedPath,
        format!("macOS 앱 압축(.app.zip) 풀기는 macOS에서만 합니다 (현재 {}).", platform_name()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_hidden_line_is_edited_like_a_terminal_line_and_cancels_on_ctrl_c() {
        let typed = |keys: &str| edit_hidden_line(keys.bytes().map(Ok));
        assert_eq!(typed("sk-abc\nrest").unwrap(), "sk-abc");
        assert_eq!(typed("sk-abc\r").unwrap(), "sk-abc");
        // Backspace takes back a whole character, never half of one, and stops at the start.
        assert_eq!(typed("a가\u{7f}b\u{8}\u{8}\u{8}c\n").unwrap(), "c");
        assert_eq!(typed("wrong\u{15}right\n").unwrap(), "right");
        assert_eq!(typed("a\u{0}\u{1a}b\n").unwrap(), "ab");
        assert_eq!(typed("\n").unwrap(), "");
        assert_eq!(typed("abc\u{4}").unwrap(), "abc");
        assert_eq!(typed("abc\u{3}\n").unwrap_err().kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(typed("\u{4}").unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(typed("").unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        // Arrow, function and Delete keys and the marks around a paste are no part of the secret.
        assert_eq!(typed("sk\u{1b}[D-\u{1b}[1;5Ca\u{1b}OPb\u{1b}[3~c\n").unwrap(), "sk-abc");
        assert_eq!(typed("\u{1b}[200~sk-[abc]~\u{1b}[201~\n").unwrap(), "sk-[abc]~");
        // Escape by itself, and a sequence cut short, swallow neither the next key nor Ctrl-C.
        assert_eq!(typed("\u{1b}sk-abc\u{1b}\n").unwrap(), "sk-abc");
        assert_eq!(typed("sk-abc\u{1b}[\n").unwrap(), "sk-abc");
        assert_eq!(typed("a\u{1b}[1\u{3}").unwrap_err().kind(), std::io::ErrorKind::Interrupted);
        // Longer than the 1024 characters a macOS terminal line may hold.
        let long = "k".repeat(5000);
        assert_eq!(typed(&format!("{long}\n")).unwrap(), long);
    }

    #[test]
    fn ego_browser_is_found_by_override_then_path_then_install_locations() {
        let base = unique_test_dir("ego-browser");
        let on_path = base.join("path");
        let installed = base.join("installed");
        std::fs::create_dir_all(&on_path).unwrap();
        std::fs::create_dir_all(&installed).unwrap();
        let name = format!("ego-browser{}", std::env::consts::EXE_SUFFIX);
        // A real runnable file (this test binary) under the CLI's name.
        let exe = std::env::current_exe().unwrap();
        std::fs::copy(&exe, on_path.join(&name)).unwrap();
        std::fs::copy(&exe, installed.join(&name)).unwrap();
        let missing = base.join("missing").join(&name);
        let path_var = Some(std::env::join_paths([&on_path]).unwrap());
        let empty_path = Some(std::env::join_paths([base.join("empty")]).unwrap());
        let candidates = [missing.clone(), installed.join(&name)];

        // The override alone decides: absolute and runnable, else nothing.
        assert_eq!(find_ego_browser_from(Some(exe.clone().into()), None, &[]), Some(exe.clone()));
        assert_eq!(find_ego_browser_from(Some(missing.clone().into()), path_var.clone(), &candidates), None);
        assert_eq!(find_ego_browser_from(Some(name.clone().into()), path_var.clone(), &candidates), None);
        // Then PATH, then the install locations (an app without a shell PATH).
        let found = find_ego_browser_from(None, path_var, &candidates).unwrap();
        assert_eq!(found.parent(), Some(on_path.as_path()));
        assert_eq!(find_ego_browser_from(None, empty_path.clone(), &candidates), Some(installed.join(&name)));
        assert_eq!(find_ego_browser_from(None, None, &candidates), Some(installed.join(&name)));
        assert_eq!(find_ego_browser_from(None, empty_path, &[missing]), None);
        assert!(imp::default_ego_browser_candidates().iter().all(|c| c.is_absolute()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unique_private_dirs_are_fresh_private_and_never_reused() {
        let parent = unique_test_dir("unique-private").join("tmp");
        let a = create_unique_private_dir(&parent, "codex-home-").unwrap();
        let b = create_unique_private_dir(&parent, "codex-home-").unwrap();
        assert_ne!(a, b);
        for dir in [&a, &b] {
            assert!(dir.is_dir());
            assert_eq!(dir.parent(), Some(parent.as_path()));
            let name = dir.file_name().unwrap().to_string_lossy().to_string();
            let hex = name.strip_prefix("codex-home-").expect("prefix kept");
            assert_eq!(hex.len(), 32, "128 random bits as hex: {name}");
            assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        }
        if let Some(m) = imp::file_mode_bits(&a) {
            assert_eq!(m, 0o700);
            assert_eq!(imp::file_mode_bits(&parent), Some(0o700));
        }
        assert_eq!(private_temp_root(), default_config_dir().join("teamproxy").join("tmp"));
        let _ = std::fs::remove_dir_all(parent.parent().unwrap());
    }

    /// A regular file opens; a link at the end, on the way or in the root itself, a folder, a
    /// pipe and every name that is not one plain part do not.
    #[test]
    fn open_regular_beneath_follows_no_link_anywhere() {
        use std::io::Read as _;
        let made = unique_test_dir("beneath");
        let base = strip_windows_verbatim(&std::fs::canonicalize(&made).unwrap());
        let root = base.join("root");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/file"), "inside").unwrap();
        std::fs::write(base.join("file"), "outside").unwrap();

        let mut text = String::new();
        let mut file = open_regular_beneath(&root, &["dir", "file"]).unwrap().unwrap();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "inside");
        assert!(open_regular_beneath(&root, &["dir", "none"]).is_err());
        for rel in [&["..", "file"][..], &["dir", ".", "file"], &["dir/file"], &["", "file"], &[]] {
            assert!(open_regular_beneath(&root, rel).unwrap().is_none(), "{rel:?}");
        }
        assert!(open_regular_beneath(Path::new("root"), &["dir", "file"]).unwrap().is_none(), "relative root");

        if current_os_installer_kind() == InstallerKind::PosixShell {
            let make = |program: &str, args: &[&str]| {
                assert!(std::process::Command::new(program).args(args).current_dir(&base).status().unwrap().success());
            };
            make("ln", &["-s", "../file", "root/link"]);
            make("ln", &["-s", "..", "root/up"]);
            make("ln", &["-s", "root", "alias"]);
            make("mkfifo", &["root/pipe"]);
            for rel in [&["link"][..], &["up", "file"], &["dir"], &["pipe"]] {
                assert!(open_regular_beneath(&root, rel).unwrap().is_none(), "{rel:?}");
            }
            assert!(open_regular_beneath(&base.join("alias"), &["dir", "file"]).unwrap().is_none());
        }
        let _ = std::fs::remove_dir_all(&made);
    }

    #[test]
    fn private_log_file_is_created_private_and_tightens_an_existing_one() {
        use std::io::Write;
        let dir = unique_test_dir("private-log").join("logs");
        let log = dir.join("claude.log");
        open_private_log_file(&log).unwrap().write_all(b"one\n").unwrap();
        if let Some(m) = imp::file_mode_bits(&log) {
            assert_eq!(m, 0o600);
            assert_eq!(file_is_private(&log), Some(true));
            assert_eq!(imp::file_mode_bits(&dir), Some(0o700));
            // An older 0644 log is corrected and appended to, never truncated.
            imp::set_file_mode_bits(&log, 0o644);
            open_private_log_file(&log).unwrap().write_all(b"two\n").unwrap();
            assert_eq!(imp::file_mode_bits(&log), Some(0o600));
        } else {
            open_private_log_file(&log).unwrap().write_all(b"two\n").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "one\ntwo\n");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn service_install_prepares_a_private_log_and_tightens_an_old_0644_one() {
        let base = unique_test_dir("service-log");
        let dir = base.join("logs");
        let config = ServiceConfig {
            pool: "claude".to_string(),
            label: "teamclaude".to_string(),
            program: PathBuf::from("/bin/teamproxy"),
            args: Vec::new(),
            env: Vec::new(),
            log_path: dir.join("claude.log"),
            stop_grace: Duration::from_secs(45),
        };
        // Fresh: directory and file are created before the service manager ever sees them.
        prepare_service_log(&config).unwrap();
        assert!(config.log_path.is_file());
        if let Some(m) = imp::file_mode_bits(&dir) {
            assert_eq!(m, 0o700);
            assert_eq!(imp::file_mode_bits(&config.log_path), Some(0o600));
            // A log an older install (or the service manager) left 0644/0755 is corrected,
            // its contents kept.
            std::fs::write(&config.log_path, b"old line\n").unwrap();
            imp::set_file_mode_bits(&config.log_path, 0o644);
            imp::set_file_mode_bits(&dir, 0o755);
            prepare_service_log(&config).unwrap();
            assert_eq!(imp::file_mode_bits(&config.log_path), Some(0o600));
            assert_eq!(imp::file_mode_bits(&dir), Some(0o700));
            assert_eq!(std::fs::read_to_string(&config.log_path).unwrap(), "old line\n");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cached_on_success_retries_failures_and_keeps_the_first_success() {
        let cache = std::sync::Mutex::new(None::<String>);
        let mut calls = 0;
        assert_eq!(cached_on_success(&cache, || { calls += 1; None }), None);
        // A failure is not remembered: the next call looks up again.
        assert_eq!(
            cached_on_success(&cache, || { calls += 1; Some("S-1-5-21-1".to_string()) }),
            Some("S-1-5-21-1".to_string())
        );
        // A success is: no further lookups, even one that would fail.
        assert_eq!(
            cached_on_success(&cache, || { calls += 1; None }),
            Some("S-1-5-21-1".to_string())
        );
        assert_eq!(calls, 2);
    }

    #[test]
    fn single_instance_socket_is_placed_privately_and_never_directly_in_shared_tmp() {
        let tmp = Path::new("/tmp");
        let runtime = Path::new("/run/user/1000");
        let cfg = Path::new("/home/u/.config");
        // XDG runtime dir first; the name carries a hash of the lock dir.
        let p = plan_single_instance_socket(cfg, "teamproxy-gui", Some(runtime), tmp, 96).unwrap();
        assert_eq!(p.parent, SocketParent::Runtime);
        assert_eq!(p.socket.parent(), Some(runtime));
        let name = p.socket.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("teamproxy-gui-") && name.ends_with(".sock"), "{name}");
        let other = plan_single_instance_socket(Path::new("/home/v/.config"), "teamproxy-gui", Some(runtime), tmp, 96)
            .unwrap();
        assert_ne!(p.socket, other.socket, "different lock dirs never share a socket");

        // No runtime dir: a private dir next to the lock.
        let p = plan_single_instance_socket(cfg, "teamproxy-gui", None, tmp, 96).unwrap();
        assert_eq!(p.parent, SocketParent::Private(cfg.join("teamproxy-run")));
        assert_eq!(p.socket, cfg.join("teamproxy-run").join("teamproxy-gui.sock"));

        // Lock dir too long for sun_path: a short per-user dir under tmp, never tmp itself.
        let long = PathBuf::from(format!("/home/u/{}", "x".repeat(120)));
        let p = plan_single_instance_socket(&long, "teamproxy-gui", None, tmp, 96).unwrap();
        let SocketParent::SharedTemp(parent) = &p.parent else {
            panic!("expected a shared-temp private dir: {p:?}");
        };
        assert_eq!(parent.parent(), Some(tmp));
        assert!(parent.file_name().unwrap().to_string_lossy().starts_with("tp-"));
        assert_eq!(p.socket.parent(), Some(parent.as_path()));
        assert!(p.socket.as_os_str().len() <= 96);
        // A too-long runtime dir falls through to the next choice.
        let long_runtime = PathBuf::from(format!("/run/{}", "r".repeat(100)));
        let p = plan_single_instance_socket(cfg, "teamproxy-gui", Some(&long_runtime), tmp, 96).unwrap();
        assert!(matches!(p.parent, SocketParent::Private(_)));
        // Nothing fits: no placement (the caller reports an error instead of binding a cut path).
        let long_tmp = PathBuf::from(format!("/{}", "t".repeat(100)));
        assert!(plan_single_instance_socket(&long, "teamproxy-gui", None, &long_tmp, 96).is_none());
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
    fn identity_rule_checks_only_what_was_recorded() {
        let ident = |token: Option<&str>, cmd: Option<&str>| ProcessIdentity {
            pid: 42,
            start_token: token.map(str::to_string),
            command_contains: cmd.map(str::to_string),
        };
        let live = |s: &str| {
            let s = s.to_string();
            move || Some(s)
        };
        let never = || -> Option<String> { panic!("unrequested check must not query the OS") };
        assert_eq!(
            check_process_identity_outcome(&ident(None, None), never, never),
            ProcessIdentityCheck::Matched
        );
        assert_eq!(
            check_process_identity_outcome(&ident(Some("t1"), None), live("t1"), never),
            ProcessIdentityCheck::Matched
        );
        assert!(matches!(
            check_process_identity_outcome(&ident(Some("t1"), None), live("t2"), never),
            ProcessIdentityCheck::Mismatched(_)
        ));
        assert!(matches!(
            check_process_identity_outcome(&ident(Some("t1"), None), || None, never),
            ProcessIdentityCheck::Unreadable(_)
        ));
        assert_eq!(
            check_process_identity_outcome(&ident(None, Some("team")), never, live("/bin/teamproxy claude server")),
            ProcessIdentityCheck::Matched
        );
        assert!(matches!(
            check_process_identity_outcome(&ident(None, Some("team")), never, live("/usr/bin/sleep 5")),
            ProcessIdentityCheck::Mismatched(_)
        ));
        assert!(matches!(
            check_process_identity_outcome(&ident(None, Some("team")), never, || None),
            ProcessIdentityCheck::Unreadable(_)
        ));
        assert!(check_process_identity_outcome(&ident(Some("t1"), None), || None, never).into_result().is_err());
    }

    /// One server start, as `ps` shows it in each zone: its record must verify whatever `TZ` the
    /// reading shell has, and so must one an older build wrote in local time.
    #[test]
    fn mac_start_token_does_not_depend_on_the_time_zone() {
        const UTC: &str = "Tue Dec 22 23:47:09 2026";
        const SEOUL: &str = "Wed Dec 23 08:47:09 2026";
        const KATHMANDU: &str = "Wed Dec 23 05:32:09 2026";
        let live = |system: &'static str, inherited: &'static str| {
            move |zone: LstartZone| {
                Some(match zone {
                    LstartZone::Utc => UTC,
                    LstartZone::System => system,
                    LstartZone::Inherited => inherited,
                }
                .to_string())
            }
        };
        let token = format!("utc:{UTC}");
        for shell in [live(SEOUL, SEOUL), live(SEOUL, UTC), live(KATHMANDU, KATHMANDU)] {
            // Never the same text as an old record, so the two forms cannot be confused.
            assert_eq!(mac_start_token_for(&token, shell).as_deref(), Some(token.as_str()));
        }

        // An old record: local time of the Mac, or of the `TZ` the server was started with.
        assert_eq!(mac_start_token_for(SEOUL, live(SEOUL, UTC)).as_deref(), Some(SEOUL));
        assert_eq!(mac_start_token_for(UTC, live(SEOUL, UTC)).as_deref(), Some(UTC));
        // The Mac has moved since: only another zone explains the difference, so nothing is proven.
        assert_eq!(mac_start_token_for(SEOUL, live(KATHMANDU, UTC)), None);
        assert_eq!(mac_start_token_for(KATHMANDU, live(SEOUL, SEOUL)), None);
        // No zone turns this into that start: another process.
        for other in ["Wed Dec 23 08:47:10 2026", "Wed Dec 23 08:40:09 2026", "garbage", ""] {
            assert_eq!(mac_start_token_for(other, live(SEOUL, SEOUL)).as_deref(), Some(token.as_str()), "{other}");
        }
        assert_eq!(mac_start_token_for(&token, |_| None), None, "no such process");
    }

    #[test]
    fn process_started_as_tells_a_reused_pid_from_the_recorded_process() {
        let pid = std::process::id();
        let token = process_start_token(pid).unwrap();
        assert_eq!(process_started_as(pid, &token), Some(true));
        assert_eq!(process_started_as(pid, "the process that had this pid before"), Some(false));
        assert_eq!(process_started_as(0, &token), None);
    }

    #[test]
    fn process_identity_matches_live_process_without_signalling_it() {
        let pid = std::process::id();
        let me = ProcessIdentity {
            pid,
            start_token: process_start_token(pid),
            command_contains: None,
        };
        assert!(process_identity_matches(&me));
        assert!(!process_identity_matches(&ProcessIdentity {
            start_token: Some("not-the-real-token".into()),
            ..me.clone()
        }));
        assert!(!process_identity_matches(&ProcessIdentity {
            command_contains: Some("\u{1}no-such-command-substring\u{1}".into()),
            ..me.clone()
        }));
        // Still alive: matching never signals.
        assert!(is_process_alive(pid));
    }

    #[test]
    fn atomic_temp_paths_never_repeat_within_a_process() {
        let target = Path::new("/tmp/x/teamclaude.json");
        let names: std::collections::HashSet<PathBuf> =
            (0..1000).map(|_| atomic_temp_path(target)).collect();
        assert_eq!(names.len(), 1000);
        assert!(names.iter().all(|p| p.parent() == target.parent()));
    }

    #[test]
    fn concurrent_atomic_writes_to_one_file_all_succeed() {
        let dir = unique_test_dir("atomic-race");
        let path = dir.join("cfg.json");
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        write_atomic_file(&path, format!("writer-{i}").as_bytes(), true)?;
                    }
                    anyhow::Ok(())
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("writer-"));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "cfg.json")
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_urls_must_be_plain_http_or_https() {
        assert!(validate_browser_url("https://claude.ai/oauth/authorize?a=1&b=2").is_ok());
        assert!(validate_browser_url("HTTP://127.0.0.1:3456/x").is_ok());
        for bad in [
            "file:///etc/passwd",
            "calc.exe",
            "javascript:alert(1)",
            "https://",
            "https://a.example/ & calc",
            "https://a.example/\"x",
            "https://a.example/\nx",
            "ms-settings:privacy",
        ] {
            assert!(validate_browser_url(bad).is_err(), "{bad:?} must be refused");
            assert!(open_browser(bad).is_err(), "{bad:?} must never reach the OS opener");
        }
    }

    /// `launchctl print gui/501/<label>` of a loaded LaunchAgent, shortened. The `path` line, the
    /// three environment blocks, in this order, the job's own `state`/`pid` lines and the further
    /// `state = active` lines in blocks below them were checked against a real Mac on 2026-12-23.
    fn launchctl_print(path: &str, env: &str) -> String {
        format!(
            "gui/501/com.teamproxy.gateway = {{\n\tactive count = 1\n\tpath = {path}\n\ttype = LaunchAgent\n\
             \tstate = running\n\n\tprogram = /Users/u/.local/bin/teamproxy\n\targuments = {{\n\t\tgateway\n\t}}\n\n\
             \tinherited environment = {{\n\t\tTEAMCLAUDE_CONFIG => /inherited.json\n\t}}\n\n\
             \tdefault environment = {{\n\t\tPATH => /usr/bin:/bin:/usr/sbin:/sbin\n\t}}\n\n\
             \tenvironment = {{\n\t\tTEAMCLAUDE_PROVIDER => gateway\n{env}\
             \t\tXPC_SERVICE_NAME => com.teamproxy.gateway\n\t}}\n\n\tpid = 812\n\n\
             \tresource coalition = {{\n\t\ttype = resource\n\t\tstate = active\n\t}}\n\n\
             \tjetsam coalition = {{\n\t\ttype = jetsam\n\t\tstate = active\n\t}}\n}}\n"
        )
    }

    #[test]
    fn the_job_launchd_loaded_says_which_config_it_runs() {
        let print = |path: &str, env: &str| launchd::loaded_job_definition(true, &launchctl_print(path, env), "");
        let agents = "/Users/u/Library/LaunchAgents/com.teamproxy.gateway.plist";
        assert_eq!(
            print(agents, "\t\tTEAMCLAUDE_CONFIG => /Users/u/.config/teamgateway.json\n"),
            Some(ServiceDefinition::Config("/Users/u/.config/teamgateway.json".into()))
        );
        assert_eq!(
            print(agents, "\t\tTEAMCLAUDE_CONFIG => /Users/u/my cfg/teamclaude.json\n"),
            Some(ServiceDefinition::Config("/Users/u/my cfg/teamclaude.json".into()))
        );
        // No config of its own (hand-written legacy plists): the defaults of the home it sits in.
        assert_eq!(print(agents, ""), Some(ServiceDefinition::DefaultsIn("/Users/u/.config".into())));
        assert_eq!(print("/opt/x/com.teamproxy.claude.plist", ""), Some(ServiceDefinition::Unknown));

        let missing = "Could not find service \"com.teamproxy.claude\" in domain for user gui: 501";
        assert_eq!(launchd::loaded_job_definition(false, "", missing), None);
        for other in ["Could not find domain for user gui: 501", "Operation not permitted", ""] {
            assert_eq!(launchd::loaded_job_definition(false, "", other), Some(ServiceDefinition::Unknown), "{other}");
        }
    }

    /// The status is read from the `gui/<uid>` domain a service is installed in, so an SSH session,
    /// whose own `launchctl list` does not have it, sees the running service too.
    #[test]
    fn the_job_launchd_loaded_says_which_process_it_runs() {
        let label = "com.teamproxy.gateway";
        let entry = |out: &str| launchd::loaded_job_entry(label, true, out, "").unwrap().unwrap();
        let running = launchctl_print("/Users/u/Library/LaunchAgents/com.teamproxy.gateway.plist", "");
        assert_eq!(entry(&running), launchd::LaunchctlEntry { pid: Some(812), label: label.into() });
        // Loaded without a process (stopped, or between two retries).
        let idle = running.replace("state = running", "state = not running").replace("\tpid = 812\n", "");
        assert_eq!(entry(&idle).pid, None);
        // A process named inside a block of the job is not the job's.
        let nested = idle.replace("\tprogram =", "\tendpoints = {\n\t\t\"x\" = {\n\t\t\tpid = 9\n\t\t}\n\t}\n\tprogram =");
        assert_ne!(nested, idle);
        assert_eq!(entry(&nested).pid, None);
        assert_eq!(entry(&nested.replace("\n}\n", "\n\tpid = 813\n}\n")).pid, Some(813));

        for missing in ["Could not find service \"x\" in domain for user gui: 501", "Could not find domain for user gui: 501"] {
            assert_eq!(launchd::loaded_job_entry(label, false, "", missing).unwrap(), None, "{missing}");
        }
        // Not told is never "not running".
        assert!(launchd::loaded_job_entry(label, false, "", "Operation not permitted").is_err());

        assert_eq!(
            launchd::job_labels("cursor", Some("com.teamproxy.cursor")),
            ["com.hyeongsu.teambuild", "com.hyeongsu.teamcursor", "com.teamproxy.cursor"]
        );
        assert_eq!(launchd::job_labels("claude", None), ["com.hyeongsu.teamclaude"]);
        assert_eq!(launchd::job_labels("claude", Some("com.hyeongsu.teamclaude")), ["com.hyeongsu.teamclaude"]);
    }

    #[test]
    fn plist_env_value_round_trips_rendered_plist() {
        for value in [
            "/Users/u/.config/teamclaude.json",
            "/Users/홍 길동/a&b <c> \"d\" 'e'/teamclaude.json",
            "/Users/u/&amp;literal/c.json",
        ] {
            let config = ServiceConfig {
                pool: "claude".to_string(),
                label: "com.teamproxy.claude".to_string(),
                program: PathBuf::from("/Users/u/.local/bin/teamproxy"),
                args: vec!["claude".to_string(), "server".to_string()],
                env: vec![
                    ("TEAMCLAUDE_PROVIDER".to_string(), "claude".to_string()),
                    ("TEAMCLAUDE_CONFIG".to_string(), value.to_string()),
                ],
                log_path: PathBuf::from("/Users/u/Library/Logs/teamproxy/claude.log"),
                stop_grace: Duration::from_secs(45),
            };
            let plist = launchd::render_plist(&config);
            assert_eq!(
                launchd::plist_env_value(&plist, SERVICE_CONFIG_ENV).as_deref(),
                Some(value),
                "{plist}"
            );
            assert_eq!(
                launchd::plist_env_value(&plist, "TEAMCLAUDE_PROVIDER").as_deref(),
                Some("claude")
            );
            assert_eq!(launchd::plist_env_value(&plist, "MISSING"), None);
            // `Label`/`StandardOutPath` keys outside the env dict never match.
            assert_eq!(launchd::plist_env_value(&plist, "Label"), None);
        }
        let no_env = launchd::render_plist(&ServiceConfig {
            pool: "codex".to_string(),
            label: "com.teamproxy.codex".to_string(),
            program: PathBuf::from("/bin/teamproxy"),
            args: Vec::new(),
            env: Vec::new(),
            log_path: PathBuf::from("/tmp/l.log"),
            stop_grace: Duration::from_secs(45),
        });
        assert_eq!(launchd::plist_env_value(&no_env, SERVICE_CONFIG_ENV), None);
    }

    #[test]
    fn plist_sets_a_private_umask_for_the_daemon() {
        let plist = launchd::render_plist(&ServiceConfig {
            pool: "claude".to_string(),
            label: "com.teamproxy.claude".to_string(),
            program: PathBuf::from("/bin/teamproxy"),
            args: vec!["server".to_string()],
            env: Vec::new(),
            log_path: PathBuf::from("/Users/u/Library/Logs/teamproxy/claude.log"),
            stop_grace: Duration::from_secs(45),
        });
        // 63 = 0o077: everything the job creates (incl. a recreated log) is owner-only.
        assert!(plist.contains("    <key>Umask</key>\n    <integer>63</integer>\n"), "{plist}");
        // Inside the top-level dict, not the environment dict.
        let umask = plist.find("<key>Umask</key>").unwrap();
        assert!(umask > plist.find("<key>KeepAlive</key>").unwrap());
        assert!(umask < plist.rfind("</dict>").unwrap());
    }

    /// launchd kills a stopped job after `ExitTimeOut` (20s without the key): the plist gives the
    /// server its whole stop grace, and stopping the service waits for exactly that long.
    #[test]
    fn plist_gives_the_server_its_stop_grace_before_launchd_kills_it() {
        let mut config = ServiceConfig {
            pool: "claude".to_string(),
            label: "com.teamproxy.claude".to_string(),
            program: PathBuf::from("/bin/teamproxy"),
            args: vec!["server".to_string()],
            env: vec![(SERVICE_CONFIG_ENV.to_string(), "/c.json".to_string())],
            log_path: PathBuf::from("/tmp/l.log"),
            stop_grace: Duration::from_secs(45),
        };
        let plist = launchd::render_plist(&config);
        assert!(plist.contains("    <key>ExitTimeOut</key>\n    <integer>45</integer>\n"), "{plist}");
        let key = plist.find("<key>ExitTimeOut</key>").unwrap();
        assert!(key > plist.find("<key>KeepAlive</key>").unwrap() && key < plist.rfind("</dict>").unwrap());
        assert_eq!(launchd::exit_wait(Some(&plist)), config.stop_grace);
        // Never shorter than asked for, and never `0` ("wait forever" to launchd).
        config.stop_grace = Duration::from_millis(1_500);
        assert_eq!(launchd::plist_exit_timeout_secs(&launchd::render_plist(&config)), Some(2));
        config.stop_grace = Duration::ZERO;
        assert_eq!(launchd::plist_exit_timeout_secs(&launchd::render_plist(&config)), Some(1));
    }

    #[test]
    fn restart_legacy_reports_only_the_agent_it_restarted() {
        use launchd::LaunchctlStep as S;
        let wait = |_: &LegacyService| Duration::from_secs(20);
        let build_plist = "/a/com.hyeongsu.teambuild.plist";
        let cursor_plist = "/a/com.hyeongsu.teamcursor.plist";
        // One running, one only loaded: the loaded one is booted out, the running one kickstarted.
        let olds = vec![
            legacy("com.hyeongsu.teambuild", Some(build_plist), true, None),
            legacy("com.hyeongsu.teamcursor", Some(cursor_plist), true, Some(5)),
        ];
        let steps = launchd::plan_restart_legacy(&olds, wait);
        assert_eq!(
            launchd::restarted_labels(&steps),
            vec!["com.hyeongsu.teamcursor".to_string()]
        );
        // Every label the plan touches, by contrast, includes the booted-out duplicate.
        assert_eq!(launchd::step_labels(&steps).len(), 2);
        // Bootstrapped from a plist: the kickstart after it counts.
        let stopped = vec![legacy("com.hyeongsu.teambuild", Some(build_plist), false, None)];
        assert_eq!(
            launchd::restarted_labels(&launchd::plan_restart_legacy(&stopped, wait)),
            vec!["com.hyeongsu.teambuild".to_string()]
        );
        // Only boot-outs: nothing restarted.
        let only_bootout = vec![
            S::Bootout { label: "x".into() },
            S::WaitExit { label: "x".into(), pid: 1, timeout: Duration::from_secs(1) },
        ];
        assert!(launchd::restarted_labels(&only_bootout).is_empty());
        assert!(launchd::restarted_labels(&[]).is_empty());
    }

    fn legacy(label: &str, plist: Option<&str>, loaded: bool, pid: Option<u32>) -> LegacyService {
        LegacyService {
            label: label.to_string(),
            path: plist.map(PathBuf::from),
            loaded,
            running: pid.is_some(),
            pid,
        }
    }

    #[test]
    fn plan_service_start_bootstraps_unloaded_plist_before_kickstart() {
        use launchd::LaunchctlStep as S;
        let plist = Path::new("/Users/u/Library/LaunchAgents/com.teamproxy.claude.plist");
        let kick = S::Kickstart { label: "com.teamproxy.claude".into(), restart: false };
        // Loaded: kickstart only.
        assert_eq!(
            launchd::plan_service_start("com.teamproxy.claude", true, plist, true).unwrap(),
            vec![kick.clone()]
        );
        // Unloaded (or disabled) plist: enable → bootstrap → kickstart.
        assert_eq!(
            launchd::plan_service_start("com.teamproxy.claude", false, plist, true).unwrap(),
            vec![
                S::Enable { label: "com.teamproxy.claude".into() },
                S::Bootstrap { plist: plist.to_path_buf() },
                kick,
            ]
        );
        // Not installed: error, no launchctl call.
        assert!(launchd::plan_service_start("com.teamproxy.claude", false, plist, false).is_err());
        assert_eq!(
            launchd::plan_service_stop("com.teamproxy.claude", true, None),
            vec![S::Bootout { label: "com.teamproxy.claude".into() }]
        );
        assert!(launchd::plan_service_stop("com.teamproxy.claude", false, None).is_empty());
    }

    #[test]
    fn plan_service_stop_waits_for_the_running_process_after_bootout() {
        use launchd::LaunchctlStep as S;
        let running = launchd::RunningJob { pid: 4242, exit_timeout: Duration::from_secs(30) };
        assert_eq!(
            launchd::plan_service_stop("com.teamproxy.claude", true, Some(running)),
            vec![
                S::Bootout { label: "com.teamproxy.claude".into() },
                S::WaitExit {
                    label: "com.teamproxy.claude".into(),
                    pid: 4242,
                    timeout: Duration::from_secs(30)
                },
            ]
        );
        // Not loaded: nothing to stop, even with a stale pid.
        assert!(launchd::plan_service_stop("com.teamproxy.claude", false, Some(running)).is_empty());
    }

    #[test]
    fn plan_service_uninstall_waits_for_running_process_before_removing_plist() {
        use launchd::{LaunchctlStep as S, RunningJob};
        let label = "com.teamproxy.claude";
        let plist = PathBuf::from("/Users/u/Library/LaunchAgents/com.teamproxy.claude.plist");
        assert_eq!(
            launchd::plan_service_uninstall(label, None, &plist),
            vec![
                S::Bootout { label: label.into() },
                S::RemovePlist { path: plist.clone() },
            ]
        );
        assert_eq!(
            launchd::plan_service_uninstall(
                label,
                Some(RunningJob { pid: 909, exit_timeout: Duration::from_secs(20) }),
                &plist
            ),
            vec![
                S::Bootout { label: label.into() },
                S::WaitExit { label: label.into(), pid: 909, timeout: Duration::from_secs(20) },
                S::RemovePlist { path: plist },
            ]
        );
    }

    #[test]
    fn plan_install_retires_legacy_then_bootouts_enables_bootstraps_and_undo_restores() {
        use launchd::LaunchctlStep as S;
        let agents = "/Users/u/Library/LaunchAgents";
        let backup_dir = Path::new("/Users/u/Library/Application Support/teamproxy/legacy-launchagents");
        let teambuild_plist = format!("{agents}/com.hyeongsu.teambuild.plist");
        let teamcursor_plist = format!("{agents}/com.hyeongsu.teamcursor.plist");
        let olds = vec![
            legacy("com.hyeongsu.teambuild", Some(&teambuild_plist), true, Some(812)),
            legacy("com.hyeongsu.teamcursor", Some(&teamcursor_plist), false, None),
        ];
        let retire = launchd::plan_retire_legacy(
            &olds,
            backup_dir,
            1_700_000_000,
            |svc| Duration::from_secs(if svc.label.ends_with("teambuild") { 45 } else { 20 }),
            |_| false,
        );
        let bak = |label: &str| backup_dir.join(format!("{label}.plist.teamproxy-legacy-bak-1700000000"));
        assert_eq!(
            retire.steps,
            vec![
                S::Bootout { label: "com.hyeongsu.teambuild".into() },
                S::WaitExit {
                    label: "com.hyeongsu.teambuild".into(),
                    pid: 812,
                    timeout: Duration::from_secs(45)
                },
                S::MovePlist {
                    label: "com.hyeongsu.teambuild".into(),
                    from: teambuild_plist.clone().into(),
                    to: bak("com.hyeongsu.teambuild"),
                },
                S::MovePlist {
                    label: "com.hyeongsu.teamcursor".into(),
                    from: teamcursor_plist.clone().into(),
                    to: bak("com.hyeongsu.teamcursor"),
                },
            ]
        );
        // Full undo (every step ran), last step first: plists home again; the one that was
        // loaded is bootstrapped again from its home path.
        let undo_teamcursor = S::MovePlist {
            label: "com.hyeongsu.teamcursor".into(),
            from: bak("com.hyeongsu.teamcursor"),
            to: teamcursor_plist.clone().into(),
        };
        let undo_teambuild_move = S::MovePlist {
            label: "com.hyeongsu.teambuild".into(),
            from: bak("com.hyeongsu.teambuild"),
            to: teambuild_plist.clone().into(),
        };
        let undo_teambuild_load = [
            S::Enable { label: "com.hyeongsu.teambuild".into() },
            S::Bootstrap { plist: teambuild_plist.clone().into() },
        ];
        let mut full = vec![undo_teamcursor.clone(), undo_teambuild_move.clone()];
        full.extend(undo_teambuild_load.clone());
        assert_eq!(retire.undo_after(retire.steps.len()), full);
        assert_eq!(retire.retired[0].path, Some(bak("com.hyeongsu.teambuild")));
        assert!(retire.retired.iter().all(|r| !r.loaded && !r.running && r.pid.is_none()));

        let own = PathBuf::from(format!("{agents}/com.teamproxy.cursor.plist"));
        let steps =
            launchd::plan_service_install(&retire, "com.teamproxy.cursor", &own, "<plist/>".into(), None);
        assert_eq!(&steps[..retire.steps.len()], &retire.steps[..], "legacy is retired first");
        assert_eq!(
            &steps[retire.steps.len()..],
            &[
                S::WritePlist { path: own.clone(), contents: "<plist/>".into(), mode: None },
                S::Bootout { label: "com.teamproxy.cursor".into() },
                S::Enable { label: "com.teamproxy.cursor".into() },
                S::Bootstrap { plist: own },
            ]
        );
    }

    #[test]
    fn retire_failure_part_way_undoes_only_the_steps_that_ran() {
        use launchd::LaunchctlStep as S;
        let teambuild_plist = PathBuf::from("/a/com.hyeongsu.teambuild.plist");
        let olds = vec![
            legacy("com.hyeongsu.teambuild", Some("/a/com.hyeongsu.teambuild.plist"), true, Some(812)),
            legacy("com.hyeongsu.teamcursor", Some("/a/com.hyeongsu.teamcursor.plist"), false, None),
        ];
        let retire =
            launchd::plan_retire_legacy(&olds, Path::new("/bak"), 7, |_| Duration::from_secs(20), |_| false);
        assert_eq!(retire.steps.len(), retire.step_undo.len());
        // steps: [Bootout teambuild, WaitExit teambuild, MovePlist teambuild, MovePlist teamcursor]
        // Bootout failed: nothing ran, nothing to undo.
        assert!(retire.undo_after(0).is_empty());
        // WaitExit failed (process still alive): only the bootout ran → bootstrap it back from home.
        assert_eq!(
            retire.undo_after(1),
            vec![
                S::Enable { label: "com.hyeongsu.teambuild".into() },
                S::Bootstrap { plist: teambuild_plist.clone() },
            ]
        );
        // teamcursor's move failed: teambuild's plist comes home first, then its job is reloaded;
        // teamcursor (never moved) is not touched.
        let undo = retire.undo_after(3);
        assert_eq!(
            undo,
            vec![
                S::MovePlist {
                    label: "com.hyeongsu.teambuild".into(),
                    from: PathBuf::from("/bak/com.hyeongsu.teambuild.plist.teamproxy-legacy-bak-7"),
                    to: teambuild_plist.clone(),
                },
                S::Enable { label: "com.hyeongsu.teambuild".into() },
                S::Bootstrap { plist: teambuild_plist },
            ]
        );
        assert!(!launchd::step_labels(&undo).contains(&"com.hyeongsu.teamcursor".to_string()));
        // Out-of-range counts are clamped.
        assert_eq!(retire.undo_after(99), retire.undo_after(retire.steps.len()));
        // A loaded legacy job without a plist on disk cannot be bootstrapped back.
        let no_plist = launchd::plan_retire_legacy(
            &[legacy("com.hyeongsu.teamgrok", None, true, None)],
            Path::new("/bak"),
            7,
            |_| Duration::from_secs(20),
            |_| false,
        );
        assert_eq!(no_plist.steps, vec![S::Bootout { label: "com.hyeongsu.teamgrok".into() }]);
        assert!(no_plist.undo_after(1).is_empty());
    }

    #[test]
    fn install_waits_for_own_old_process_and_rollback_removes_own_job_before_restoring_legacy() {
        use launchd::LaunchctlStep as S;
        let olds = vec![legacy(
            "com.hyeongsu.teamclaude",
            Some("/a/com.hyeongsu.teamclaude.plist"),
            true,
            Some(77),
        )];
        let retire =
            launchd::plan_retire_legacy(&olds, Path::new("/bak"), 9, |_| Duration::from_secs(20), |_| false);
        let own = PathBuf::from("/a/com.teamproxy.claude.plist");
        let running = launchd::RunningJob { pid: 500, exit_timeout: Duration::from_secs(5) };
        let steps =
            launchd::plan_service_install(&retire, "com.teamproxy.claude", &own, "<p/>".into(), Some(running));
        assert_eq!(
            &steps[retire.steps.len()..],
            &[
                S::WritePlist { path: own.clone(), contents: "<p/>".into(), mode: None },
                S::Bootout { label: "com.teamproxy.claude".into() },
                S::WaitExit {
                    label: "com.teamproxy.claude".into(),
                    pid: 500,
                    timeout: Duration::from_secs(5)
                },
                S::Enable { label: "com.teamproxy.claude".into() },
                S::Bootstrap { plist: own.clone() },
            ]
        );
        let rollback = launchd::plan_install_rollback(&retire, "com.teamproxy.claude", &own, None, None);
        assert_eq!(
            &rollback[..2],
            &[
                S::Bootout { label: "com.teamproxy.claude".into() },
                S::RemovePlist { path: own },
            ],
            "our half-installed job goes first, so it never loads next to the restored legacy agent"
        );
        assert_eq!(&rollback[2..], &retire.undo_after(retire.steps.len())[..]);
        assert!(matches!(rollback.last(), Some(S::Bootstrap { .. })));
    }

    #[test]
    fn plan_install_rollback_restores_existing_running_plist_with_bootstrap_and_kickstart() {
        use launchd::LaunchctlStep as S;
        let empty_retire =
            launchd::plan_retire_legacy(&[], Path::new("/bak"), 9, |_| Duration::from_secs(20), |_| false);
        let own = PathBuf::from("/a/com.teamproxy.claude.plist");
        let prev = launchd::ExistingServiceSnapshot {
            plist_bytes: b"<plist>old-running</plist>".to_vec(),
            mode: Some(0o644),
            was_loaded: true,
            was_running: true,
        };
        let rollback =
            launchd::plan_install_rollback(&empty_retire, "com.teamproxy.claude", &own, Some(&prev), None);
        assert_eq!(
            rollback,
            vec![
                S::Bootout { label: "com.teamproxy.claude".into() },
                S::WritePlist {
                    path: own.clone(),
                    contents: b"<plist>old-running</plist>".to_vec(),
                    mode: Some(0o644),
                },
                S::Bootstrap { plist: own },
                S::Kickstart { label: "com.teamproxy.claude".into(), restart: false },
            ]
        );
    }

    #[test]
    fn plan_install_rollback_restores_existing_stopped_plist_without_kickstart() {
        use launchd::LaunchctlStep as S;
        let empty_retire =
            launchd::plan_retire_legacy(&[], Path::new("/bak"), 9, |_| Duration::from_secs(20), |_| false);
        let own = PathBuf::from("/a/com.teamproxy.claude.plist");
        let raw_bytes = b"bplist00\x00\xffold-stopped".to_vec();
        let prev = launchd::ExistingServiceSnapshot {
            plist_bytes: raw_bytes.clone(),
            mode: Some(0o600),
            was_loaded: true,
            was_running: false,
        };
        let rollback =
            launchd::plan_install_rollback(&empty_retire, "com.teamproxy.claude", &own, Some(&prev), None);
        assert_eq!(
            rollback,
            vec![
                S::Bootout { label: "com.teamproxy.claude".into() },
                S::WritePlist { path: own.clone(), contents: raw_bytes, mode: Some(0o600) },
                S::Bootstrap { plist: own },
            ]
        );
    }

    #[test]
    fn plan_install_rollback_restores_unloaded_plist_without_bootstrap_or_kickstart() {
        use launchd::LaunchctlStep as S;
        let empty_retire =
            launchd::plan_retire_legacy(&[], Path::new("/bak"), 9, |_| Duration::from_secs(20), |_| false);
        let own = PathBuf::from("/a/com.teamproxy.claude.plist");
        let raw_bytes = b"<plist>booted-out-by-user</plist>".to_vec();
        let prev = launchd::ExistingServiceSnapshot {
            plist_bytes: raw_bytes.clone(),
            mode: Some(0o600),
            was_loaded: false,
            was_running: false,
        };
        let running = Some(launchd::RunningJob {
            pid: 9001,
            exit_timeout: Duration::from_secs(12),
        });
        let rollback =
            launchd::plan_install_rollback(&empty_retire, "com.teamproxy.claude", &own, Some(&prev), running);
        assert_eq!(
            rollback,
            vec![
                S::Bootout { label: "com.teamproxy.claude".into() },
                S::WaitExit {
                    label: "com.teamproxy.claude".into(),
                    pid: 9001,
                    timeout: Duration::from_secs(12),
                },
                S::WritePlist { path: own, contents: raw_bytes, mode: Some(0o600) },
            ]
        );
    }

    #[test]
    fn plan_install_rollback_removes_plist_when_no_previous_plist_existed() {
        use launchd::LaunchctlStep as S;
        let empty_retire =
            launchd::plan_retire_legacy(&[], Path::new("/bak"), 9, |_| Duration::from_secs(20), |_| false);
        let own = PathBuf::from("/a/com.teamproxy.claude.plist");
        let rollback =
            launchd::plan_install_rollback(&empty_retire, "com.teamproxy.claude", &own, None, None);
        assert_eq!(
            rollback,
            vec![
                S::Bootout { label: "com.teamproxy.claude".into() },
                S::RemovePlist { path: own },
            ]
        );
    }

    /// What an undo could not put back is named with where it lies now.
    #[test]
    fn install_undo_outcome_names_what_did_not_come_back_and_its_backup() {
        use launchd::LaunchctlStep as S;
        let olds = vec![
            legacy("com.hyeongsu.teambuild", Some("/a/com.hyeongsu.teambuild.plist"), true, None),
            legacy("com.hyeongsu.teamcursor", Some("/a/com.hyeongsu.teamcursor.plist"), false, None),
        ];
        let retire = |olds: &[LegacyService]| {
            launchd::plan_retire_legacy(olds, Path::new("/bak"), 9, |_| Duration::from_secs(20), |_| false)
        };
        let own = Some("com.teamproxy.cursor");
        let all = launchd::install_undo_outcome(own, &retire(&olds), Vec::new(), |_| false).unwrap();
        assert_eq!(all, ["com.teamproxy.cursor", "com.hyeongsu.teambuild", "com.hyeongsu.teamcursor"]);
        assert!(launchd::install_undo_outcome(None, &retire(&[]), Vec::new(), |_| false).unwrap().is_empty());

        // Only the backup that is still there is pointed at.
        let step = S::Bootstrap { plist: "/a/com.hyeongsu.teambuild.plist".into() };
        let failures = vec![format!("{}: launchctl bootstrap failed: 5", launchd::step_label(&step))];
        let stuck = Path::new("/bak/com.hyeongsu.teambuild.plist.teamproxy-legacy-bak-9");
        let err = launchd::install_undo_outcome(own, &retire(&olds), failures, |p| p == stuck).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "com.hyeongsu.teambuild: launchctl bootstrap failed: 5 (백업: com.hyeongsu.teambuild → {})",
                stuck.display()
            )
        );

        // Loaded without a plist: gone for good.
        let no_plist = [legacy("com.hyeongsu.teambuild", None, true, None)];
        let err = launchd::install_undo_outcome(None, &retire(&no_plist), Vec::new(), |_| false).unwrap_err();
        assert!(err.to_string().starts_with("com.hyeongsu.teambuild: 정의 파일"), "{err}");
    }

    #[test]
    fn plan_stop_legacy_only_boots_out_and_never_moves_plists() {
        use launchd::LaunchctlStep as S;
        let olds = vec![
            legacy("com.hyeongsu.teamclaude", Some("/a/com.hyeongsu.teamclaude.plist"), true, Some(77)),
            legacy("com.hyeongsu.teamcursor", Some("/a/com.hyeongsu.teamcursor.plist"), false, None),
        ];
        let steps = launchd::plan_stop_legacy(&olds, |_| Duration::from_secs(20));
        assert_eq!(
            steps,
            vec![
                S::Bootout { label: "com.hyeongsu.teamclaude".into() },
                S::WaitExit {
                    label: "com.hyeongsu.teamclaude".into(),
                    pid: 77,
                    timeout: Duration::from_secs(20)
                },
            ]
        );
        assert!(!steps.iter().any(|s| matches!(s, S::MovePlist { .. })));
        assert_eq!(launchd::step_labels(&steps), vec!["com.hyeongsu.teamclaude".to_string()]);
    }

    #[test]
    fn plan_restart_legacy_restarts_exactly_one_agent_per_pool() {
        use launchd::LaunchctlStep as S;
        let wait = |_: &LegacyService| Duration::from_secs(20);
        let build_plist = "/a/com.hyeongsu.teambuild.plist";
        let cursor_plist = "/a/com.hyeongsu.teamcursor.plist";

        // Running one wins; the other loaded agent is only booted out (and waited for) first.
        let olds = vec![
            legacy("com.hyeongsu.teambuild", Some(build_plist), true, None),
            legacy("com.hyeongsu.teamcursor", Some(cursor_plist), true, Some(5)),
        ];
        assert_eq!(
            launchd::plan_restart_legacy(&olds, wait),
            vec![
                S::Bootout { label: "com.hyeongsu.teambuild".into() },
                S::Kickstart { label: "com.hyeongsu.teamcursor".into(), restart: true },
            ]
        );

        // Two running (one crash-looping): the first running one is kept, the other is booted out
        // and waited for before the kickstart.
        let both = vec![
            legacy("com.hyeongsu.teambuild", Some(build_plist), true, Some(4)),
            legacy("com.hyeongsu.teamcursor", Some(cursor_plist), true, Some(5)),
        ];
        assert_eq!(
            launchd::plan_restart_legacy(&both, wait),
            vec![
                S::Bootout { label: "com.hyeongsu.teamcursor".into() },
                S::WaitExit {
                    label: "com.hyeongsu.teamcursor".into(),
                    pid: 5,
                    timeout: Duration::from_secs(20)
                },
                S::Kickstart { label: "com.hyeongsu.teambuild".into(), restart: true },
            ]
        );

        // Nothing running: a loaded agent beats one that only has a plist; the unloaded plist is
        // never enabled or bootstrapped.
        let loaded_vs_plist = vec![
            legacy("com.hyeongsu.teambuild", Some(build_plist), false, None),
            legacy("com.hyeongsu.teamcursor", None, true, None),
        ];
        assert_eq!(
            launchd::plan_restart_legacy(&loaded_vs_plist, wait),
            vec![S::Kickstart { label: "com.hyeongsu.teamcursor".into(), restart: true }]
        );

        // Nothing loaded: only the first plist is bootstrapped (no `enable`: a disabled agent stays
        // disabled) and kickstarted.
        let stopped = vec![
            legacy("com.hyeongsu.teambuild", Some(build_plist), false, None),
            legacy("com.hyeongsu.teamcursor", Some(cursor_plist), false, None),
        ];
        let steps = launchd::plan_restart_legacy(&stopped, wait);
        assert_eq!(
            steps,
            vec![
                S::Bootstrap { plist: build_plist.into() },
                S::Kickstart { label: "com.hyeongsu.teambuild".into(), restart: false },
            ]
        );
        assert!(!steps.iter().any(|s| matches!(s, S::Enable { .. })));

        assert!(launchd::plan_restart_legacy(&[legacy("x", None, false, None)], wait).is_empty());
        assert!(launchd::plan_restart_legacy(&[], wait).is_empty());
    }

    #[test]
    fn exit_wait_uses_plist_exit_timeout_else_launchd_default() {
        let with = "<dict>\n  <key>ExitTimeOut</key>\n  <integer>45</integer>\n</dict>";
        assert_eq!(launchd::plist_exit_timeout_secs(with), Some(45));
        assert_eq!(launchd::exit_wait(Some(with)), Duration::from_secs(45));
        let zero = "<key>ExitTimeOut</key><integer>0</integer>";
        assert_eq!(launchd::exit_wait(Some(zero)), Duration::from_secs(launchd::LAUNCHD_DEFAULT_EXIT_TIMEOUT_SECS));
        let none = "<dict><key>KeepAlive</key><true/></dict>";
        assert_eq!(launchd::exit_wait(Some(none)), Duration::from_secs(20));
        assert_eq!(launchd::exit_wait(None), Duration::from_secs(20));
        // ExitTimeOut key not followed by an integer is ignored.
        assert_eq!(launchd::plist_exit_timeout_secs("<key>ExitTimeOut</key><string>9</string><integer>3</integer>"), None);
    }

    #[test]
    fn service_labels_map_back_to_their_pool() {
        assert_eq!(launchd::pool_for_service_label("com.teamproxy.claude"), Some("claude"));
        assert_eq!(launchd::pool_for_service_label("kr.selvi.teamproxy.codex"), Some("codex"));
        assert_eq!(launchd::pool_for_service_label("com.hyeongsu.teamclaude"), Some("claude"));
        assert_eq!(launchd::pool_for_service_label("com.hyeongsu.teamcursor"), Some("cursor"));
        assert_eq!(launchd::pool_for_service_label("com.hyeongsu.teambuild"), Some("cursor"));
        assert_eq!(launchd::pool_for_service_label("com.teamproxy.gateway"), Some("gateway"));
        assert_eq!(launchd::pool_for_service_label("com.teamproxy.gui"), None);
    }

    #[test]
    fn legacy_services_are_found_by_launchd_entry_or_plist_and_skip_the_managed_label() {
        let entries = [
            launchd::LaunchctlEntry { pid: Some(812), label: "com.hyeongsu.teambuild".into() },
            launchd::LaunchctlEntry { pid: None, label: "com.teamproxy.cursor".into() },
        ];
        let plist_dir = PathBuf::from("/Users/u/Library/LaunchAgents");
        let plists = |label: &str| {
            (label == "com.hyeongsu.teamcursor").then(|| plist_dir.join(format!("{label}.plist")))
        };
        let found = launchd::legacy_services_from("cursor", None, &entries, plists);
        assert_eq!(
            found,
            vec![
                LegacyService {
                    label: "com.hyeongsu.teambuild".into(),
                    path: None,
                    loaded: true,
                    running: true,
                    pid: Some(812),
                },
                LegacyService {
                    label: "com.hyeongsu.teamcursor".into(),
                    path: Some(plist_dir.join("com.hyeongsu.teamcursor.plist")),
                    loaded: false,
                    running: false,
                    pid: None,
                },
            ]
        );
        let excluded =
            launchd::legacy_services_from("cursor", Some("com.hyeongsu.teambuild"), &entries, plists);
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].label, "com.hyeongsu.teamcursor");
        assert!(launchd::legacy_services_from("grok", None, &entries, |_| None).is_empty());

        assert_eq!(
            launchd::legacy_running_detail(&found).as_deref(),
            Some("legacy LaunchAgent running: com.hyeongsu.teambuild (pid 812)")
        );
        assert_eq!(launchd::legacy_running_detail(&excluded), None);
    }

    #[test]
    fn legacy_backup_path_never_overwrites_and_never_ends_in_plist() {
        let dir = Path::new("/backup");
        let first = launchd::legacy_backup_path(dir, "com.hyeongsu.teamclaude", 1700000000, |_| false);
        assert_eq!(
            first,
            dir.join("com.hyeongsu.teamclaude.plist.teamproxy-legacy-bak-1700000000")
        );
        let taken = [first.clone(), dir.join("com.hyeongsu.teamclaude.plist.teamproxy-legacy-bak-1700000000-1")];
        let third = launchd::legacy_backup_path(dir, "com.hyeongsu.teamclaude", 1700000000, |p| {
            taken.iter().any(|t| t == p)
        });
        assert_eq!(
            third,
            dir.join("com.hyeongsu.teamclaude.plist.teamproxy-legacy-bak-1700000000-2")
        );
        assert!(!third.to_string_lossy().ends_with(".plist"));
    }

    #[test]
    fn self_link_plan_unix_shape_keeps_a_real_binary_and_relinks_otherwise() {
        let dir = unique_test_dir("self-link-unix");
        let exe = dir.join("app").join("teamproxy");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"running").unwrap();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let link = bin.join("teamproxy");
        // Unix: the link and a real binary share one path.
        assert_eq!(plan_self_link_at(&exe, &link, &link), SelfLinkPlan::Create);
        assert!(!self_link_removable_at(&link, &link), "nothing there");
        assert_eq!(plan_self_link_at(&exe, &exe, &exe), SelfLinkPlan::AlreadyTarget);
        std::fs::write(&link, b"another copy").unwrap();
        assert_eq!(plan_self_link_at(&exe, &link, &link), SelfLinkPlan::KeepExistingBinary);
        assert!(!self_link_removable_at(&link, &link), "a real binary is never removable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn self_link_plan_windows_shape_uses_the_cmd_shim_and_never_shadows_an_exe() {
        let dir = unique_test_dir("self-link-win");
        let exe = dir.join("app").join("teamproxy.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"running").unwrap();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let binary = bin.join("teamproxy.exe");
        let shim = bin.join("teamproxy.cmd");
        assert_eq!(plan_self_link_at(&exe, &binary, &shim), SelfLinkPlan::Create);
        // An earlier shim is ours: rewritten on install, removable on uninstall.
        let rendered = windows_render::render_multicall_shim(&exe, "").unwrap();
        std::fs::write(&shim, rendered).unwrap();
        assert_eq!(plan_self_link_at(&exe, &binary, &shim), SelfLinkPlan::Create);
        assert!(self_link_removable_at(&binary, &shim));
        // The running binary installed straight into bin: leave it.
        assert_eq!(plan_self_link_at(&binary, &binary, &shim), SelfLinkPlan::AlreadyTarget);
        // A separate real teamproxy.exe there: kept, never shadowed by a new shim.
        std::fs::write(&binary, b"another copy").unwrap();
        assert_eq!(plan_self_link_at(&exe, &binary, &shim), SelfLinkPlan::KeepExistingBinary);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn self_link_protects_foreign_cmd_shim_from_overwrite_and_removal() {
        let dir = unique_test_dir("self-link-foreign-cmd");
        let exe = dir.join("app").join("teamproxy.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"running").unwrap();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let binary = bin.join("teamproxy.exe");
        let shim = bin.join("teamproxy.cmd");
        // Foreign .cmd batch file with the same name must not be treated as our shim.
        std::fs::write(&shim, "@echo off\r\necho unrelated tool\r\n").unwrap();
        assert!(!self_link_removable_at(&binary, &shim), "foreign .cmd must never be removable");
        assert_eq!(
            plan_self_link_at(&exe, &binary, &shim),
            SelfLinkPlan::KeepExistingBinary,
            "foreign .cmd must not be overwritten"
        );
        // Our rendered shim IS removable and replaceable.
        let ours = windows_render::render_multicall_shim(&exe, "").unwrap();
        std::fs::write(&shim, ours).unwrap();
        assert!(self_link_removable_at(&binary, &shim));
        assert_eq!(plan_self_link_at(&exe, &binary, &shim), SelfLinkPlan::Create);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_stale_self_shim_cleans_only_teamproxy_cmd_next_to_binary() {
        let dir = unique_test_dir("stale-self-shim");
        let exe = dir.join("app").join("teamproxy.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"running").unwrap();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let binary = bin.join("teamproxy.exe");
        let shim = bin.join("teamproxy.cmd");
        std::fs::write(&binary, b"existing real binary").unwrap();

        // No shim yet → no-op.
        assert!(!remove_stale_self_shim_at(&binary, &shim).unwrap());

        // Unix shape (same path for binary and link) → always no-op even if file exists.
        let unix_bin = bin.join("teamproxy");
        std::fs::write(&unix_bin, b"unix binary").unwrap();
        assert!(!remove_stale_self_shim_at(&unix_bin, &unix_bin).unwrap());
        assert!(unix_bin.is_file());

        // Foreign .cmd next to teamproxy.exe → untouched.
        std::fs::write(&shim, "@echo off\r\necho foreign\r\n").unwrap();
        assert!(!remove_stale_self_shim_at(&binary, &shim).unwrap());
        assert!(shim.is_file());

        // TeamProxy-owned stale .cmd next to teamproxy.exe → removed, real binary preserved.
        let rendered = windows_render::render_multicall_shim(&exe, "").unwrap();
        std::fs::write(&shim, rendered).unwrap();
        assert!(remove_stale_self_shim_at(&binary, &shim).unwrap());
        assert!(shim.symlink_metadata().is_err());
        assert_eq!(std::fs::read(&binary).unwrap(), b"existing real binary");
        // Calling public wrapper on empty dir never fails.
        assert!(!remove_stale_self_shim(&dir.join("empty")).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn self_link_paths_follow_this_os_multicall_layout() {
        let bin = Path::new("bin");
        assert_eq!(self_link_path(bin), imp::multicall_link_path(bin, SELF_LINK_NAME));
        assert_eq!(
            self_binary_path(bin),
            bin.join(format!("teamproxy{}", std::env::consts::EXE_SUFFIX))
        );
    }

    #[test]
    fn multicall_link_plan_refuses_self_and_target_replacement() {
        let dir = unique_test_dir("link-plan");
        let target = dir.join("teamproxy");
        std::fs::write(&target, b"bin").unwrap();
        assert!(plan_multicall_link(&dir.join("missing"), &dir.join("teamclaude")).is_err());
        assert_eq!(
            plan_multicall_link(&target, &target).unwrap(),
            ExistingLink::AlreadyTarget
        );
        assert_eq!(
            plan_multicall_link(&target, &dir.join("teamclaude")).unwrap(),
            ExistingLink::Absent
        );
        std::fs::write(dir.join("stale.cmd"), b"old shim").unwrap();
        assert_eq!(
            plan_multicall_link(&target, &dir.join("stale.cmd")).unwrap(),
            ExistingLink::Replace
        );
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
        use std::sync::Arc;
        let dir = unique_test_dir("notify");
        let primary = match acquire_single_instance_in(&dir, "tp-test-gui", true).unwrap() {
            SingleInstanceAcquisition::Primary(g) => g,
            SingleInstanceAcquisition::Secondary { .. } => panic!("expected primary"),
        };

        let (hit_tx, hits) = std::sync::mpsc::channel::<()>();
        primary.set_activation_handler(Arc::new(move || {
            let _ = hit_tx.send(());
        }));

        // Secondary launch with notify_existing=true must fail to become primary and notify primary.
        match acquire_single_instance_in(&dir, "tp-test-gui", true).unwrap() {
            SingleInstanceAcquisition::Primary(_) => panic!("duplicate launch must be blocked"),
            SingleInstanceAcquisition::Secondary { notified } => assert!(notified),
        }

        // The listener thread dispatches the callback.
        hits.recv_timeout(teamproxy_testkit::HANG_GUARD).expect("the primary was activated");

        // Secondary launch with notify_existing=false (--minimized) must NOT trigger activation.
        match acquire_single_instance_in(&dir, "tp-test-gui", false).unwrap() {
            SingleInstanceAcquisition::Primary(_) => panic!("minimized duplicate must be blocked"),
            SingleInstanceAcquisition::Secondary { notified } => assert!(!notified),
        }
        // No second activation can come (neither a repeat nor the minimized launch).
        assert!(hits.recv_timeout(teamproxy_testkit::NEVER_HAPPENS).is_err(), "activated more than once");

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

        // Delivered exactly once, whether the listener got to it before the handler (replayed on
        // registration) or after (dispatched live).
        let (hit_tx, hits) = std::sync::mpsc::channel::<()>();
        primary.set_activation_handler(Arc::new(move || {
            let _ = hit_tx.send(());
        }));
        hits.recv_timeout(teamproxy_testkit::HANG_GUARD).expect("the early activation was delivered");
        assert!(hits.recv_timeout(teamproxy_testkit::NEVER_HAPPENS).is_err(), "delivered twice");
        drop(primary);
        let _ = std::fs::remove_dir_all(&dir);

        // The replay itself: an activation the slot got before any handler runs inside
        // `set_handler`, once.
        let slot = ActivationSlot::new();
        slot.trigger();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        slot.set_handler(Arc::new(move || {
            calls_cb.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "replayed on registration");
        slot.set_handler(Arc::new(|| panic!("a delivered activation replayed again")));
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

#[cfg(test)]
mod installer_tests {
    use super::*;

    #[test]
    fn select_installer_interpreter_prefers_fixed_system_paths_over_path() {
        let user_bash = PathBuf::from("/Users/u/.local/bin/bash");
        let fixed_unix = vec![
            PathBuf::from("/bin/bash"),
            PathBuf::from("/usr/bin/bash"),
            PathBuf::from("/bin/sh"),
        ];
        // Fixed /bin/bash wins even when PATH contains a user-writable bash.
        assert_eq!(
            select_installer_interpreter(
                &fixed_unix,
                &["bash", "sh"],
                "/bin/sh",
                |p| p == Path::new("/bin/bash"),
                |_| Some(user_bash.clone()),
            ),
            PathBuf::from("/bin/bash")
        );
        // When /bin/bash is absent, fixed /bin/sh still wins over user-writable PATH bash.
        assert_eq!(
            select_installer_interpreter(
                &fixed_unix,
                &["bash", "sh"],
                "/bin/sh",
                |p| p == Path::new("/bin/sh"),
                |_| Some(user_bash.clone()),
            ),
            PathBuf::from("/bin/sh")
        );
        // Only when no fixed system path exists does PATH lookup kick in.
        assert_eq!(
            select_installer_interpreter(
                &fixed_unix,
                &["bash", "sh"],
                "/bin/sh",
                |_| false,
                |n| (n == "bash").then(|| user_bash.clone()),
            ),
            user_bash
        );
        // Windows: System32 WindowsPowerShell wins over user-writable PATH powershell/pwsh.
        let sys_ps = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        let user_ps = PathBuf::from(r"C:\Users\u\.local\bin\powershell.cmd");
        assert_eq!(
            select_installer_interpreter(
                std::slice::from_ref(&sys_ps),
                &["powershell", "pwsh"],
                "powershell.exe",
                |p| p == sys_ps.as_path(),
                |_| Some(user_ps.clone()),
            ),
            sys_ps
        );
        // Windows fallback to pwsh on PATH when System32 powershell.exe and PATH powershell are absent.
        let pwsh = PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe");
        assert_eq!(
            select_installer_interpreter(
                std::slice::from_ref(&sys_ps),
                &["powershell", "pwsh"],
                "powershell.exe",
                |_| false,
                |n| (n == "pwsh").then(|| pwsh.clone()),
            ),
            pwsh
        );
        // Final literal fallback when nothing matches.
        assert_eq!(
            select_installer_interpreter(&[], &["powershell", "pwsh"], "powershell.exe", |_| false, |_| None),
            PathBuf::from("powershell.exe")
        );
    }

    #[test]
    fn cleanup_stale_cli_install_dirs_removes_only_old_cli_install_dirs() {
        let dir = TempDirGuard(
            std::env::temp_dir().join(format!("tp-stale-cli-inst-{}-{}", std::process::id(), random_hex_suffix())),
        );
        std::fs::create_dir_all(&dir.0).unwrap();
        let stale = dir.0.join("cli-install-0123456789abcdef0123456789abcdef");
        let other = dir.0.join("codex-login-0123456789abcdef");
        let non_hex = dir.0.join("cli-install-user-notes");
        let plain_file = dir.0.join("cli-install-abcdef01");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("install.sh"), b"echo hi").unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&non_hex).unwrap();
        std::fs::write(&plain_file, b"file").unwrap();

        // Young directories (min_age = 1 hour) are kept.
        assert_eq!(cleanup_stale_cli_install_dirs(&dir.0, std::time::Duration::from_secs(3600)), 0);
        assert!(stale.is_dir());

        // With min_age = 0, only the matching cli-install-<hex> directory is removed.
        assert_eq!(cleanup_stale_cli_install_dirs(&dir.0, std::time::Duration::ZERO), 1);
        assert!(!stale.exists(), "stale cli-install-* dir must be removed");
        assert!(other.is_dir(), "unrelated codex-login-* dir must stay");
        assert!(non_hex.is_dir(), "non-hex cli-install-* dir must stay");
        assert!(plain_file.is_file(), "regular file must stay");
        // Missing parent is a quiet no-op.
        assert_eq!(cleanup_stale_cli_install_dirs(&dir.0.join("missing"), std::time::Duration::ZERO), 0);
    }
    use std::ffi::OsString;

    fn os(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs.iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect()
    }

    fn env_get(env: &[(OsString, OsString)], key: &str) -> Option<String> {
        env.iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.to_string_lossy().into_owned())
    }

    // ── candidates (no global env is touched: only the returned tails are checked) ──

    fn has_tail(list: &[PathBuf], tail: &[&str]) -> bool {
        let mut want = PathBuf::new();
        for (i, part) in tail.iter().enumerate() {
            if i + 1 == tail.len() {
                want.push(format!("{part}{}", std::env::consts::EXE_SUFFIX));
            } else {
                want.push(part);
            }
        }
        list.iter().any(|p| p.ends_with(&want))
    }

    #[test]
    fn cli_candidates_cover_the_official_installer_dirs() {
        let claude = default_claude_bin_candidates();
        assert!(has_tail(&claude, &[".local", "bin", "claude"]), "{claude:?}");

        let grok = default_grok_bin_candidates();
        assert!(grok[0].ends_with(Path::new("bin").join(format!("grok{}", std::env::consts::EXE_SUFFIX))));
        assert!(has_tail(&grok, &[".local", "bin", "grok"]), "{grok:?}");
        if std::env::var_os("GROK_HOME").is_none_or(|v| v.is_empty()) {
            assert!(has_tail(&grok[..1], &[".grok", "bin", "grok"]), "{grok:?}");
        }

        let cursor = default_cursor_bin_candidates();
        assert!(has_tail(&cursor, &["cursor-agent"]), "{cursor:?}");
        assert!(has_tail(&cursor, &["agent"]), "{cursor:?}");
        let first_agent = cursor.iter().position(|p| has_tail(std::slice::from_ref(p), &["agent"]));
        let first_cursor =
            cursor.iter().position(|p| has_tail(std::slice::from_ref(p), &["cursor-agent"]));
        assert!(first_cursor < first_agent, "cursor-agent is preferred over agent: {cursor:?}");

        let codex = default_codex_bin_candidates();
        assert!(has_tail(&codex, &[".local", "bin", "codex"]), "{codex:?}");
        let agy = default_agy_bin_candidates();
        assert!(!agy.is_empty());
    }

    // ── pure helpers ──

    #[test]
    fn installer_display_line_cuts_at_a_char_boundary_with_a_marker() {
        assert_eq!(installer_display_line(b"hello\r", false), "hello");
        assert_eq!(installer_display_line(b"", false), "");

        let long = vec![b'a'; INSTALLER_MAX_LINE_BYTES];
        let cut = installer_display_line(&long, true);
        assert!(cut.len() <= INSTALLER_MAX_LINE_BYTES);
        assert!(cut.ends_with(INSTALLER_CUT_MARKER));

        // 3-byte Hangul cut in the middle of a character: no replacement char, still bounded.
        let hangul = "가".repeat(INSTALLER_MAX_LINE_BYTES); // way over the cap
        let raw = &hangul.as_bytes()[..INSTALLER_MAX_LINE_BYTES]; // 4096 % 3 != 0 → split char
        let cut = installer_display_line(raw, true);
        assert!(cut.len() <= INSTALLER_MAX_LINE_BYTES);
        assert!(!cut.contains('\u{FFFD}'), "no dangling half character");
        assert!(cut.trim_end_matches(INSTALLER_CUT_MARKER).chars().all(|c| c == '가'));

        // Invalid bytes expand under lossy decoding but the line stays within the cap.
        let invalid = vec![0xFFu8; INSTALLER_MAX_LINE_BYTES];
        let shown = installer_display_line(&invalid, false);
        assert!(shown.len() <= INSTALLER_MAX_LINE_BYTES);
        assert!(shown.ends_with(INSTALLER_CUT_MARKER));
    }

    #[test]
    fn installer_child_env_scrubs_pool_vars_and_prepends_user_bin() {
        let path = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let mut inherited = os(&[
            ("TEAMCLAUDE_CONFIG", "/secret/pool.json"),
            ("teamclaude_provider", "codex"),
            ("KEEP", "inherited"),
            ("TERM", "xterm-256color"),
        ]);
        inherited.push(("PATH".into(), path));
        let extra = os(&[("TEAMCLAUDE_EXTRA", "x"), ("KEEP", "extra"), ("HOME", "/h")]);
        let bin = PathBuf::from("/h/.local/bin");
        let env = installer_child_env(inherited, &extra, std::slice::from_ref(&bin), false);

        assert!(
            env.iter().all(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("TEAMCLAUDE_")),
            "{env:?}"
        );
        assert_eq!(env_get(&env, "KEEP").as_deref(), Some("extra"));
        assert_eq!(env_get(&env, "HOME").as_deref(), Some("/h"));
        assert_eq!(env_get(&env, "NO_COLOR").as_deref(), Some("1"));
        assert_eq!(env_get(&env, "TERM").as_deref(), Some("dumb"));
        let dirs: Vec<PathBuf> =
            std::env::split_paths(&OsString::from(env_get(&env, "PATH").unwrap())).collect();
        assert_eq!(dirs, vec![bin.clone(), PathBuf::from("/usr/bin"), PathBuf::from("/bin")]);
        assert_eq!(env.iter().filter(|(k, _)| k == "PATH").count(), 1);

        // Already on PATH → not added twice.
        let again = installer_child_env(env.clone(), &[], std::slice::from_ref(&bin), false);
        let dirs: Vec<PathBuf> =
            std::env::split_paths(&OsString::from(env_get(&again, "PATH").unwrap())).collect();
        assert_eq!(dirs.iter().filter(|d| **d == bin).count(), 1);
    }

    #[test]
    fn installer_child_env_folds_name_case_where_the_os_does() {
        let inherited = os(&[("Path", "/a"), ("Keep", "1")]);
        let extra = os(&[("KEEP", "2")]);
        let env = installer_child_env(inherited, &extra, &[], true);
        let paths: Vec<_> = env.iter().filter(|(k, _)| k.eq_ignore_ascii_case("path")).collect();
        assert_eq!(paths.len(), 1, "{env:?}");
        let keeps: Vec<_> = env.iter().filter(|(k, _)| k.eq_ignore_ascii_case("keep")).collect();
        assert_eq!(keeps.len(), 1, "{env:?}");
        assert_eq!(keeps[0].1, "2");
    }

    #[test]
    fn installer_tail_without_omission_when_few_lines_were_dropped() {
        let mut sink = InstallerLineSink {
            lines: INSTALLER_MAX_LINES,
            ..InstallerLineSink::default()
        };
        let mut out = Vec::new();
        let mut on_line = |l: &str| out.push(l.to_string());
        for text in ["a", "b"] {
            sink.push(&InstallerRawLine { bytes: text.as_bytes().to_vec(), cut: false }, &mut on_line);
        }
        sink.finish(&mut on_line);
        assert!(sink.truncated);
        assert_eq!(out, vec!["a", "b"], "nothing omitted → no omission line");
        assert_eq!(sink.lines, INSTALLER_MAX_LINES + 2);
    }
}

#[cfg(test)]
mod self_update_tests {
    use super::*;
    use std::time::Duration;
    use UnsupportedInstallReason as R;

    /// A fresh, empty directory per test (removed by the guard).
    fn fresh_dir(tag: &str) -> TempDirGuard {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tp-selfupd-{tag}-{}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            random_hex_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDirGuard(dir)
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn facts(os: InstallOs, temp_dirs: &[&str], read_only_volume: bool, siblings: &[&str]) -> InstallFacts {
        InstallFacts {
            os,
            temp_dirs: temp_dirs.iter().map(PathBuf::from).collect(),
            read_only_volume,
            siblings: siblings.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn classify(exe: &str, f: &InstallFacts) -> SelfUpdateTarget {
        classify_self_update_target(Path::new(exe), "arm64", f)
    }

    #[test]
    fn classifier_marks_dev_builds_on_every_os() {
        let unsupported = SelfUpdateTarget::Unsupported(R::DevBuild);
        let mac = facts(InstallOs::Macos, &[], false, &[]);
        let linux = facts(InstallOs::Linux, &[], false, &[UNIX_CLI_NAME]);
        let win = facts(InstallOs::Windows, &[], false, &[WINDOWS_GUI_NAME]);
        assert_eq!(classify("/home/u/src/teamproxy/target/release/teamproxy", &linux), unsupported);
        assert_eq!(classify("/home/u/src/teamproxy/target/debug/deps/teamproxy-0a1b", &linux), unsupported);
        assert_eq!(classify("/Users/u/src/tp/target/debug/teamproxy-gui", &mac), unsupported);
        assert_eq!(
            classify("/Users/u/src/tp/target/aarch64-apple-darwin/release/TeamProxy.app/Contents/MacOS/teamproxy-gui", &mac),
            unsupported
        );
        assert_eq!(
            classify("C:/src/tp/target/x86_64-pc-windows-msvc/release/teamproxy-gui.exe", &win),
            unsupported
        );
        assert_eq!(classify("C:/src/tp/Target/Release/teamproxy-gui.exe", &win), unsupported, "Windows ignores case");
        // A folder merely named like cargo output is not a dev build.
        assert!(matches!(
            classify("/opt/target-app/release-notes/teamproxy", &linux),
            SelfUpdateTarget::LinuxStaticCli { .. }
        ));
        // The exe's own name never counts as a folder.
        assert!(matches!(classify("/opt/target/release", &linux), SelfUpdateTarget::LinuxStaticCli { .. }));
    }

    #[test]
    fn classifier_macos_rules() {
        let mac = facts(InstallOs::Macos, &["/private/var/folders/ab/cd/T", "/tmp"], false, &[]);
        assert_eq!(
            classify(
                "/private/var/folders/ab/cd/T/AppTranslocation/1F2E/d/TeamProxy.app/Contents/MacOS/teamproxy-gui",
                &mac
            ),
            SelfUpdateTarget::Unsupported(R::MacAppTranslocation),
            "translocation wins over the temp folder it lives in"
        );
        assert_eq!(
            classify("/Volumes/TeamProxy 2.0.20/TeamProxy.app/Contents/MacOS/teamproxy-gui", &mac),
            SelfUpdateTarget::Unsupported(R::ReadOnlyVolume)
        );
        let read_only = facts(InstallOs::Macos, &[], true, &[]);
        assert_eq!(
            classify("/Applications/TeamProxy.app/Contents/MacOS/teamproxy-gui", &read_only),
            SelfUpdateTarget::Unsupported(R::ReadOnlyVolume)
        );
        assert_eq!(classify("/tmp/x/teamproxy", &mac), SelfUpdateTarget::Unsupported(R::TempFolder));
        // `/var/folders/<a>/<b>/T` is temp even when `$TMPDIR` names another user's folder.
        let no_temp = facts(InstallOs::Macos, &[], false, &[]);
        for exe in ["/var/folders/zz/yy/T/dl/teamproxy", "/private/var/folders/zz/yy/T/TeamProxy.app/Contents/MacOS/teamproxy-gui"] {
            assert_eq!(classify(exe, &no_temp), SelfUpdateTarget::Unsupported(R::TempFolder), "{exe}");
        }
        // `/var/folders/<a>/<b>/C` (caches) is not the temp folder.
        assert!(matches!(classify("/var/folders/zz/yy/C/x/teamproxy", &no_temp), SelfUpdateTarget::UnixCliBinary { .. }));
        assert_eq!(
            classify("/Applications/TeamProxy.app/Contents/MacOS/teamproxy-gui", &mac),
            SelfUpdateTarget::MacosAppBundle { app_bundle: PathBuf::from("/Applications/TeamProxy.app"), arch: "arm64".into() }
        );
        assert_eq!(
            classify("/Users/u/Applications/TeamProxy.app/Contents/MacOS/teamproxy", &mac),
            SelfUpdateTarget::MacosAppBundle {
                app_bundle: PathBuf::from("/Users/u/Applications/TeamProxy.app"),
                arch: "arm64".into()
            }
        );
        assert_eq!(
            classify("/usr/local/bin/teamproxy", &mac),
            SelfUpdateTarget::UnixCliBinary { bin_path: PathBuf::from("/usr/local/bin/teamproxy"), arch: "arm64".into() }
        );
        // Not a bundle layout (`MacOS` not under `Contents`).
        assert!(matches!(
            classify("/Applications/TeamProxy.app/MacOS/teamproxy-gui", &mac),
            SelfUpdateTarget::UnixCliBinary { .. }
        ));
    }

    #[test]
    fn classifier_linux_rules() {
        let temp = facts(InstallOs::Linux, &["/tmp", "/run/user/1000/tmp"], false, &[UNIX_GUI_NAME, UNIX_CLI_NAME]);
        assert_eq!(classify("/tmp/TeamProxy-2.0.20-linux-x64/teamproxy-gui", &temp), SelfUpdateTarget::Unsupported(R::TempFolder));
        assert_eq!(classify("/run/user/1000/tmp/teamproxy", &temp), SelfUpdateTarget::Unsupported(R::TempFolder));
        // `/tmpfoo` is not under `/tmp`.
        assert!(matches!(classify("/tmpfoo/teamproxy", &temp), SelfUpdateTarget::LinuxDesktop { .. }));
        let desktop = facts(InstallOs::Linux, &["/tmp"], false, &[UNIX_GUI_NAME, UNIX_CLI_NAME]);
        let expected = SelfUpdateTarget::LinuxDesktop { install_dir: PathBuf::from("/opt/teamproxy"), arch: "arm64".into() };
        assert_eq!(classify("/opt/teamproxy/teamproxy", &desktop), expected);
        assert_eq!(classify("/opt/teamproxy/teamproxy-gui", &desktop), expected);
        let cli = facts(InstallOs::Linux, &["/tmp"], false, &[UNIX_CLI_NAME]);
        assert_eq!(
            classify("/home/u/.local/bin/teamproxy", &cli),
            SelfUpdateTarget::LinuxStaticCli { bin_path: PathBuf::from("/home/u/.local/bin/teamproxy"), arch: "arm64".into() }
        );
        // A temp dir without any named component (bad `TMPDIR=/`) never marks everything as temp.
        let bad = facts(InstallOs::Linux, &["/", ""], false, &[UNIX_CLI_NAME]);
        assert!(matches!(classify("/usr/bin/teamproxy", &bad), SelfUpdateTarget::LinuxStaticCli { .. }));
        assert_eq!(classify("", &cli), SelfUpdateTarget::Unsupported(R::Unknown));
    }

    #[test]
    fn classifier_blocks_homebrew_cellar_and_nix_store_paths() {
        let mac = facts(InstallOs::Macos, &["/tmp"], false, &[]);
        let linux = facts(InstallOs::Linux, &["/tmp"], false, &[UNIX_CLI_NAME]);
        for path in [
            "/opt/homebrew/Cellar/teamproxy/2.0.40/bin/teamproxy",
            "/usr/local/Cellar/teamproxy/2.0.40/bin/teamproxy",
            "/nix/store/0123456789-teamproxy-2.0.40/bin/teamproxy",
        ] {
            assert_eq!(
                classify(path, &mac),
                SelfUpdateTarget::Unsupported(R::ReadOnlyVolume),
                "macOS package manager path must be blocked: {path}"
            );
        }
        for path in [
            "/home/linuxbrew/.linuxbrew/Cellar/teamproxy/2.0.40/bin/teamproxy",
            "/nix/store/0123456789-teamproxy-2.0.40/bin/teamproxy",
        ] {
            assert_eq!(
                classify(path, &linux),
                SelfUpdateTarget::Unsupported(R::ReadOnlyVolume),
                "Linux package manager path must be blocked: {path}"
            );
        }
        // Sibling prefixes with extra characters are not matched.
        assert!(matches!(
            classify("/opt/homebrew/Cellar2/teamproxy", &mac),
            SelfUpdateTarget::UnixCliBinary { .. }
        ));
        assert!(matches!(
            classify("/nix/store2/teamproxy", &linux),
            SelfUpdateTarget::LinuxStaticCli { .. }
        ));
    }

    #[test]
    fn classifier_windows_rules() {
        let temp = facts(InstallOs::Windows, &["c:/users/u/appdata/local/temp"], false, &[WINDOWS_GUI_NAME, WINDOWS_CLI_NAME]);
        assert_eq!(
            classify("C:/Users/u/AppData/Local/Temp/Temp1_TeamProxy-2.0.20-windows-x64.zip/teamproxy-gui.exe", &temp),
            SelfUpdateTarget::Unsupported(R::TempFolder),
            "a double-clicked ZIP runs from %TEMP% (compared case-insensitively)"
        );
        assert_eq!(
            classify("C:/Apps/TeamProxy/teamproxy-gui.exe", &temp),
            SelfUpdateTarget::WindowsDesktop {
                install_dir: PathBuf::from("C:/Apps/TeamProxy"),
                has_gui: true,
                has_cli: true,
                arch: "arm64".into()
            }
        );
        let gui_only = facts(InstallOs::Windows, &[], false, &["TEAMPROXY-GUI.EXE"]);
        assert_eq!(
            classify("D:/TeamProxy/TeamProxy-GUI.exe", &gui_only),
            SelfUpdateTarget::WindowsDesktop {
                install_dir: PathBuf::from("D:/TeamProxy"),
                has_gui: true,
                has_cli: false,
                arch: "arm64".into()
            }
        );
    }

    #[test]
    fn standalone_cli_target_per_os() {
        let bin = Path::new("/home/u/.local/bin/teamproxy");
        assert_eq!(
            standalone_cli_target_for(InstallOs::Linux, bin, "x64"),
            SelfUpdateTarget::LinuxStaticCli { bin_path: bin.to_path_buf(), arch: "x64".into() }
        );
        assert_eq!(
            standalone_cli_target_for(InstallOs::Macos, bin, "arm64"),
            SelfUpdateTarget::UnixCliBinary { bin_path: bin.to_path_buf(), arch: "arm64".into() }
        );
        assert_eq!(
            standalone_cli_target_for(InstallOs::Windows, Path::new("C:/tp/teamproxy.exe"), "x64"),
            SelfUpdateTarget::WindowsDesktop {
                install_dir: PathBuf::from("C:/tp"),
                has_gui: false,
                has_cli: true,
                arch: "x64".into()
            }
        );
        assert_eq!(standalone_cli_target(bin, "x64"), standalone_cli_target_for(imp::INSTALL_OS, bin, "x64"));
    }

    /// Links, services and login autostart name an executable for good: not one from a disk image,
    /// an App Translocation or a temp folder. Package-managed and development builds stay put.
    #[test]
    fn only_lasting_executables_are_registrable() {
        let mac = facts(InstallOs::Macos, &["/tmp"], false, &[]);
        let linux = facts(InstallOs::Linux, &["/tmp"], false, &[]);
        let reason = |exe: &str, f: &InstallFacts| transient_reason_of(Path::new(exe), &classify(exe, f));
        let translocated = "/private/var/folders/a/b/T/AppTranslocation/1F2E/d/TeamProxy.app/Contents/MacOS/teamproxy-gui";
        for (exe, why) in [
            ("/Volumes/TeamProxy/TeamProxy.app/Contents/MacOS/teamproxy", R::ReadOnlyVolume),
            (translocated, R::MacAppTranslocation),
            ("/tmp/x/teamproxy", R::TempFolder),
        ] {
            assert_eq!(reason(exe, &mac), Some(why), "{exe}");
            assert!(check_registrable_reason(why).is_err(), "{exe}");
        }
        assert_eq!(reason("/Applications/TeamProxy.app/Contents/MacOS/teamproxy", &mac), None);
        assert_eq!(reason("/opt/homebrew/Cellar/teamproxy/2.0.45/bin/teamproxy", &mac), None);
        assert_eq!(reason("/usr/local/bin/teamproxy", &linux), None);
        assert_eq!(reason("/home/u/tp/target/debug/teamproxy", &linux), Some(R::DevBuild));
        assert!(check_registrable_reason(R::DevBuild).is_ok());

        let dir = fresh_dir("registrable");
        let exe = dir.0.join("teamproxy");
        write(&exe, b"bin");
        assert!(check_registrable_exe(&exe).unwrap_err().to_string().contains("임시 폴더"));
        // The same file where its folder is no temp folder: where the tests were built or run says nothing.
        let lasting = facts(imp::INSTALL_OS, &[], false, &[UNIX_CLI_NAME]);
        assert!(check_registrable_with(&exe, &lasting).is_ok());
        let replaced = exe.with_file_name("teamproxy-gui (deleted)");
        assert!(check_registrable_with(&replaced, &lasting).unwrap_err().to_string().contains("(deleted)"));
    }

    #[test]
    fn inspect_real_exe_in_temp_is_refused() {
        let dir = fresh_dir("inspect");
        let exe = dir.0.join(if imp::INSTALL_OS == InstallOs::Windows { WINDOWS_GUI_NAME } else { UNIX_CLI_NAME });
        write(&exe, b"bin");
        assert_eq!(inspect_self_update_target_for(&exe), SelfUpdateTarget::Unsupported(R::TempFolder));
        let target = inspect_self_update_target_for(&exe);
        assert_eq!(check_self_update_writable(&target).unwrap_err().kind, UpdateFailureKind::UnsupportedPath);
        assert_eq!(apply_staged_self_update(&target, &dir.0).unwrap_err().kind, UpdateFailureKind::UnsupportedPath);
        assert_eq!(listing(&dir.0).len(), 1, "nothing touched");
    }

    #[test]
    fn unsupported_targets_are_refused_with_guidance() {
        let staged = fresh_dir("unsupported");
        for reason in [R::TempFolder, R::MacAppTranslocation, R::ReadOnlyVolume, R::DevBuild, R::Unknown] {
            let target = SelfUpdateTarget::Unsupported(reason);
            let err = apply_staged_self_update(&target, &staged.0).unwrap_err();
            assert_eq!(err.kind, UpdateFailureKind::UnsupportedPath);
            assert_eq!(err.message, reason.guidance());
            assert_eq!(check_self_update_writable(&target).unwrap_err().kind, UpdateFailureKind::UnsupportedPath);
            assert!(relaunch_self_app(&target).is_err());
        }
        let cli = standalone_cli_target(&staged.0.join("teamproxy"), current_release_arch());
        assert!(relaunch_self_app(&cli).unwrap_err().to_string().contains("CLI"));
    }

    #[test]
    fn read_only_volume_guidance_covers_package_managers_and_distinguishes_normal_paths() {
        let guidance = R::ReadOnlyVolume.guidance();
        assert!(guidance.contains("읽기 전용 볼륨"), "guidance must mention read-only volume: {guidance}");
        assert!(guidance.contains("패키지 관리자"), "guidance must mention package manager: {guidance}");
        assert!(guidance.contains("Homebrew"), "guidance must mention Homebrew: {guidance}");
        assert!(guidance.contains("Nix"), "guidance must mention Nix: {guidance}");

        for managed in [
            "/opt/homebrew/Cellar/teamproxy/2.0.40/bin/teamproxy",
            "/usr/local/Cellar/teamproxy/2.0.40/bin/teamproxy",
            "/home/linuxbrew/.linuxbrew/Cellar/teamproxy/2.0.40/bin/teamproxy",
            "/nix/store/0123456789-teamproxy-2.0.40/bin/teamproxy",
        ] {
            assert!(is_package_manager_path(Path::new(managed)), "must detect package manager path: {managed}");
        }
        for unmanaged in [
            "/Applications/TeamProxy.app/Contents/MacOS/teamproxy-gui",
            "/Volumes/TeamProxy 2.0.40/TeamProxy.app/Contents/MacOS/teamproxy-gui",
            "/usr/local/bin/teamproxy",
            "/opt/homebrew/Cellar2/teamproxy",
            "/nix/store2/teamproxy",
        ] {
            assert!(!is_package_manager_path(Path::new(unmanaged)), "must not misclassify normal path: {unmanaged}");
        }
    }

    #[test]
    fn writable_probe_accepts_a_writable_folder_and_leaves_nothing() {
        let dir = fresh_dir("probe-ok");
        let bin = dir.0.join("teamproxy");
        write(&bin, b"old");
        check_self_update_writable(&standalone_cli_target(&bin, current_release_arch())).unwrap();
        assert_eq!(listing(&dir.0), vec!["teamproxy".to_string()]);
        // A missing desktop file is created by the swap, so it is not an error.
        check_self_update_writable(&SelfUpdateTarget::LinuxDesktop { install_dir: dir.0.clone(), arch: "x64".into() })
            .unwrap();
        assert_eq!(listing(&dir.0), vec!["teamproxy".to_string()]);
    }

    #[test]
    fn writable_probe_rejects_a_folder_it_cannot_create_files_in() {
        // The "folder" is a regular file: creating anything inside fails for every user, root too.
        let dir = fresh_dir("probe-bad");
        let not_a_dir = dir.0.join("blocker");
        write(&not_a_dir, b"x");
        let target = standalone_cli_target(&not_a_dir.join("teamproxy"), current_release_arch());
        let err = check_self_update_writable(&target).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Unwritable);
        assert!(err.message.contains("관리자 권한"), "{}", err.message);
        // Nothing to replace at all.
        let empty = SelfUpdateTarget::WindowsDesktop { install_dir: dir.0.clone(), has_gui: false, has_cli: false, arch: "x64".into() };
        assert_eq!(check_self_update_writable(&empty).unwrap_err().kind, UpdateFailureKind::Other);
    }

    #[test]
    fn leftover_names_match_only_what_a_swap_creates() {
        for name in [
            ".teamproxy.new-0123456789abcdef",
            ".teamproxy.new-1700000000-0123456789abcdef",
            ".teamproxy-gui.old-00ff",
            ".teamproxy-gui.old-1700000000-00ff",
            ".TeamProxy.app.stage-deadbeef",
            ".TeamProxy.app.stage-1700000000-deadbeef",
            ".teamproxy.probe-aa",
            ".teamproxy.probe-1700000000-aa",
            ".teamproxy.exe.new-1f",
            ".teamproxy.exe.new-1700000000-1f",
            "teamproxy.exe.old",
            "teamproxy-gui.exe.old",
            "teamproxy-gui.exe.old-abcdef01",
            "teamproxy-gui.exe.old-1700000000-abcdef01",
        ] {
            assert!(is_self_update_leftover(name), "{name}");
        }
        assert_eq!(
            parse_self_update_leftover(".teamproxy.old-1700000000-0123456789abcdef"),
            Some(Some(1_700_000_000))
        );
        assert_eq!(
            parse_self_update_leftover("teamproxy.exe.old-1700000000-deadbeef"),
            Some(Some(1_700_000_000))
        );
        assert_eq!(parse_self_update_leftover(".teamproxy.new-0123456789abcdef"), Some(None));
        assert_eq!(parse_self_update_leftover("teamproxy.exe.old"), Some(None));
        for name in [
            "teamproxy",
            "teamproxy.old",
            "teamproxy-gui.old",
            ".teamproxy.new-",
            ".teamproxy.new-xyz",
            ".teamproxy.new-1700000000-",
            ".teamproxy.new--0123",
            ".teamproxy.new-abc-0123",
            ".teamproxy.new-1700000000-0123-4567",
            ".teamproxy.backup-00",
            ".other.new-00",
            ".teamproxy-self-update.lock",
            "self-update-0123456789abcdef.lock",
            "teamproxy.exe",
            "teamproxy.exe.old.bak",
            "TeamProxy.app",
            "notes.txt",
        ] {
            assert!(!is_self_update_leftover(name), "{name}");
        }
    }

    #[test]
    fn leftover_cleanup_removes_only_old_enough_leftovers() {
        let dir = fresh_dir("cleanup");
        let keep = ["teamproxy", "teamproxy.exe", "teamproxy.old", "notes.txt"];
        for name in keep {
            write(&dir.0.join(name), b"keep");
        }
        write(&dir.0.join(".teamproxy.new-00aa"), b"tmp");
        write(&dir.0.join("teamproxy.exe.old"), b"old exe");
        write(&dir.0.join(".TeamProxy.app.stage-beef").join("Contents").join("Info.plist"), b"plist");
        // Young leftovers may belong to an update running right now: kept.
        cleanup_self_update_leftovers_in(&dir.0, Duration::from_secs(3600));
        assert_eq!(listing(&dir.0).len(), 7);
        cleanup_self_update_leftovers_in(&dir.0, Duration::ZERO);
        let mut expected: Vec<String> = keep.iter().map(|s| s.to_string()).collect();
        expected.sort();
        assert_eq!(listing(&dir.0), expected);
        // A missing folder is ignored.
        cleanup_self_update_leftovers_in(&dir.0.join("missing"), Duration::ZERO);
        // The public entry point never panics (it scans the test binary's own folder).
        cleanup_old_update_files();
    }

    /// A Windows swap killed between its two renames leaves no `teamproxy.exe`, only the `.old`
    /// originals: the cleanup puts the newest one back instead of deleting the last copy.
    #[test]
    fn leftover_cleanup_restores_the_original_of_a_swap_cut_short() {
        let dir = fresh_dir("cleanup-restore");
        let cli = dir.0.join(WINDOWS_CLI_NAME);
        let gui = dir.0.join(WINDOWS_GUI_NAME);
        let aged = |name: &str, body: &[u8], secs_ago: u64| {
            let path = dir.0.join(name);
            write(&path, body);
            let at = std::time::SystemTime::now() - Duration::from_secs(secs_ago);
            std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(at).unwrap();
        };
        // An earlier `.old` was still locked, so the interrupted swap moved its original beside it.
        aged("teamproxy.exe.old", b"older cli", 9000);
        aged("teamproxy.exe.old-1700000000-00ff", b"last cli", 5000);
        write(&gui, b"new gui");
        aged("teamproxy-gui.exe.old", b"old gui", 9000);

        cleanup_self_update_leftovers_in(&dir.0, Duration::from_secs(600));
        assert_eq!(std::fs::read(&cli).unwrap(), b"last cli");
        assert_eq!(std::fs::read(&gui).unwrap(), b"new gui", "a finished swap is left as it is");
        assert_eq!(listing(&dir.0), [WINDOWS_GUI_NAME, WINDOWS_CLI_NAME]);

        // Even one too young to delete is put back: with the folder's lock held no swap is running.
        std::fs::rename(&cli, dir.0.join("teamproxy.exe.old")).unwrap();
        cleanup_self_update_leftovers_in(&dir.0, Duration::from_secs(1 << 40));
        assert_eq!(std::fs::read(&cli).unwrap(), b"last cli");
    }

    #[test]
    fn leftover_cleanup_handles_custom_named_app_bundle_stage_and_old_dirs() {
        let dir = fresh_dir("cleanup-custom-app");
        let keep = [
            "MyTeamProxy.app",
            "MyTeamProxy.app.stage-12345",
            "MyTeamProxy.app.old-1700000000-abcdef01",
            "Safari.app",
            ".Safari.app.stage-deadbeef",
            "OtherApp.app.old-12345",
        ];
        for name in keep {
            write(&dir.0.join(name).join("Contents").join("Info.plist"), b"keep");
        }
        for leftover in [
            ".MyTeamProxy.app.stage-1700000000-deadbeef",
            ".MyTeamProxy.app.old-12345",
            ".TeamProxy 2.app.stage-beef",
        ] {
            assert!(is_self_update_leftover(leftover), "must match custom app leftover: {leftover}");
            write(&dir.0.join(leftover).join("Contents").join("Info.plist"), b"old");
        }
        assert!(!is_self_update_leftover(".Safari.app.stage-deadbeef"));
        assert!(!is_self_update_leftover("OtherApp.app.old-12345"));
        assert!(!is_self_update_leftover("MyTeamProxy.app.stage-12345"));
        assert!(!is_self_update_leftover("MyTeamProxy.app.old-1700000000-abcdef01"));

        cleanup_self_update_leftovers_in(&dir.0, Duration::ZERO);
        let mut expected: Vec<String> = keep.iter().map(|s| s.to_string()).collect();
        expected.sort();
        assert_eq!(listing(&dir.0), expected);

        // An arbitrarily renamed bundle passed via extra_names cleans only dot-prefixed leftovers
        // created by `sibling_update_path`, preserving dotless manual backups.
        let custom_dir = fresh_dir("cleanup-arbitrary-app");
        write(
            &custom_dir.0.join(".CustomLauncher.app.stage-1700000000-deadbeef").join("Info.plist"),
            b"stage",
        );
        write(
            &custom_dir.0.join(".CustomLauncher.app.old-12345").join("Info.plist"),
            b"old-dot",
        );
        write(
            &custom_dir.0.join("CustomLauncher.app.old-12345").join("Info.plist"),
            b"manual-backup",
        );
        write(&custom_dir.0.join("CustomLauncher.app").join("Info.plist"), b"live");
        cleanup_self_update_leftovers_in_with_extra(
            &custom_dir.0,
            Duration::ZERO,
            &["CustomLauncher.app"],
        );
        assert_eq!(
            listing(&custom_dir.0),
            vec!["CustomLauncher.app".to_string(), "CustomLauncher.app.old-12345".to_string()]
        );
    }

    #[test]
    fn leftover_cleanup_preserves_dotless_manual_app_backups() {
        let dir = fresh_dir("cleanup-dotless-manual-app-backups");
        let manual_backups = [
            "TeamProxy.app",
            "TeamProxy.app.old-1",
            "TeamProxy.app.stage-deadbeef",
            "MyTeamProxy.app.old-1700000000-abcdef01",
            "MyTeamProxy.app.stage-12345",
            "CustomLauncher.app",
            "CustomLauncher.app.old-12345",
        ];
        for name in manual_backups {
            assert!(
                parse_self_update_leftover_with_extra(name, &["CustomLauncher.app"]).is_none(),
                "dotless manual backup must never match leftover cleanup: {name}"
            );
            write(&dir.0.join(name).join("Contents").join("Info.plist"), b"manual-keep");
        }
        for dot_leftover in [
            ".MyTeamProxy.app.stage-1700000000-deadbeef",
            ".MyTeamProxy.app.old-12345",
            ".CustomLauncher.app.stage-1700000000-deadbeef",
            ".CustomLauncher.app.old-12345",
        ] {
            assert!(
                parse_self_update_leftover_with_extra(dot_leftover, &["CustomLauncher.app"]).is_some(),
                "dot-prefixed swap leftover must match: {dot_leftover}"
            );
            write(&dir.0.join(dot_leftover).join("Contents").join("Info.plist"), b"swap-leftover");
        }

        cleanup_self_update_leftovers_in_with_extra(&dir.0, Duration::ZERO, &["CustomLauncher.app"]);
        let mut expected: Vec<String> = manual_backups.iter().map(|s| s.to_string()).collect();
        expected.sort();
        assert_eq!(listing(&dir.0), expected);
    }

    #[test]
    fn leftover_cleanup_skips_directory_while_update_lock_is_held() {
        let dir = fresh_dir("cleanup-lock");
        let staged = fresh_dir("cleanup-lock-staged");
        let keep = dir.0.join("teamproxy");
        let legacy_leftover = dir.0.join(".teamproxy.new-00aa");
        let stamped_leftover = sibling_update_path(&keep, "old");
        write(&keep, b"keep");
        write(&legacy_leftover, b"tmp");
        write(&stamped_leftover, b"bak");
        write(&staged.0.join("teamproxy"), b"new");
        write(&staged.0.join("teamproxy.exe"), b"new");

        let guard = match try_acquire_self_update_lock(&dir.0).unwrap() {
            LockAcquireOutcome::Acquired(g) => g,
            LockAcquireOutcome::AlreadyLocked => panic!("first lock acquisition must succeed"),
        };
        assert!(matches!(
            try_acquire_self_update_lock(&dir.0).unwrap(),
            LockAcquireOutcome::AlreadyLocked
        ));

        // Concurrent self-update on the same folder is refused immediately while locked.
        let target = standalone_cli_target(&keep, current_release_arch());
        let err = apply_staged_self_update(&target, &staged.0).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Other);
        assert!(err.message.contains("다른 프로세스에서 이미 업데이트를 진행 중입니다"), "{}", err.message);

        // Even with min_age == ZERO, cleanup must not remove anything while the lock is held.
        cleanup_self_update_leftovers_in(&dir.0, Duration::ZERO);
        assert!(legacy_leftover.is_file());
        assert!(stamped_leftover.is_file());
        assert!(keep.is_file());

        // Once the lock is dropped, cleanup removes the leftovers and keeps the real binary.
        drop(guard);
        cleanup_self_update_leftovers_in(&dir.0, Duration::ZERO);
        assert!(!legacy_leftover.exists());
        assert!(!stamped_leftover.exists());
        assert_eq!(listing(&dir.0), vec!["teamproxy".to_string()]);
    }

    #[test]
    fn self_update_lock_dir_uses_temp_for_temp_targets_and_config_dir_otherwise() {
        let temp_target = fresh_dir("lock-dir-temp");
        assert!(is_dir_under_temp(&temp_target.0));
        assert!(!is_dir_under_temp(Path::new("/Applications")));
        assert_eq!(
            resolve_self_update_lock_dir(true, Path::new("/tmp"), Path::new("/home/u/.config")),
            PathBuf::from("/tmp/tp-selfupd-locks")
        );
        assert_eq!(
            resolve_self_update_lock_dir(false, Path::new("/tmp"), Path::new("/home/u/.config")),
            PathBuf::from("/home/u/.config/teamproxy/locks")
        );
        // Same fixed temp lock folder (no PID suffix) is shared across processes, while real
        // install paths resolve to the config locks folder without a `cfg!(test)` bypass.
        assert_eq!(
            self_update_lock_dir_for(&temp_target.0),
            std::env::temp_dir().join("tp-selfupd-locks")
        );
        assert_eq!(
            self_update_lock_dir_for(Path::new("/Applications")),
            default_config_dir().join("teamproxy").join("locks")
        );
    }

    #[test]
    fn private_lock_file_is_exclusive_per_handle_and_never_followed_through_a_symlink() {
        let dir = fresh_dir("private-lock");
        let lock = dir.0.join("run.lock");
        let held = try_lock_private_file(&lock).unwrap().expect("first handle takes the lock");
        assert!(try_lock_private_file(&lock).unwrap().is_none(), "a second handle is refused while held");
        drop(held);
        assert!(try_lock_private_file(&lock).unwrap().is_some(), "closing the handle releases it");

        // A symlink at the lock path is refused; the file it points to keeps its mode and bytes.
        let target = dir.0.join("user-file");
        write(&target, b"user bytes");
        let before = std::fs::metadata(&target).unwrap().permissions();
        let link = create_multicall_link(&target, &dir.0, "linked.lock").unwrap();
        if link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            let err = try_lock_private_file(&link).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }
        assert_eq!(std::fs::metadata(&target).unwrap().permissions(), before);
        assert_eq!(std::fs::read(&target).unwrap(), b"user bytes");
    }

    #[test]
    fn private_lock_file_drop_unlocks_even_with_cloned_fd() {
        let dir = fresh_dir("private-lock-dup");
        let lock = dir.0.join("run.lock");
        let held = try_lock_private_file(&lock).unwrap().expect("first handle takes the lock");
        // Hold a cloned handle to the same open file description (simulating a child in the
        // fork-to-exec window) across Drop: without explicit unlock(), flock stays held.
        let dup = held.file.try_clone().unwrap();
        drop(held);
        assert!(
            try_lock_private_file(&lock).unwrap().is_some(),
            "Drop must unlock the open file description even while a cloned fd stays open"
        );
        drop(dup);
    }

    #[test]
    fn leftover_cleanup_protects_fresh_hard_link_backup_despite_old_mtime() {
        let dir = fresh_dir("cleanup-hardlink-age");
        let orig = dir.0.join("teamproxy");
        write(&orig, b"old binary bytes");
        let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&orig)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();

        // Hard-link backup inherits the 2-hour-old mtime from `orig`, but its name embeds now.
        let fresh_backup = sibling_update_path(&orig, "old");
        std::fs::hard_link(&orig, &fresh_backup).unwrap();
        let backup_mtime = std::fs::symlink_metadata(&fresh_backup).unwrap().modified().unwrap();
        assert!(
            std::time::SystemTime::now().duration_since(backup_mtime).unwrap_or_default()
                >= Duration::from_secs(3600),
            "hard_link must keep the old mtime so this test actually exercises filename timestamp protection"
        );

        // An actually-old timestamped leftover (even with a brand-new mtime) IS cleaned up.
        let stale_ts = current_unix_secs().saturating_sub(7200);
        let stale_backup = dir.0.join(format!(".teamproxy.old-{stale_ts}-deadbeef01234567"));
        write(&stale_backup, b"stale");

        cleanup_self_update_leftovers_in(&dir.0, Duration::from_secs(3600));
        assert!(fresh_backup.is_file(), "fresh hard_link backup must be protected by its creation timestamp");
        assert!(!stale_backup.exists(), "genuinely old timestamped leftover must be removed");

        cleanup_self_update_leftovers_in(&dir.0, Duration::ZERO);
        assert!(!fresh_backup.exists());
        assert_eq!(listing(&dir.0), vec!["teamproxy".to_string()]);
    }

    #[test]
    fn codesign_team_must_be_suyalabs_only() {
        let ok = "Executable=/x/TeamProxy.app/Contents/MacOS/teamproxy-gui\n\
                  Authority=Developer ID Application: Hyeongsu Kim (9LNWS9X5P2)\n\
                  TeamIdentifier=9LNWS9X5P2\n";
        assert!(verify_suyalabs_team_identifier(ok).is_ok());
        for bad in [
            "TeamIdentifier=22SPZTUMWM\n",
            "TeamIdentifier=9LNWS9X5P2\nAuthority=Developer ID Application: X (22SPZTUMWM)\n",
            "TeamIdentifier=not set\n",
            "Signature=adhoc\n",
            "",
            "TeamIdentifier=9LNWS9X5P2\nTeamIdentifier=ABCDE12345\n",
        ] {
            let err = verify_suyalabs_team_identifier(bad).unwrap_err();
            assert_eq!(err.kind, UpdateFailureKind::Security, "{bad:?}");
        }
    }

    // --- Unix replace rollback (pure std; checked on every host) -------------------------------

    #[test]
    fn unix_replace_failing_to_stage_the_second_copy_removes_the_first() {
        // The second destination's folder is a regular file: its temp cannot be created (root too).
        let install = fresh_dir("unix-stage-fail");
        let staged = fresh_dir("unix-stage-fail-staged");
        write(&install.0.join("teamproxy"), b"old cli");
        write(&install.0.join("blocker"), b"not a dir");
        write(&staged.0.join("teamproxy"), b"new cli");
        write(&staged.0.join("teamproxy-gui"), b"new gui");
        let pairs = vec![
            (staged.0.join("teamproxy"), install.0.join("teamproxy")),
            (staged.0.join("teamproxy-gui"), install.0.join("blocker").join("teamproxy-gui")),
        ];
        let err = replace_unix_binaries_with(&pairs, &|a, b| std::fs::rename(a, b)).unwrap_err();
        assert_ne!(err.kind, UpdateFailureKind::Security);
        assert_eq!(std::fs::read(install.0.join("teamproxy")).unwrap(), b"old cli");
        assert_eq!(listing(&install.0), vec!["blocker", "teamproxy"], "first temp cleaned up");
    }

    #[test]
    fn unix_replace_failing_midway_restores_every_original() {
        let install = fresh_dir("unix-rollback");
        let staged = fresh_dir("unix-rollback-staged");
        write(&install.0.join("teamproxy"), b"old cli");
        write(&install.0.join("teamproxy-gui"), b"old gui");
        write(&staged.0.join("teamproxy"), b"new cli");
        write(&staged.0.join("teamproxy-gui"), b"new gui");
        write(&staged.0.join("teamproxy-extra"), b"new extra");
        let pairs = vec![
            (staged.0.join("teamproxy"), install.0.join("teamproxy")),
            // No original: rolled back by removing the new file again.
            (staged.0.join("teamproxy-extra"), install.0.join("teamproxy-extra")),
            (staged.0.join("teamproxy-gui"), install.0.join("teamproxy-gui")),
        ];
        let gui = install.0.join("teamproxy-gui");
        let fail_gui = |from: &Path, to: &Path| {
            if to == gui.as_path() {
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "injected"))
            } else {
                std::fs::rename(from, to)
            }
        };
        let err = replace_unix_binaries_with(&pairs, &fail_gui).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Unwritable);
        assert_eq!(std::fs::read(install.0.join("teamproxy")).unwrap(), b"old cli");
        assert_eq!(std::fs::read(&gui).unwrap(), b"old gui");
        assert_eq!(listing(&install.0), vec!["teamproxy", "teamproxy-gui"], "no temp, backup or new file left");
    }

    // --- Windows swap (pure std; checked on every host) ------------------------------------------

    fn windows_install(tag: &str) -> (TempDirGuard, TempDirGuard) {
        let install = fresh_dir(tag);
        let staged = fresh_dir(&format!("{tag}-staged"));
        write(&install.0.join(WINDOWS_GUI_NAME), b"old gui");
        write(&install.0.join(WINDOWS_CLI_NAME), b"old cli");
        write(&install.0.join("README.txt"), b"readme");
        write(&staged.0.join(WINDOWS_GUI_NAME), b"new gui");
        write(&staged.0.join(WINDOWS_CLI_NAME), b"new cli");
        (install, staged)
    }

    #[test]
    fn windows_swap_moves_originals_aside_and_new_copies_in() {
        let (install, staged) = windows_install("win-ok");
        let names = windows_desktop_file_names(true, true);
        assert_eq!(names, vec![WINDOWS_GUI_NAME, WINDOWS_CLI_NAME]);
        let replaced =
            swap_windows_binaries_with(&install.0, &staged.0, &names, &|a, b| std::fs::rename(a, b)).unwrap();
        assert_eq!(replaced, vec![install.0.join(WINDOWS_GUI_NAME), install.0.join(WINDOWS_CLI_NAME)]);
        assert_eq!(std::fs::read(install.0.join(WINDOWS_GUI_NAME)).unwrap(), b"new gui");
        assert_eq!(std::fs::read(install.0.join(WINDOWS_CLI_NAME)).unwrap(), b"new cli");
        // Not running here, so the `.old` copies could be removed right away.
        assert_eq!(listing(&install.0), vec!["README.txt", WINDOWS_GUI_NAME, WINDOWS_CLI_NAME]);
    }

    #[test]
    fn windows_swap_failing_on_the_second_file_rolls_both_back() {
        let (install, staged) = windows_install("win-rollback");
        let cli = install.0.join(WINDOWS_CLI_NAME);
        let calls = std::sync::Mutex::new(Vec::new());
        let fail_new_cli = |from: &Path, to: &Path| {
            calls.lock().unwrap().push((from.to_path_buf(), to.to_path_buf()));
            let from_temp = from.file_name().unwrap().to_string_lossy().contains(".new-");
            if to == cli.as_path() && from_temp {
                Err(std::io::Error::other("sharing violation (injected)"))
            } else {
                std::fs::rename(from, to)
            }
        };
        let names = windows_desktop_file_names(true, true);
        let err = swap_windows_binaries_with(&install.0, &staged.0, &names, &fail_new_cli).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Other);
        assert_eq!(std::fs::read(install.0.join(WINDOWS_GUI_NAME)).unwrap(), b"old gui");
        assert_eq!(std::fs::read(&cli).unwrap(), b"old cli");
        assert_eq!(listing(&install.0), vec!["README.txt", WINDOWS_GUI_NAME, WINDOWS_CLI_NAME]);
        // gui→old, new→gui, cli→old, new→cli (fails), then old→cli and old→gui put back.
        assert_eq!(calls.lock().unwrap().len(), 6);
    }

    #[test]
    fn windows_swap_steps_around_a_still_locked_old_file() {
        let (install, staged) = windows_install("win-locked-old");
        // An earlier `.old` that cannot be removed (stand-in for a still-running old exe).
        let stuck = install.0.join(format!("{WINDOWS_CLI_NAME}.old"));
        write(&stuck.join("busy"), b"x");
        let names = windows_desktop_file_names(false, true);
        swap_windows_binaries_with(&install.0, &staged.0, &names, &|a, b| std::fs::rename(a, b)).unwrap();
        assert_eq!(std::fs::read(install.0.join(WINDOWS_CLI_NAME)).unwrap(), b"new cli");
        assert_eq!(std::fs::read(install.0.join(WINDOWS_GUI_NAME)).unwrap(), b"old gui", "not selected");
        assert!(stuck.join("busy").is_file(), "the locked .old is left alone");
        assert_eq!(listing(&install.0).len(), 4);
    }

    #[test]
    fn windows_swap_refuses_missing_staged_files_and_empty_selection() {
        let (install, staged) = windows_install("win-missing");
        std::fs::remove_file(staged.0.join(WINDOWS_CLI_NAME)).unwrap();
        let names = windows_desktop_file_names(true, true);
        let rename = |a: &Path, b: &Path| std::fs::rename(a, b);
        let err = swap_windows_binaries_with(&install.0, &staged.0, &names, &rename).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Other);
        assert_eq!(std::fs::read(install.0.join(WINDOWS_GUI_NAME)).unwrap(), b"old gui");
        assert_eq!(listing(&install.0), vec!["README.txt", WINDOWS_GUI_NAME, WINDOWS_CLI_NAME]);
        let err = swap_windows_binaries_with(&install.0, &staged.0, &[], &rename).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Other);
    }

    #[test]
    fn parse_ps_eww_and_proc_environ_extract_requested_supervision_keys() {
        let keys = ["TEAMPROXY_SUPERVISED", "TEAMPROXY_DAEMON_CHILD", "XPC_SERVICE_NAME"];
        let ps_out = "/Users/u/.local/bin/teamclaude server HOME=/Users/u PATH=/usr/bin TEAMPROXY_SUPERVISED=1 XPC_SERVICE_NAME=com.hyeongsu.teamclaude\n";
        let got = parse_ps_eww_env_values(ps_out, &keys);
        assert_eq!(
            got,
            vec![
                ("TEAMPROXY_SUPERVISED".to_string(), "1".to_string()),
                ("XPC_SERVICE_NAME".to_string(), "com.hyeongsu.teamclaude".to_string()),
            ]
        );
        // Later env value wins over an earlier argv token.
        let dup = "cmd TEAMPROXY_SUPERVISED=0 HOME=/u TEAMPROXY_SUPERVISED=1";
        assert_eq!(
            parse_ps_eww_env_values(dup, &keys),
            vec![("TEAMPROXY_SUPERVISED".to_string(), "1".to_string())]
        );

        let environ = b"HOME=/home/u\0TEAMPROXY_DAEMON_CHILD=1\0TEAMPROXY_SUPERVISED=1\0";
        assert_eq!(
            parse_proc_environ_values(environ, &keys),
            vec![
                ("TEAMPROXY_DAEMON_CHILD".to_string(), "1".to_string()),
                ("TEAMPROXY_SUPERVISED".to_string(), "1".to_string()),
            ]
        );
    }

    #[test]
    fn walk_descendant_detects_wrapper_chains_and_stops_at_root_or_cycles() {
        let parents = |pid| match pid {
            300 => Some(200),
            200 => Some(100),
            100 => Some(1),
            400 => Some(401),
            401 => Some(400),
            _ => None,
        };
        assert!(walk_descendant(300, 200, parents));
        assert!(walk_descendant(300, 100, parents));
        assert!(!walk_descendant(300, 300, parents));
        assert!(!walk_descendant(300, 999, parents));
        assert!(!walk_descendant(400, 100, parents));
        assert!(!walk_descendant(0, 100, parents));
    }

    #[test]
    fn platform_lib_keeps_os_cfg_branches_only_on_imp_module_declarations() {
        let src = include_str!("lib.rs");
        let cfg_prefix = concat!("#[", "cfg(");
        let mut violations = Vec::new();
        for (idx, line) in src.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if trimmed.contains(cfg_prefix)
                && (trimmed.contains("target_os")
                    || trimmed.contains("unix")
                    || trimmed.contains("windows"))
            {
                let next = src.lines().nth(idx + 1).map(str::trim).unwrap_or("");
                if !next.starts_with("#[path =") && !next.starts_with("mod ") {
                    violations.push(format!("line {}: {}", idx + 1, trimmed));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "OS cfg outside imp module declarations in platform/src/lib.rs: {violations:?}"
        );
    }

    #[test]
    fn strip_windows_verbatim_and_normalized_prefix_handle_drive_unc_and_posix() {
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\C:\Users\Alice\teamproxy.exe")),
            PathBuf::from(r"C:\Users\Alice\teamproxy.exe")
        );
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\UNC\files\share\teamproxy.exe")),
            PathBuf::from(r"\\files\share\teamproxy.exe")
        );
        assert_eq!(
            strip_windows_verbatim(Path::new("/usr/local/bin/teamproxy")),
            PathBuf::from("/usr/local/bin/teamproxy")
        );
        assert!(normalized_path_starts_with(
            Path::new(r"\\?\c:\Users\Alice\teamproxy\teamproxy.exe"),
            Path::new(r"C:\Users\alice\teamproxy")
        ));
        assert!(!normalized_path_starts_with(
            Path::new(r"C:\Users\Alice\teamproxy2\teamproxy.exe"),
            Path::new(r"C:\Users\Alice\teamproxy")
        ));
        assert!(normalized_path_starts_with(
            Path::new("/Applications/TeamProxy.app/Contents/MacOS/teamproxy"),
            Path::new("/Applications/TeamProxy.app")
        ));
    }

    #[test]
    fn kill_process_tree_stops_spawned_grandchild_holding_pipe() {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 60 & echo $!; wait"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        configure_isolated_process_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id();
        let mut stdout = child.stdout.take().unwrap();
        let mut buf = [0u8; 64];
        let n = std::io::Read::read(&mut stdout, &mut buf).unwrap();
        let grandchild_pid: u32 = String::from_utf8_lossy(&buf[..n])
            .lines()
            .next()
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(is_process_alive(grandchild_pid));

        kill_process_tree(pid);
        let _ = child.wait();
        teamproxy_testkit::wait_until_blocking("grandchild exits after kill_process_tree", || {
            !is_process_alive(grandchild_pid)
        });
    }
}
