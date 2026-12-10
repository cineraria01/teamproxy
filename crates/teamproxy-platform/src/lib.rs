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
    /// Registered with the OS service manager (e.g. present in `launchctl list`).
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

/// Pure `launchctl list` / legacy-LaunchAgent logic. Built for macOS and for tests on every OS,
/// so the parsing is checked by the Linux/Windows verification too.
#[cfg(any(target_os = "macos", test))]
pub(crate) mod launchd {
    use super::{legacy_service_labels, LegacyService, ServiceConfig};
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
    <integer>10</integer>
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

    /// Pool keys that own a service (see [`legacy_service_labels`]).
    const SERVICE_POOLS: [&str; 6] = ["claude", "codex", "agy", "grok", "cursor", "gateway"];

    /// One row of `launchctl list` (`PID\tStatus\tLabel`, PID `-` when not running).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct LaunchctlEntry {
        pub(crate) pid: Option<u32>,
        pub(crate) label: String,
    }

    pub(crate) fn parse_launchctl_list(stdout: &str) -> Vec<LaunchctlEntry> {
        let mut out = Vec::new();
        for line in stdout.lines() {
            let cols: Vec<&str> = if line.contains('\t') {
                line.splitn(3, '\t').map(str::trim).collect()
            } else {
                line.split_whitespace().collect()
            };
            if cols.len() < 3 || cols[2].is_empty() {
                continue;
            }
            // Header row: `PID Status Label`.
            if cols[0] == "PID" && cols[2] == "Label" {
                continue;
            }
            let pid = cols[0].parse::<u32>().ok().filter(|&p| p > 0);
            if pid.is_none() && cols[0] != "-" {
                continue;
            }
            out.push(LaunchctlEntry {
                pid,
                label: cols[2].to_string(),
            });
        }
        out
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
        /// Write the service plist (atomically).
        WritePlist { path: PathBuf, contents: String },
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

    /// A job's live process as `launchctl list` shows it, with how long to wait for it to exit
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
        steps.push(S::WritePlist { path: plist.to_path_buf(), contents });
        steps.extend(bootout_and_wait(label, running));
        steps.push(S::Enable { label: label.to_string() });
        steps.push(S::Bootstrap { plist: plist.to_path_buf() });
        steps
    }

    /// Rollback when our own job failed to install after legacy agents were retired: first boot
    /// out our half-installed job and delete its plist (otherwise both it and the restored legacy
    /// agent would load at the next login and fight for the port), then undo every retire step.
    pub(crate) fn plan_install_rollback(
        retire: &RetirePlan,
        label: &str,
        plist: &Path,
    ) -> Vec<LaunchctlStep> {
        let mut steps = vec![
            S::Bootout { label: label.to_string() },
            S::RemovePlist { path: plist.to_path_buf() },
        ];
        steps.extend(retire.undo_after(retire.steps.len()));
        steps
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
#[cfg(any(target_os = "macos", target_os = "linux", test))]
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

#[cfg(any(target_os = "macos", target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SocketPlacement {
    pub(crate) socket: PathBuf,
    pub(crate) parent: SocketParent,
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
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
#[cfg(any(target_os = "macos", target_os = "linux", test))]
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

/// Check a multicall link before touching it, so installing can never delete the target binary
/// (alias path == target, e.g. `teamclaude install` run through `~/.local/bin/teamclaude`) or create
/// a self/cyclic symlink (target resolving through the link). A missing target is an error.
pub(crate) fn plan_multicall_link(target_bin: &Path, link_path: &Path) -> Result<ExistingLink> {
    if std::fs::metadata(target_bin).is_err() {
        anyhow::bail!("link target does not exist: {}", target_bin.display());
    }
    if same_file(target_bin, link_path) {
        return Ok(ExistingLink::AlreadyTarget);
    }
    if link_path.symlink_metadata().is_err() {
        return Ok(ExistingLink::Absent);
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

/// Environment variable carrying the pool config path in a service definition.
const SERVICE_CONFIG_ENV: &str = "TEAMCLAUDE_CONFIG";

/// Config path (`TEAMCLAUDE_CONFIG`) recorded in the installed service definition for `label`
/// (macOS plist `EnvironmentVariables`, systemd unit `Environment=`, Windows server `.cmd` `set`).
/// `None` when no definition is installed or it carries no such value.
pub fn service_config_path(label: &str) -> Option<PathBuf> {
    imp::service_env_value(label, SERVICE_CONFIG_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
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

/// Open an `http(s)://` URL in the user's default browser (non-blocking, best-effort).
/// Any other scheme, or a URL with whitespace/quote/control characters, is refused.
pub fn open_browser(url: &str) -> Result<()> {
    validate_browser_url(url)?;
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

/// `true` when `expected.pid` is alive and matches `expected` (start token, command line substring)
/// under the same rule [`terminate_verified_process`] applies — without signalling the process.
pub fn process_identity_matches(expected: &ProcessIdentity) -> bool {
    is_process_alive(expected.pid) && imp::verify_process_identity(expected).is_ok()
}

/// The one identity rule for every OS: a recorded start token must equal the live one, and a
/// recorded command substring must appear in the live command line. The OS supplies how to read
/// both (lazily: a check that is not requested never queries the OS).
pub(crate) fn check_process_identity(
    expected: &ProcessIdentity,
    start_token: impl FnOnce() -> Option<String>,
    command_line: impl FnOnce() -> Option<String>,
) -> Result<()> {
    if let Some(ref want_token) = expected.start_token {
        let actual = start_token();
        if actual.as_deref() != Some(want_token.as_str()) {
            anyhow::bail!(
                "refused to signal pid {}: start token mismatch (expected {:?}, actual {:?})",
                expected.pid,
                want_token,
                actual
            );
        }
    }
    if let Some(ref needle) = expected.command_contains {
        let actual = command_line().unwrap_or_default();
        if !actual.contains(needle.as_str()) {
            anyhow::bail!(
                "refused to signal pid {}: command does not contain {:?}",
                expected.pid,
                needle
            );
        }
    }
    Ok(())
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
#[cfg(any(target_os = "windows", test))]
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
#[cfg(any(target_os = "macos", target_os = "linux", test))]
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
    SelfLinkPlan::Create
}

/// `uninstall` may remove the `teamproxy` command in `bin_dir` only when it is the link/shim an
/// install created — never a real binary placed there. Nothing there → `false`.
pub fn self_link_removable(bin_dir: &Path) -> bool {
    self_link_removable_at(&self_binary_path(bin_dir), &self_link_path(bin_dir))
}

pub(crate) fn self_link_removable_at(binary: &Path, shim: &Path) -> bool {
    match shim.symlink_metadata() {
        Ok(m) if m.file_type().is_symlink() => true,
        // A launcher shim with its own name (`teamproxy.cmd`) next to — not instead of — the binary.
        Ok(m) => m.file_type().is_file() && shim != binary,
        Err(_) => false,
    }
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
/// instead of stopping the installer) and also sweeps the session's leftovers after a normal
/// exit; Windows kills the tree (`taskkill /T`) on cancel/timeout only.
/// The caller redacts secrets in `on_line`.
pub fn run_installer_script(
    script_body: &str,
    timeout: std::time::Duration,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    on_line: impl FnMut(&str) + Send,
) -> Result<InstallerRunResult> {
    run_installer_script_with(script_body, &InstallerRunOptions::new(timeout), cancel, on_line)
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
const INSTALLER_CUT_MARKER: &str = "…";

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

/// The standalone-CLI target for this OS (`LinuxStaticCli` on Linux, `UnixCliBinary` on macOS,
/// `WindowsDesktop { has_cli }` on Windows) — lets tests and callers build a CLI target without a `#[cfg]`.
pub fn standalone_cli_target(bin_path: &Path, arch: &str) -> SelfUpdateTarget {
    let _ = (bin_path, arch);
    todo!("platform lane")
}

/// Classify the running executable ([`std::env::current_exe`]).
pub fn inspect_self_update_target() -> SelfUpdateTarget {
    todo!("platform lane")
}

/// Classify an arbitrary executable path (testable seam behind [`inspect_self_update_target`]).
pub fn inspect_self_update_target_for(exe: &Path) -> SelfUpdateTarget {
    let _ = exe;
    todo!("platform lane")
}

/// Probe that every file the update replaces can be written (`Unwritable` otherwise).
pub fn check_self_update_writable(target: &SelfUpdateTarget) -> std::result::Result<(), SelfUpdateError> {
    let _ = target;
    todo!("platform lane")
}

/// Atomically swap the running install for the extracted release in `staged_dir`
/// (archive root: `TeamProxy.app/` for macOS, flat `teamproxy[-gui][.exe]` otherwise).
/// On failure the original install is left byte-for-byte intact.
pub fn apply_staged_self_update(
    target: &SelfUpdateTarget,
    staged_dir: &Path,
) -> std::result::Result<AppliedSelfUpdate, SelfUpdateError> {
    let _ = (target, staged_dir);
    todo!("platform lane")
}

/// Start the (new) GUI as a detached process: `open -n <app>` on macOS, the new exe elsewhere.
pub fn relaunch_self_app(target: &SelfUpdateTarget) -> Result<()> {
    let _ = target;
    todo!("platform lane")
}

/// Remove leftovers of earlier swaps next to the running exe (Windows `*.exe.old`); errors ignored.
pub fn cleanup_old_update_files() {
    todo!("platform lane")
}

/// macOS: extract a `.app.zip` with `ditto -x -k` (keeps code signature, symlinks, xattrs).
/// The caller (core) has already validated every entry against zip-slip. Other OSes: error.
pub fn extract_macos_app_zip(zip_path: &Path, dest_dir: &Path) -> std::result::Result<(), SelfUpdateError> {
    let _ = (zip_path, dest_dir);
    todo!("platform lane")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&a), 0o700);
            assert_eq!(mode(&parent), 0o700);
        }
        assert_eq!(private_temp_root(), default_config_dir().join("teamproxy").join("tmp"));
        let _ = std::fs::remove_dir_all(parent.parent().unwrap());
    }

    #[test]
    fn private_log_file_is_created_private_and_tightens_an_existing_one() {
        use std::io::Write;
        let dir = unique_test_dir("private-log").join("logs");
        let log = dir.join("claude.log");
        open_private_log_file(&log).unwrap().write_all(b"one\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&log), 0o600);
            assert_eq!(file_is_private(&log), Some(true));
            assert_eq!(mode(&dir), 0o700);
            // An older 0644 log is corrected and appended to, never truncated.
            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
            open_private_log_file(&log).unwrap().write_all(b"two\n").unwrap();
            assert_eq!(mode(&log), 0o600);
        }
        #[cfg(not(unix))]
        open_private_log_file(&log).unwrap().write_all(b"two\n").unwrap();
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
        };
        // Fresh: directory and file are created before the service manager ever sees them.
        prepare_service_log(&config).unwrap();
        assert!(config.log_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&config.log_path), 0o600);
            // A log an older install (or the service manager) left 0644/0755 is corrected,
            // its contents kept.
            std::fs::write(&config.log_path, b"old line\n").unwrap();
            std::fs::set_permissions(&config.log_path, std::fs::Permissions::from_mode(0o644))
                .unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            prepare_service_log(&config).unwrap();
            assert_eq!(mode(&config.log_path), 0o600);
            assert_eq!(mode(&dir), 0o700);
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

    #[cfg(unix)]
    #[test]
    fn file_is_private_reports_group_or_world_access() {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_test_dir("file-private");
        let f = dir.join("secret.json");
        std::fs::write(&f, b"{}").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(file_is_private(&f), Some(true));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(file_is_private(&f), Some(false));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(file_is_private(&f), Some(false));
        assert_eq!(file_is_private(&dir.join("missing.json")), None);
        let _ = std::fs::remove_dir_all(&dir);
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
        assert!(check_process_identity(&ident(None, None), never, never).is_ok());
        assert!(check_process_identity(&ident(Some("t1"), None), live("t1"), never).is_ok());
        assert!(check_process_identity(&ident(Some("t1"), None), live("t2"), never).is_err());
        assert!(check_process_identity(&ident(Some("t1"), None), || None, never).is_err());
        assert!(check_process_identity(&ident(None, Some("team")), never, live("/bin/teamproxy claude server")).is_ok());
        assert!(check_process_identity(&ident(None, Some("team")), never, live("/usr/bin/sleep 5")).is_err());
        assert!(check_process_identity(&ident(None, Some("team")), never, || None).is_err());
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

    #[test]
    fn launchctl_list_parsing_handles_running_stopped_and_header() {
        let out = "PID\tStatus\tLabel\n\
                   812\t0\tcom.hyeongsu.teamclaude\n\
                   -\t78\tcom.hyeongsu.teamcodex\n\
                   -\t0\tcom.teamproxy.claude\n\
                   garbage line\n";
        let entries = launchd::parse_launchctl_list(out);
        assert_eq!(
            entries,
            vec![
                launchd::LaunchctlEntry { pid: Some(812), label: "com.hyeongsu.teamclaude".into() },
                launchd::LaunchctlEntry { pid: None, label: "com.hyeongsu.teamcodex".into() },
                launchd::LaunchctlEntry { pid: None, label: "com.teamproxy.claude".into() },
            ]
        );
        assert!(launchd::find_entry(&entries, "com.teamproxy.claude").is_some());
        assert!(launchd::find_entry(&entries, "com.teamproxy.grok").is_none());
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
        });
        // 63 = 0o077: everything the job creates (incl. a recreated log) is owner-only.
        assert!(plist.contains("    <key>Umask</key>\n    <integer>63</integer>\n"), "{plist}");
        // Inside the top-level dict, not the environment dict.
        let umask = plist.find("<key>Umask</key>").unwrap();
        assert!(umask > plist.find("<key>KeepAlive</key>").unwrap());
        assert!(umask < plist.rfind("</dict>").unwrap());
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
                S::WritePlist { path: own.clone(), contents: "<plist/>".into() },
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
                S::WritePlist { path: own.clone(), contents: "<p/>".into() },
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
        let rollback = launchd::plan_install_rollback(&retire, "com.teamproxy.claude", &own);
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
        let entries = launchd::parse_launchctl_list(
            "PID\tStatus\tLabel\n812\t0\tcom.hyeongsu.teambuild\n-\t0\tcom.teamproxy.cursor\n",
        );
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
        std::fs::write(&shim, b"@echo off").unwrap();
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

    #[cfg(unix)]
    #[test]
    fn multicall_link_never_deletes_target_or_creates_a_cycle() {
        let dir = unique_test_dir("link-unix");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let target = bin.join("teamproxy");
        std::fs::write(&target, b"real-binary").unwrap();

        // alias == target file name in the same dir: the binary is left untouched (not deleted/relinked).
        assert_eq!(create_multicall_link(&target, &bin, "teamproxy").unwrap(), target);
        assert!(!std::fs::symlink_metadata(&target).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"real-binary");

        // Normal link, then an idempotent re-run.
        let link = create_multicall_link(&target, &bin, "teamclaude").unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert_eq!(create_multicall_link(&target, &bin, "teamclaude").unwrap(), link);

        // Target given through the alias link itself (`teamclaude install` run via the link): no self-loop.
        create_multicall_link(&link, &bin, "teamclaude").unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert_eq!(std::fs::read(&link).unwrap(), b"real-binary");

        // Target reached through another link that points at the alias: still resolves, no cycle.
        let via = dir.join("via");
        std::os::unix::fs::symlink(&link, &via).unwrap();
        create_multicall_link(&via, &bin, "teamclaude").unwrap();
        assert_eq!(std::fs::read(&via).unwrap(), b"real-binary");

        // A stale link to some other file is replaced.
        let other = dir.join("old-teamproxy");
        std::fs::write(&other, b"old").unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        create_multicall_link(&target, &bin, "teamclaude").unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_binary_requires_execute_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_test_dir("exec-bit");
        let plain = dir.join("tool-plain");
        let exe = dir.join("tool-exe");
        std::fs::write(&plain, b"#!/bin/sh\n").unwrap();
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve_binary_in_path(&plain.to_string_lossy()), None);
        assert_eq!(resolve_binary_in_path(&exe.to_string_lossy()), Some(exe.clone()));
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

#[cfg(test)]
mod installer_tests {
    use super::*;
    use std::ffi::OsString;
    // Only the real POSIX-shell runs below use these.
    #[cfg(unix)]
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(unix)]
    use std::sync::{Arc, Mutex};
    #[cfg(unix)]
    use std::time::{Duration, Instant};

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

    #[cfg(unix)]
    #[test]
    fn resolve_binary_in_path_var_uses_the_given_path_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "tp-resolve-var-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = TempDirGuard(dir.clone());
        let exe = dir.join("tp-fake-cli");
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let plain = dir.join("tp-not-exec");
        std::fs::write(&plain, b"x").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();

        let path_var = std::env::join_paths([Path::new("/nonexistent-tp"), dir.as_path()]).unwrap();
        assert_eq!(resolve_binary_in_path_var("tp-fake-cli", &path_var), Some(exe.clone()));
        assert_eq!(resolve_binary_in_path_var("tp-not-exec", &path_var), None);
        assert_eq!(resolve_binary_in_path_var("tp-fake-cli", std::ffi::OsStr::new("")), None);
        // An explicit path ignores PATH entirely.
        assert_eq!(
            resolve_binary_in_path_var(exe.to_str().unwrap(), std::ffi::OsStr::new("")),
            Some(exe)
        );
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

    // ── real runs (POSIX shell) ──

    /// A fresh, empty temp parent for one run, removed when the test ends.
    #[cfg(unix)]
    fn scratch_parent(tag: &str) -> TempDirGuard {
        let dir = std::env::temp_dir().join(format!(
            "tp-installer-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDirGuard(dir)
    }

    #[cfg(unix)]
    fn opts(parent: &Path, timeout: Duration) -> InstallerRunOptions {
        InstallerRunOptions {
            timeout,
            temp_parent: parent.to_path_buf(),
            extra_env: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn assert_no_scratch_left(parent: &Path) {
        let left: Vec<_> = std::fs::read_dir(parent).unwrap().flatten().map(|e| e.path()).collect();
        assert!(left.is_empty(), "scratch dir/script left behind: {left:?}");
    }

    /// The process is gone (a zombie awaiting its new parent's reap counts as gone).
    #[cfg(unix)]
    fn gone_within(pid: u32, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if !is_process_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        !is_process_alive(pid)
    }

    #[cfg(unix)]
    fn run_collect(script: &str, o: &InstallerRunOptions) -> (InstallerRunResult, Vec<String>) {
        let mut lines = Vec::new();
        let res = run_installer_script_with(script, o, Arc::new(AtomicBool::new(false)), |l| {
            lines.push(l.to_string())
        })
        .unwrap();
        (res, lines)
    }

    #[cfg(unix)]
    #[test]
    fn installer_success_forwards_lines_and_cleans_up() {
        let parent = scratch_parent("ok");
        let (res, lines) = run_collect("echo one\necho two\n", &opts(&parent.0, Duration::from_secs(30)));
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

    #[cfg(unix)]
    #[test]
    fn installer_nonzero_exit_collects_stdout_and_stderr() {
        let parent = scratch_parent("exit3");
        let (res, lines) = run_collect(
            "echo out-line\necho err-line >&2\nexit 3\n",
            &opts(&parent.0, Duration::from_secs(30)),
        );
        assert_eq!(res.exit_code, Some(3));
        assert!(!res.success && !res.cancelled && !res.timed_out);
        assert!(lines.contains(&"out-line".to_string()), "{lines:?}");
        assert!(lines.contains(&"err-line".to_string()), "{lines:?}");
        assert_no_scratch_left(&parent.0);
    }

    #[cfg(unix)]
    #[test]
    fn installer_child_sees_scrubbed_env_private_script_and_user_bin_on_path() {
        use std::os::unix::fs::PermissionsExt;
        let parent = scratch_parent("env");
        let home = scratch_parent("env-home");
        let mut o = opts(&parent.0, Duration::from_secs(30));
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
                // While the installer runs: the script and its dir are owner-only.
                let script = PathBuf::from(l);
                let file = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
                let dir = std::fs::metadata(script.parent().unwrap()).unwrap().permissions().mode()
                    & 0o777;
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

    /// A `/dev/tty` prompt (the real Codex installer asks one at the end) must not stop the run:
    /// the interpreter leads its own session, so it has no controlling terminal at all — checked
    /// by the session id, which holds even where the test runner itself has no terminal.
    #[cfg(unix)]
    #[test]
    fn installer_runs_in_its_own_session_without_a_terminal() {
        extern "C" {
            fn getsid(pid: i32) -> i32;
        }
        let parent = scratch_parent("session");
        let script = "echo \"$$\"\nif ( : </dev/tty ) 2>/dev/null; then echo tty=yes; else echo tty=no; fi\n";
        let mut lines = Vec::new();
        let mut session = None;
        let res = run_installer_script_with(
            script,
            &opts(&parent.0, Duration::from_secs(30)),
            Arc::new(AtomicBool::new(false)),
            |l| {
                if lines.is_empty() {
                    let pid: i32 = l.parse().unwrap();
                    // SAFETY: getsid(2) only takes and returns integers.
                    session = Some((pid, unsafe { getsid(pid) }));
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

    #[cfg(unix)]
    #[test]
    fn installer_long_line_is_cut_not_split() {
        let parent = scratch_parent("long");
        let script = "printf '%9000s\\n' '' | tr ' ' b\nprintf '가%.0s' $(seq 1 3000)\necho\necho after\n";
        let (res, lines) = run_collect(script, &opts(&parent.0, Duration::from_secs(30)));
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

    #[cfg(unix)]
    #[test]
    fn installer_total_line_cap_truncates_but_drains() {
        let parent = scratch_parent("lines");
        let total = INSTALLER_MAX_LINES + 100;
        let script = format!(
            "i=0\nwhile [ $i -lt {total} ]; do echo \"l$i\"; i=$((i+1)); done\necho 'fatal: reason'\n"
        );
        let (res, lines) = run_collect(&script, &opts(&parent.0, Duration::from_secs(60)));
        assert!(res.success && res.truncated, "{res:?}");
        // Live lines, then one omission line, then the last INSTALLER_TAIL_LINES lines.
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

    #[cfg(unix)]
    #[test]
    fn installer_total_byte_cap_truncates() {
        let parent = scratch_parent("bytes");
        let script = "line=$(printf '%4000s' '' | tr ' ' a)\ni=0\nwhile [ $i -lt 300 ]; do echo \"$line\"; i=$((i+1)); done\n";
        let (res, lines) = run_collect(script, &opts(&parent.0, Duration::from_secs(60)));
        assert!(res.success && res.truncated, "{res:?}");
        let live = INSTALLER_MAX_TOTAL_BYTES / 4000;
        assert_eq!(res.lines_emitted, live + 1 + INSTALLER_TAIL_LINES);
        assert!(lines[..live].iter().map(String::len).sum::<usize>() <= INSTALLER_MAX_TOTAL_BYTES);
        assert_eq!(lines[live], format!("… 설치 로그 {}줄 생략 …", 300 - live - INSTALLER_TAIL_LINES));
        assert_no_scratch_left(&parent.0);
    }

    /// Run `script` (which prints a grandchild pid, then `started`) and stop it via `cancel` or
    /// the timeout; returns the result, the grandchild pid and the elapsed time.
    #[cfg(unix)]
    fn run_until_stopped(
        script: &str,
        timeout: Duration,
        cancel_on_start: bool,
    ) -> (InstallerRunResult, u32, Duration) {
        let parent = scratch_parent("stop");
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let mut pid = None;
        let started = Instant::now();
        let res = run_installer_script_with(script, &opts(&parent.0, timeout), cancel, |l| {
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
        (res, pid.expect("grandchild pid printed"), elapsed)
    }

    #[cfg(unix)]
    #[test]
    fn installer_cancel_kills_the_whole_tree() {
        let script = "sleep 300 &\necho \"$!\"\necho started\nwait\n";
        let (res, pid, elapsed) = run_until_stopped(script, Duration::from_secs(120), true);
        assert!(res.cancelled && !res.timed_out && !res.success, "{res:?}");
        assert_eq!(res.exit_code, None);
        assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
        assert!(gone_within(pid, Duration::from_secs(5)), "grandchild {pid} orphaned");
    }

    #[cfg(unix)]
    #[test]
    fn installer_timeout_kills_the_whole_tree() {
        let script = "sleep 300 &\necho \"$!\"\necho started\nwait\n";
        let (res, pid, elapsed) = run_until_stopped(script, Duration::from_millis(1500), false);
        assert!(res.timed_out && !res.cancelled && !res.success, "{res:?}");
        assert_eq!(res.exit_code, None);
        assert!(elapsed >= Duration::from_millis(1500));
        assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
        assert!(gone_within(pid, Duration::from_secs(5)), "grandchild {pid} orphaned");
    }

    #[cfg(unix)]
    #[test]
    fn installer_cancel_escalates_to_sigkill_for_a_term_ignoring_child() {
        let script = "( trap '' TERM; sleep 300 ) &\necho \"$!\"\necho started\nwait\n";
        let (res, pid, elapsed) = run_until_stopped(script, Duration::from_secs(120), true);
        assert!(res.cancelled, "{res:?}");
        assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
        assert!(gone_within(pid, Duration::from_secs(5)), "TERM-ignoring {pid} orphaned");
    }

    #[cfg(unix)]
    #[test]
    fn installer_background_leftover_is_swept_after_a_normal_exit() {
        let parent = scratch_parent("leftover");
        let started = Instant::now();
        let (res, lines) = run_collect(
            "sleep 300 &\necho \"$!\"\necho done\n",
            &opts(&parent.0, Duration::from_secs(120)),
        );
        assert!(res.success, "{res:?}");
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
        let pid: u32 = lines[0].parse().unwrap();
        assert!(gone_within(pid, Duration::from_secs(5)), "background {pid} orphaned");
        assert_no_scratch_left(&parent.0);
    }

    #[cfg(unix)]
    #[test]
    fn installer_on_line_panic_still_kills_the_tree_and_removes_scratch() {
        let parent = scratch_parent("panic");
        let pid = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&pid);
        let o = opts(&parent.0, Duration::from_secs(120));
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
        assert!(gone_within(pid, Duration::from_secs(5)), "grandchild {pid} orphaned");
        assert_no_scratch_left(&parent.0);
    }
}
