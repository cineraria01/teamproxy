//! Shared automatic self-update settings and machine-wide state (v2.0.21).
//!
//! One ON/OFF setting (`autoUpdate` in `~/.config/teamproxy-gui.json`) is read by the GUI, the CLI
//! (`teamproxy self-update --auto on|off|status`) and every headless pool server. Other fields of
//! that file are preserved verbatim on every write.
//!
//! Contract (group lead): signatures are fixed; bodies are owned by the auto-update lane.

use std::path::PathBuf;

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
