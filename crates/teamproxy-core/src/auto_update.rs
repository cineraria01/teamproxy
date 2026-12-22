//! Shared automatic self-update settings and machine-wide state (v2.0.21).
//!
//! One ON/OFF setting (`autoUpdate` in `~/.config/teamproxy-gui.json`) is read by the GUI, the CLI
//! (`teamproxy self-update --auto on|off|status`) and every headless pool server. Other fields of
//! that file are preserved verbatim on every write. [`AutoUpdateGate`] is the one place that
//! decides whether an automatic check may run (setting + environment + install kind).

use anyhow::Result;
use std::path::{Path, PathBuf};
use teamproxy_platform::SelfUpdateTarget;

/// Environment switch that turns every automatic update path off (tests, packaging, CI).
pub const DISABLE_AUTO_UPDATE_ENV: &str = "TEAMPROXY_DISABLE_AUTO_UPDATE";

/// `~/.config/teamproxy-gui.json` — the preferences file the GUI already writes.
pub fn auto_update_prefs_path() -> PathBuf {
    teamproxy_platform::default_config_dir().join("teamproxy-gui.json")
}

/// Marker written right after a binary swap: `self-update-applied.json`.
pub fn applied_marker_path() -> PathBuf {
    teamproxy_platform::default_config_dir().join("self-update-applied.json")
}

/// Machine-wide headless auto-update state: `teamproxy-auto-update.json`.
pub fn auto_update_state_path() -> PathBuf {
    teamproxy_platform::default_config_dir().join("teamproxy-auto-update.json")
}

/// `self-update-applied.json`: which swap our updater finished — a hint that lets running servers
/// skip the wait for the file to settle.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfUpdateAppliedMarker {
    pub from: String,
    pub to: String,
    pub applied_at_ms: i64,
    #[serde(default)]
    pub replaced: Vec<String>,
}

/// Atomically write the marker at `path` (the caller passes [`applied_marker_path`]).
pub fn write_applied_marker_at(path: &Path, marker: &SelfUpdateAppliedMarker) -> Result<()> {
    let text = serde_json::to_string_pretty(marker)?;
    teamproxy_platform::write_atomic_file(path, format!("{text}\n").as_bytes(), true)
}

/// The marker at `path`, or `None` when it is missing or unreadable.
pub fn read_applied_marker_at(path: &Path) -> Option<SelfUpdateAppliedMarker> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

#[cfg(test)]
mod marker_tests {
    use super::*;

    #[test]
    fn applied_marker_round_trips_and_tolerates_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("self-update-applied.json");
        assert!(read_applied_marker_at(&path).is_none());
        let m = SelfUpdateAppliedMarker {
            from: "2.0.20".into(),
            to: "2.0.21".into(),
            applied_at_ms: 7,
            replaced: vec!["/x/teamproxy".into()],
        };
        write_applied_marker_at(&path, &m).unwrap();
        if let Some(mode) = teamproxy_platform::file_mode_bits(&path) {
            assert_eq!(mode, 0o600, "applied marker must be 0600");
        }
        assert_eq!(read_applied_marker_at(&path), Some(m));
        std::fs::write(&path, "{not json").unwrap();
        assert!(read_applied_marker_at(&path).is_none());
    }
}

// ── Shared `autoUpdate` preference (GUI ↔ CLI ↔ headless servers) ─────────

/// `autoUpdate` when the file, the field or a readable value is missing: on.
pub const AUTO_UPDATE_DEFAULT: bool = true;
/// The one field of the preferences file this module changes.
pub const AUTO_UPDATE_KEY: &str = "autoUpdate";
/// How long a preferences writer waits for another writer's lock.
pub const PREFS_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// `TEAMPROXY_DISABLE_AUTO_UPDATE` is set to anything but empty / `0` / `false` / `no` / `off`.
pub fn auto_update_disabled_by_env() -> bool {
    env_value_disables(std::env::var(DISABLE_AUTO_UPDATE_ENV).ok().as_deref())
}

fn env_value_disables(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|v| {
        !v.is_empty() && !["0", "false", "no", "off"].iter().any(|off| v.eq_ignore_ascii_case(off))
    })
}

/// The preferences file as a JSON object (missing, unreadable or non-object → empty), so a writer
/// can change one field and keep every other one — including fields this build does not know.
pub fn read_prefs_at(path: &Path) -> serde_json::Map<String, serde_json::Value> {
    match std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()) {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

/// The `autoUpdate` rule every reader shares: a boolean value wins, anything else is the default.
pub fn auto_update_enabled_in(prefs: &serde_json::Map<String, serde_json::Value>) -> bool {
    prefs.get(AUTO_UPDATE_KEY).and_then(serde_json::Value::as_bool).unwrap_or(AUTO_UPDATE_DEFAULT)
}

/// Locked read → `change` → atomic save of the preferences file at `path`. Every writer (GUI,
/// CLI, servers) goes through here, so concurrent writers never drop each other's fields.
pub fn modify_prefs_at<T>(
    path: &Path,
    change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<T>,
) -> Result<T> {
    modify_prefs_within(path, PREFS_LOCK_TIMEOUT, change)
}

/// [`modify_prefs_at`] waiting at most `lock_timeout` for another writer's lock.
pub fn modify_prefs_within<T>(
    path: &Path,
    lock_timeout: std::time::Duration,
    change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<T>,
) -> Result<T> {
    let _lock = crate::config::acquire_config_lock(path, lock_timeout)?;
    let mut prefs = read_prefs_at(path);
    let out = change(&mut prefs)?;
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(prefs))?;
    teamproxy_platform::write_atomic_file(path, format!("{text}\n").as_bytes(), true)?;
    Ok(out)
}

pub fn load_auto_update_enabled_at(path: &Path) -> bool {
    auto_update_enabled_in(&read_prefs_at(path))
}

/// Store `autoUpdate = on` at `path` (other fields kept) and return the stored value.
pub fn set_auto_update_enabled_at(path: &Path, on: bool) -> Result<bool> {
    modify_prefs_at(path, |prefs| {
        prefs.insert(AUTO_UPDATE_KEY.to_string(), serde_json::Value::Bool(on));
        Ok(on)
    })
}

pub fn load_auto_update_enabled() -> bool {
    load_auto_update_enabled_at(&auto_update_prefs_path())
}

pub fn set_auto_update_enabled(on: bool) -> Result<bool> {
    set_auto_update_enabled_at(&auto_update_prefs_path(), on)
}

// ── The one "may an automatic check run now?" decision (GUI and headless servers) ─────

/// What [`AutoUpdateGate::decide`] answers. Everything but [`Self::Off`] means the stored setting
/// is on, so a switch on screen can follow the same answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoUpdateDecision {
    Run,
    /// `autoUpdate` is off on disk (GUI switch or `self-update --auto off`).
    Off,
    /// This process runs with [`DISABLE_AUTO_UPDATE_ENV`].
    DisabledByEnv,
    /// This install cannot be replaced in place (dev build, temp folder, macOS standalone CLI, …).
    Unsupported,
}

/// Setting + environment + install kind of one process. Long-running processes keep the gate and
/// ask it right before every automatic check and download, so a setting changed by another
/// process (GUI, CLI, another server) counts without a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoUpdateGate {
    /// `teamproxy-gui.json`, read again on every [`Self::decide`].
    pub prefs: PathBuf,
    /// [`auto_update_disabled_by_env`] of this process (its environment does not change).
    pub disabled_by_env: bool,
    pub target: SelfUpdateTarget,
}

impl AutoUpdateGate {
    pub fn for_this_process(target: SelfUpdateTarget) -> Self {
        Self { prefs: auto_update_prefs_path(), disabled_by_env: auto_update_disabled_by_env(), target }
    }

    pub fn decide(&self) -> AutoUpdateDecision {
        if !load_auto_update_enabled_at(&self.prefs) {
            AutoUpdateDecision::Off
        } else if self.disabled_by_env {
            AutoUpdateDecision::DisabledByEnv
        } else if !self.install_supported() {
            AutoUpdateDecision::Unsupported
        } else {
            AutoUpdateDecision::Run
        }
    }

    /// An install the updater has a release archive for: only such a process keeps an update
    /// schedule at all (any other would only fail, and back the machine's shared schedule off).
    pub fn install_supported(&self) -> bool {
        crate::updater::unsupported_install_message(&self.target).is_none()
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use teamproxy_platform::UnsupportedInstallReason;

    #[test]
    fn gate_reads_the_setting_again_on_every_decision() {
        let dir = tempfile::tempdir().unwrap();
        let target = SelfUpdateTarget::LinuxStaticCli { bin_path: "/opt/tp/teamproxy".into(), arch: "x64".into() };
        let gate = AutoUpdateGate { prefs: dir.path().join("teamproxy-gui.json"), disabled_by_env: false, target };
        assert_eq!(gate.decide(), AutoUpdateDecision::Run, "missing file → on");
        set_auto_update_enabled_at(&gate.prefs, false).unwrap();
        assert_eq!(gate.decide(), AutoUpdateDecision::Off);
        set_auto_update_enabled_at(&gate.prefs, true).unwrap();
        assert_eq!(gate.decide(), AutoUpdateDecision::Run);

        let env = AutoUpdateGate { disabled_by_env: true, ..gate.clone() };
        assert_eq!(env.decide(), AutoUpdateDecision::DisabledByEnv);
        let dev = AutoUpdateGate { target: SelfUpdateTarget::Unsupported(UnsupportedInstallReason::DevBuild), ..gate };
        assert_eq!(dev.decide(), AutoUpdateDecision::Unsupported);
        // A standalone macOS CLI has no release archive: it must not keep the machine-wide schedule.
        let mac_cli = SelfUpdateTarget::UnixCliBinary { bin_path: "/usr/local/bin/teamproxy".into(), arch: "arm64".into() };
        let mac_cli = AutoUpdateGate { target: mac_cli, disabled_by_env: false, prefs: env.prefs.clone() };
        assert_eq!((mac_cli.install_supported(), mac_cli.decide()), (false, AutoUpdateDecision::Unsupported));

        // Off wins over the other reasons: the answer always tells what the stored setting is.
        set_auto_update_enabled_at(&env.prefs, false).unwrap();
        assert_eq!((env.decide(), dev.decide()), (AutoUpdateDecision::Off, AutoUpdateDecision::Off));
    }
}

#[cfg(test)]
mod prefs_tests {
    use super::*;

    #[test]
    fn auto_update_pref_defaults_on_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamproxy-gui.json");
        assert!(load_auto_update_enabled_at(&path), "missing file → on");
        set_auto_update_enabled_at(&path, false).unwrap();
        if let Some(mode) = teamproxy_platform::file_mode_bits(&path) {
            assert_eq!(mode, 0o600, "GUI preferences file must be 0600");
        }
        std::fs::write(&path, "not json").unwrap();
        assert!(load_auto_update_enabled_at(&path), "garbage → on");
        std::fs::write(&path, r#"{"autoUpdate":"no"}"#).unwrap();
        assert!(load_auto_update_enabled_at(&path), "non-boolean → on");
        assert!(!set_auto_update_enabled_at(&path, false).unwrap());
        assert!(!load_auto_update_enabled_at(&path));
        assert!(set_auto_update_enabled_at(&path, true).unwrap());
        assert!(load_auto_update_enabled_at(&path));
    }

    #[test]
    fn auto_update_write_keeps_every_other_field_including_unknown_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamproxy-gui.json");
        let before = serde_json::json!({
            "alwaysOn": true,
            "autoUpdate": true,
            "heldUpdateVersion": "2.0.30",
            "pendingUpdatedFrom": "2.0.19",
            "pendingUpdatedNote": "재시작 실패: Grok",
            "futureField": {"nested": [1, 2, 3]},
        });
        std::fs::write(&path, before.to_string()).unwrap();
        set_auto_update_enabled_at(&path, false).unwrap();
        let mut expected = before.as_object().unwrap().clone();
        expected.insert("autoUpdate".into(), serde_json::Value::Bool(false));
        assert_eq!(read_prefs_at(&path), expected);
    }

    #[test]
    fn auto_update_env_switch_reads_truthy_values_only() {
        for off in [None, Some(""), Some(" "), Some("0"), Some("false"), Some("OFF"), Some("no")] {
            assert!(!env_value_disables(off), "{off:?}");
        }
        for on in [Some("1"), Some("true"), Some("yes"), Some("TRUE")] {
            assert!(env_value_disables(on), "{on:?}");
        }
    }
}
