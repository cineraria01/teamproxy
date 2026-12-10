//! Headless background self-update inside a pool server (v2.0.21, machine-wide single flight).
//!
//! Contract (group lead): the signature is fixed; the body is owned by the auto-update lane.

use teamproxy_core::config::PoolKind;

/// Start the periodic headless self-update check for this pool server, or `None` when it must
/// not run (auto-update off, `TEAMPROXY_DISABLE_AUTO_UPDATE`, unsupported/dev install).
pub fn spawn_headless_auto_update(pool: PoolKind) -> Option<tokio::task::JoinHandle<()>> {
    let _ = pool;
    None
}
