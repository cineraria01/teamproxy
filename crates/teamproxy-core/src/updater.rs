//! TeamProxy's own self-updater engine (shared by `teamproxy self-update` and the GUI).
//!
//! Release lookup (GitHub API, HTML `/releases/latest` redirect fallback) → Ed25519-signed
//! `SHA256SUMS.txt` → bounded streaming download → SHA-256 → zip-slip-safe staging extraction.
//! OS paths, atomic swap and relaunch live in `teamproxy_platform` (re-exported below).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub use teamproxy_platform::{
    AppliedSelfUpdate, SelfUpdateError, SelfUpdateTarget, UnsupportedInstallReason, UpdateFailureKind,
};

/// Every updater error: a classified kind + a redacted Korean message.
pub type UpdateError = SelfUpdateError;
pub type UpdateResult<T> = std::result::Result<T, UpdateError>;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const RELEASE_REPO: &str = "cineraria01/teamproxy";
/// TeamProxy release Ed25519 public key (32 bytes, Base64).
pub const RELEASE_PUBLIC_KEY_B64: &str = "+eClryj9/EomQ2icyZSmrVwOR8Uu+5CI9Wd7OohlMy8=";
/// Standby keys for zero-downtime key rotation (any one valid key passes).
pub const RELEASE_NEXT_PUBLIC_KEYS_B64: &[&str] = &[];
pub const MAX_RELEASE_ASSET_BYTES: u64 = 200 * 1024 * 1024;
pub const MAX_CHECKSUM_BYTES: usize = 256 * 1024;
pub const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
pub const ALLOWED_RELEASE_HOSTS: &[&str] =
    &["api.github.com", "github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];
pub const CHECKSUMS_NAME: &str = "SHA256SUMS.txt";
pub const CHECKSUMS_SIG_NAME: &str = "SHA256SUMS.txt.sig";

/// Which release archive a target installs from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseAssetKind {
    MacosAppZip { arch: String },
    WindowsZip { arch: String },
    LinuxDesktopTarGz { arch: String },
    LinuxMuslCliTarGz { arch: String },
}

/// Where releases come from. `production()` = GitHub; tests point every base at a loopback server.
#[derive(Debug, Clone)]
pub struct ReleaseSourceConfig {
    pub repo: String,
    /// `https://api.github.com`
    pub api_base: String,
    /// `https://github.com`
    pub web_base: String,
    pub public_keys: Vec<String>,
    /// Test seam: also accept `http://127.0.0.1|localhost|[::1]:<any port>` (never set in production).
    pub allow_loopback_for_test: bool,
}

/// One downloadable release asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: Option<u64>,
}

/// The latest published release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// Git tag, e.g. `v2.0.20` (the signature binds to it).
    pub tag: String,
    /// Tag without the leading `v`, e.g. `2.0.20` (used in asset names).
    pub version: String,
    pub assets: Vec<ReleaseAsset>,
    /// Short release-notes summary (may be empty, e.g. via the HTML fallback).
    pub notes: String,
    /// `true` when resolved through the HTML `/releases/latest` redirect fallback.
    pub via_fallback: bool,
}

/// Result of a check: what is installed, what is published, and whether this install can take it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub update_available: bool,
    /// Asset this install would download (`None` when unsupported).
    pub asset: Option<String>,
    pub supported: bool,
    /// Korean reason when `!supported` (or no matching asset).
    pub reason: Option<String>,
    pub release: ReleaseInfo,
}

/// A verified, extracted release waiting to be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub tag: String,
    pub version: String,
    pub asset_name: String,
    /// Private work dir holding downloads + extraction (caller removes it after apply).
    pub work_dir: PathBuf,
    /// Extracted archive root handed to `apply_staged_self_update`.
    pub staged_dir: PathBuf,
}

/// UI-facing state machine shared by the GUI (and summarised by the CLI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStage {
    Idle,
    Checking,
    UpToDate { latest: String },
    Available { version: String },
    Downloading { version: String, received: u64, total: Option<u64> },
    Verifying { version: String },
    Applying { version: String },
    Ready { version: String },
    Failed { version: Option<String>, kind: UpdateFailureKind, message: String },
    Unsupported { reason: UnsupportedInstallReason, message: String },
}

/// Progress events emitted by [`perform_self_update`] (CLI turns them into NDJSON).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateEvent {
    Check { current: String, latest: String, update_available: bool, asset: Option<String> },
    Download { received: u64, total: Option<u64> },
    Verify { asset: String },
    Apply { version: String },
}

/// Outcome of [`perform_self_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfUpdateOutcome {
    UpToDate { current: String, latest: String },
    Applied { from: String, to: String, replaced: Vec<PathBuf> },
}

pub type ProgressFn<'a> = &'a (dyn Fn(u64, Option<u64>) + Send + Sync);
pub type EventFn<'a> = &'a (dyn Fn(UpdateEvent) + Send + Sync);

impl ReleaseSourceConfig {
    /// GitHub `cineraria01/teamproxy` with the embedded current + standby public keys.
    pub fn production() -> Self {
        todo!("core lane")
    }

    /// What the CLI/GUI use: [`Self::production`], except that the test hook env var
    /// `TEAMPROXY_UPDATE_SOURCE=<http://127.0.0.1:port>` (loopback base only — anything else is
    /// ignored) points both API and web bases at a local mock server. Public keys stay the embedded
    /// ones, so the hook can never make an unsigned/foreign release installable.
    pub fn resolve() -> Self {
        todo!("core lane")
    }
}

impl ReleaseInfo {
    /// URL of `name`: the API's `browser_download_url` when listed, else the canonical
    /// `{web_base}/{repo}/releases/download/{tag}/{name}`.
    pub fn asset_url(&self, config: &ReleaseSourceConfig, name: &str) -> String {
        let _ = (config, name);
        todo!("core lane")
    }
}

/// The exact bytes signed for a release: binds the tag so an old signature cannot be replayed.
pub fn release_signature_message(tag: &str, checksums_bytes: &[u8]) -> Vec<u8> {
    [format!("teamproxy-release-v1\nversion {tag}\n").as_bytes(), checksums_bytes].concat()
}

/// Sign `SHA256SUMS.txt` for `tag` (Base64 64-byte signature). Shared by `xtask sign-checksums`.
pub fn sign_checksums_ed25519(tag: &str, checksums_bytes: &[u8], seed_32: &[u8; 32]) -> String {
    let _ = (tag, checksums_bytes, seed_32);
    todo!("core lane")
}

/// Verify a detached signature against any of `public_keys_b64`.
pub fn verify_checksums_ed25519(
    tag: &str,
    checksums_bytes: &[u8],
    sig_text: &str,
    public_keys_b64: &[&str],
) -> anyhow::Result<()> {
    let _ = (tag, checksums_bytes, sig_text, public_keys_b64);
    todo!("core lane")
}

/// Parse a release signing key file: Base64 of a 32-byte seed or a 64-byte keypair (seed first).
pub fn parse_ed25519_signing_key(text: &str) -> anyhow::Result<[u8; 32]> {
    let _ = text;
    todo!("core lane")
}

/// Base64 public key for a seed (lets `xtask` refuse a key that does not match the embedded one).
pub fn public_key_b64_from_seed(seed_32: &[u8; 32]) -> String {
    let _ = seed_32;
    todo!("core lane")
}

/// `<64-hex>  <name>` / `<64-hex> *<name>` lines → `name → lowercase hex`; bad lines are skipped.
pub fn parse_sha256sums(text: &str) -> HashMap<String, String> {
    let _ = text;
    todo!("core lane")
}

/// Streaming SHA-256 of `path` compared (case-insensitive, constant time) with `expected_hex`.
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> anyhow::Result<()> {
    let _ = (path, expected_hex);
    todo!("core lane")
}

/// Strictly newer? (`v` prefix ignored, release > pre-release, equal/older → `false`).
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let _ = (current, latest);
    todo!("core lane")
}

pub fn release_asset_name(version: &str, kind: ReleaseAssetKind) -> String {
    let _ = (version, kind);
    todo!("core lane")
}

/// The release archive a target installs from (`None` for `Unsupported` / macOS standalone CLI).
pub fn asset_kind_for_target(target: &SelfUpdateTarget) -> Option<ReleaseAssetKind> {
    let _ = target;
    todo!("core lane")
}

/// Korean one-line explanation for an unsupported install.
pub fn unsupported_reason_message(reason: UnsupportedInstallReason) -> &'static str {
    let _ = reason;
    todo!("core lane")
}

/// `https` + port 443 + exact allow-listed host (no userinfo); loopback `http` only with the test seam.
pub fn validate_release_url(url: &str, allow_loopback_for_test: bool) -> UpdateResult<()> {
    let _ = (url, allow_loopback_for_test);
    todo!("core lane")
}

pub async fn fetch_latest_release() -> UpdateResult<ReleaseInfo> {
    fetch_latest_release_with(&ReleaseSourceConfig::production()).await
}

/// GitHub API first; on 403/429/bad JSON fall back to the HTML `/releases/latest` redirect.
pub async fn fetch_latest_release_with(config: &ReleaseSourceConfig) -> UpdateResult<ReleaseInfo> {
    let _ = config;
    todo!("core lane")
}

/// Compare a fetched release with the running install.
pub fn evaluate_update(current_version: &str, release: &ReleaseInfo, target: &SelfUpdateTarget) -> UpdateInfo {
    let _ = (current_version, release, target);
    todo!("core lane")
}

/// Fetch + evaluate in one call.
pub async fn check_for_update(
    config: &ReleaseSourceConfig,
    current_version: &str,
    target: &SelfUpdateTarget,
) -> UpdateResult<UpdateInfo> {
    let release = fetch_latest_release_with(config).await?;
    Ok(evaluate_update(current_version, &release, target))
}

/// SHA256SUMS(+sig) → verify signature (abort before any archive request on failure) → bounded
/// streaming download → SHA-256 → safe extraction under a fresh private dir inside `work_root`.
pub async fn download_and_stage_release(
    config: &ReleaseSourceConfig,
    release: &ReleaseInfo,
    kind: ReleaseAssetKind,
    work_root: &Path,
    progress: ProgressFn<'_>,
    cancel: Arc<AtomicBool>,
) -> UpdateResult<StagedUpdate> {
    let _ = (config, release, kind, work_root, progress, cancel);
    todo!("core lane")
}

/// The whole pipeline used by the CLI and GUI: check → (unless up to date and `!force`) writable
/// probe → download/verify/stage → `apply_staged_self_update` → remove the work dir.
/// `force` re-installs the latest release even when it is not newer (never an older one).
pub async fn perform_self_update(
    config: &ReleaseSourceConfig,
    current_version: &str,
    target: &SelfUpdateTarget,
    force: bool,
    events: EventFn<'_>,
    cancel: Arc<AtomicBool>,
) -> UpdateResult<SelfUpdateOutcome> {
    let _ = (config, current_version, target, force, events, cancel);
    todo!("core lane")
}
