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

/// Restart `pool`'s legacy services: a loaded one is `kickstart -k`ed, one whose definition exists
/// but is not loaded is enabled, bootstrapped and kickstarted. Returns the restarted services as
/// they are afterwards. Always empty outside macOS.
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

    /// `service_stop`: only a loaded job is booted out (stopping is idempotent).
    pub(crate) fn plan_service_stop(label: &str, loaded: bool) -> Vec<LaunchctlStep> {
        if loaded {
            vec![S::Bootout { label: label.to_string() }]
        } else {
            Vec::new()
        }
    }

    /// Retiring legacy agents (install only): boot out, wait for the process to exit within its
    /// `ExitTimeOut`, then move the plist to its backup. `undo` puts every retired agent back
    /// (plist home again, and bootstrapped again if it was loaded) for when the install fails.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct RetirePlan {
        pub(crate) steps: Vec<LaunchctlStep>,
        pub(crate) undo: Vec<LaunchctlStep>,
        /// The legacy services as they will be afterwards (`path` = backup location).
        pub(crate) retired: Vec<LegacyService>,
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
            undo: Vec::new(),
            retired: Vec::new(),
        };
        for svc in legacy {
            let label = svc.label.clone();
            if svc.loaded {
                plan.steps.push(S::Bootout { label: label.clone() });
            }
            if let Some(pid) = svc.pid {
                plan.steps.push(S::WaitExit {
                    label: label.clone(),
                    pid,
                    timeout: exit_timeout(svc),
                });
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
                plan.steps.push(S::MovePlist {
                    label: label.clone(),
                    from: plist.clone(),
                    to: backup.clone(),
                });
                plan.undo.push(S::MovePlist {
                    label: label.clone(),
                    from: backup.clone(),
                    to: plist.clone(),
                });
                if svc.loaded {
                    plan.undo.push(S::Enable { label: label.clone() });
                    plan.undo.push(S::Bootstrap { plist: plist.clone() });
                }
                after.path = Some(backup);
            }
            plan.retired.push(after);
        }
        plan
    }

    /// `service_install`: retire same-pool legacy agents (a KeepAlive job fighting for the port would
    /// crash-loop on EADDRINUSE), write the plist, then bootout → enable → bootstrap our own job.
    pub(crate) fn plan_service_install(
        retire: &RetirePlan,
        label: &str,
        plist: &Path,
        contents: String,
    ) -> Vec<LaunchctlStep> {
        let mut steps = retire.steps.clone();
        steps.push(S::WritePlist { path: plist.to_path_buf(), contents });
        steps.push(S::Bootout { label: label.to_string() });
        steps.push(S::Enable { label: label.to_string() });
        steps.push(S::Bootstrap { plist: plist.to_path_buf() });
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

    /// Restarting a pool served by a legacy agent: a loaded one is `kickstart -k`ed; one with a plist
    /// that is not loaded (e.g. stopped earlier this session) is enabled, bootstrapped and kickstarted.
    pub(crate) fn plan_restart_legacy(legacy: &[LegacyService]) -> Vec<LaunchctlStep> {
        let mut steps = Vec::new();
        for svc in legacy {
            let label = svc.label.clone();
            if svc.loaded {
                steps.push(S::Kickstart { label, restart: true });
            } else if let Some(plist) = &svc.path {
                steps.push(S::Enable { label: label.clone() });
                steps.push(S::Bootstrap { plist: plist.clone() });
                steps.push(S::Kickstart { label, restart: false });
            }
        }
        steps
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
                S::WritePlist { .. } | S::Bootstrap { .. } => continue,
            };
            if !out.contains(label) {
                out.push(label.clone());
            }
        }
        out
    }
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
            launchd::plan_service_stop("com.teamproxy.claude", true),
            vec![S::Bootout { label: "com.teamproxy.claude".into() }]
        );
        assert!(launchd::plan_service_stop("com.teamproxy.claude", false).is_empty());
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
        // Undo: plists home again; the one that was loaded is bootstrapped again.
        assert_eq!(
            retire.undo,
            vec![
                S::MovePlist {
                    label: "com.hyeongsu.teambuild".into(),
                    from: bak("com.hyeongsu.teambuild"),
                    to: teambuild_plist.clone().into(),
                },
                S::Enable { label: "com.hyeongsu.teambuild".into() },
                S::Bootstrap { plist: teambuild_plist.clone().into() },
                S::MovePlist {
                    label: "com.hyeongsu.teamcursor".into(),
                    from: bak("com.hyeongsu.teamcursor"),
                    to: teamcursor_plist.clone().into(),
                },
            ]
        );
        assert_eq!(retire.retired[0].path, Some(bak("com.hyeongsu.teambuild")));
        assert!(retire.retired.iter().all(|r| !r.loaded && !r.running && r.pid.is_none()));

        let own = PathBuf::from(format!("{agents}/com.teamproxy.cursor.plist"));
        let steps = launchd::plan_service_install(&retire, "com.teamproxy.cursor", &own, "<plist/>".into());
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
    fn plan_restart_legacy_kickstarts_loaded_and_bootstraps_stopped_ones() {
        use launchd::LaunchctlStep as S;
        let olds = vec![
            legacy("com.hyeongsu.teambuild", Some("/a/com.hyeongsu.teambuild.plist"), true, Some(5)),
            legacy("com.hyeongsu.teamcursor", Some("/a/com.hyeongsu.teamcursor.plist"), false, None),
            // Loaded without a plist on disk still restarts in place.
            legacy("com.hyeongsu.teamgrok", None, true, None),
        ];
        assert_eq!(
            launchd::plan_restart_legacy(&olds),
            vec![
                S::Kickstart { label: "com.hyeongsu.teambuild".into(), restart: true },
                S::Enable { label: "com.hyeongsu.teamcursor".into() },
                S::Bootstrap { plist: "/a/com.hyeongsu.teamcursor.plist".into() },
                S::Kickstart { label: "com.hyeongsu.teamcursor".into(), restart: false },
                S::Kickstart { label: "com.hyeongsu.teamgrok".into(), restart: true },
            ]
        );
        assert!(launchd::plan_restart_legacy(&[legacy("x", None, false, None)]).is_empty());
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
