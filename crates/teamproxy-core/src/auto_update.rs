//! Shared automatic self-update settings and machine-wide state (v2.0.21).
//!
//! One ON/OFF setting (`autoUpdate` in `~/.config/teamproxy-gui.json`) is read by the GUI, the CLI
//! (`teamproxy self-update --auto on|off|status`) and every headless pool server. Other fields of
//! that file are preserved verbatim on every write.
//!
//! Contract (group lead): signatures are fixed; bodies are owned by the auto-update lane.

use anyhow::Result;
use std::path::{Path, PathBuf};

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

/// `self-update-applied.json`: which swap happened, so running servers can tell a real update
/// from a hand-copied binary.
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
    teamproxy_platform::write_atomic_file(path, format!("{text}\n").as_bytes(), false)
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
        assert_eq!(read_applied_marker_at(&path), Some(m));
        std::fs::write(&path, "{not json").unwrap();
        assert!(read_applied_marker_at(&path).is_none());
    }
}
