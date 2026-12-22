//! TeamProxy's own self-updater engine (shared by `teamproxy self-update` and the GUI).
//!
//! Release lookup (GitHub API, HTML `/releases/latest` redirect fallback) → Ed25519-signed
//! `SHA256SUMS.txt` → bounded streaming download → SHA-256 → zip-slip-safe staging extraction.
//! OS paths, atomic swap and relaunch live in `teamproxy_platform` (re-exported below).

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _};
use base64::Engine as _;
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

use crate::config::redact_log_line;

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
/// Redirect hops followed per request (every hop is re-validated against the allow-list).
pub const MAX_RELEASE_REDIRECTS: usize = 8;

const PRODUCTION_API_BASE: &str = "https://api.github.com";
const PRODUCTION_WEB_BASE: &str = "https://github.com";
/// GitHub API release JSON is small; anything larger is refused.
const MAX_API_BYTES: usize = 2 * 1024 * 1024;
/// A Base64 Ed25519 signature is 88 characters.
const MAX_SIGNATURE_BYTES: usize = 4 * 1024;
/// Archive entries (files + dirs + links) a release may hold.
const MAX_ARCHIVE_ENTRIES: usize = 20_000;
/// Symlink targets longer than this are refused (they are short relative paths in a real bundle).
const MAX_LINK_TARGET_BYTES: u64 = 4 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Idle limit between received chunks (a 200 MiB download has no fixed wall-clock deadline).
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Whole-request limit for the small release lookups.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a stalled download re-checks the cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(200);
/// [`perform_self_update`] reports download progress at most once per this many bytes.
const DOWNLOAD_EVENT_STEP: u64 = 1024 * 1024;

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
        Self {
            repo: RELEASE_REPO.to_string(),
            api_base: PRODUCTION_API_BASE.to_string(),
            web_base: PRODUCTION_WEB_BASE.to_string(),
            public_keys: std::iter::once(RELEASE_PUBLIC_KEY_B64)
                .chain(RELEASE_NEXT_PUBLIC_KEYS_B64.iter().copied())
                .map(str::to_string)
                .collect(),
            allow_loopback_for_test: false,
        }
    }

    /// What the CLI/GUI use: always [`Self::production`]. Production binaries never allow an
    /// environment variable to redirect updates or enable loopback HTTP; tests inject a custom
    /// [`ReleaseSourceConfig`] directly.
    pub fn resolve() -> Self {
        Self::production()
    }

    fn public_key_refs(&self) -> Vec<&str> {
        self.public_keys.iter().map(String::as_str).collect()
    }
}

impl ReleaseInfo {
    /// URL of `name`: the API's `browser_download_url` when listed, else the canonical
    /// `{web_base}/{repo}/releases/download/{tag}/{name}`.
    pub fn asset_url(&self, config: &ReleaseSourceConfig, name: &str) -> String {
        if let Some(asset) = self.assets.iter().find(|a| a.name == name) {
            return asset.url.clone();
        }
        format!(
            "{}/{}/releases/download/{}/{}",
            config.web_base.trim_end_matches('/'),
            config.repo,
            self.tag,
            name
        )
    }
}

/// A classified, redacted updater error.
fn update_err(kind: UpdateFailureKind, message: impl AsRef<str>) -> UpdateError {
    SelfUpdateError::new(kind, redact_log_line(message.as_ref()))
}

/// An I/O failure: a full disk is `DiskFull`, everything else `Other`.
fn io_failure(context: &str, err: &std::io::Error) -> UpdateError {
    if err.kind() == std::io::ErrorKind::StorageFull {
        update_err(
            UpdateFailureKind::DiskFull,
            format!("디스크 공간이 부족해 업데이트를 준비하지 못했습니다 ({context})"),
        )
    } else {
        update_err(UpdateFailureKind::Other, format!("{context}: {err}"))
    }
}

/// [`io_failure`] for an `anyhow` error that may wrap an `io::Error`.
fn anyhow_failure(context: &str, err: &anyhow::Error) -> UpdateError {
    match err.chain().find_map(|e| e.downcast_ref::<std::io::Error>()) {
        Some(io) if io.kind() == std::io::ErrorKind::StorageFull => io_failure(context, io),
        _ => update_err(UpdateFailureKind::Other, format!("{context}: {err:#}")),
    }
}

fn cancelled() -> UpdateError {
    update_err(UpdateFailureKind::Other, "업데이트를 취소했습니다")
}

fn check_cancel(cancel: &AtomicBool) -> UpdateResult<()> {
    if cancel.load(Ordering::SeqCst) {
        Err(cancelled())
    } else {
        Ok(())
    }
}

/// The exact bytes signed for a release: binds the tag so an old signature cannot be replayed.
pub fn release_signature_message(tag: &str, checksums_bytes: &[u8]) -> Vec<u8> {
    [format!("teamproxy-release-v1\nversion {tag}\n").as_bytes(), checksums_bytes].concat()
}

/// Sign `SHA256SUMS.txt` for `tag` (Base64 64-byte signature). Shared by `xtask sign-checksums`.
pub fn sign_checksums_ed25519(tag: &str, checksums_bytes: &[u8], seed_32: &[u8; 32]) -> String {
    let key = SigningKey::from_bytes(seed_32);
    let signature = key.sign(&release_signature_message(tag, checksums_bytes));
    base64::engine::general_purpose::STANDARD.encode(signature.to_bytes())
}

fn decode_public_key(index: usize, key_b64: &str) -> anyhow::Result<VerifyingKey> {
    let bad = || anyhow!("릴리스 공개키 {}번째의 형식이 올바르지 않습니다 (Base64 32바이트 Ed25519 키 필요)", index + 1);
    let bytes = base64::engine::general_purpose::STANDARD.decode(key_b64.trim()).map_err(|_| bad())?;
    let bytes: [u8; 32] = bytes.as_slice().try_into().map_err(|_| bad())?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| bad())
}

/// Verify a detached signature against any of `public_keys_b64`.
pub fn verify_checksums_ed25519(
    tag: &str,
    checksums_bytes: &[u8],
    sig_text: &str,
    public_keys_b64: &[&str],
) -> anyhow::Result<()> {
    if public_keys_b64.is_empty() {
        bail!("릴리스 서명 공개키 목록이 비어 있어 검증할 수 없습니다");
    }
    // Every embedded key must be well-formed: a broken one is a build bug, never silently skipped.
    let keys = public_keys_b64
        .iter()
        .enumerate()
        .map(|(i, k)| decode_public_key(i, k))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(sig_text.trim())
        .map_err(|_| anyhow!("릴리스 서명({CHECKSUMS_SIG_NAME})이 올바른 Base64가 아닙니다"))?;
    let signature = Signature::from_slice(&sig_bytes)
        .map_err(|_| anyhow!("릴리스 서명 길이가 올바르지 않습니다 (64바이트 필요, {}바이트)", sig_bytes.len()))?;
    let message = release_signature_message(tag, checksums_bytes);
    if keys.iter().any(|key| key.verify_strict(&message, &signature).is_ok()) {
        Ok(())
    } else {
        bail!("릴리스 서명이 {tag}의 {CHECKSUMS_NAME}와 일치하지 않습니다 (변조되었거나 다른 키·다른 버전의 서명)")
    }
}

/// Parse a release signing key file: Base64 of a 32-byte seed or a 64-byte keypair (seed first).
pub fn parse_ed25519_signing_key(text: &str) -> anyhow::Result<[u8; 32]> {
    // Error messages never echo the key material.
    let compact: String = text.split_whitespace().collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|_| anyhow!("서명 키 파일이 올바른 Base64가 아닙니다"))?;
    let mut seed = [0u8; 32];
    match bytes.len() {
        32 => seed.copy_from_slice(&bytes),
        64 => {
            seed.copy_from_slice(&bytes[..32]);
            let derived = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
            if !bool::from(derived.as_slice().ct_eq(&bytes[32..])) {
                bail!("서명 키 파일의 공개키 절반이 개인키(seed)와 맞지 않습니다");
            }
        }
        n => bail!("서명 키 길이가 올바르지 않습니다 ({n}바이트 — 32바이트 seed 또는 64바이트 keypair 필요)"),
    }
    Ok(seed)
}

/// Base64 public key for a seed (lets `xtask` refuse a key that does not match the embedded one).
pub fn public_key_b64_from_seed(seed_32: &[u8; 32]) -> String {
    let public = SigningKey::from_bytes(seed_32).verifying_key();
    base64::engine::general_purpose::STANDARD.encode(public.to_bytes())
}

/// `<64-hex>  <name>` / `<64-hex> *<name>` lines → `name → lowercase hex`; bad lines are skipped.
/// Fails if the same filename appears more than once with conflicting hashes.
pub fn parse_sha256sums(text: &str) -> anyhow::Result<HashMap<String, String>> {
    let mut out: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let (Some(hash), Some(rest)) = (line.get(..64), line.get(64..)) else {
            continue;
        };
        if !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        // GNU coreutils: one separator space, then ' ' (text mode) or '*' (binary mode).
        let Some(name) = rest.strip_prefix(' ').and_then(|r| r.strip_prefix(' ').or_else(|| r.strip_prefix('*'))) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let lower = hash.to_ascii_lowercase();
        if let Some(prev) = out.get(name) {
            if prev != &lower {
                bail!("{CHECKSUMS_NAME}에 {name}의 서로 다른 SHA-256 값이 중복되어 거부했습니다");
            }
            continue;
        }
        out.insert(name.to_string(), lower);
    }
    Ok(out)
}

/// Streaming SHA-256 of `path` compared (case-insensitive, constant time) with `expected_hex`.
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> anyhow::Result<()> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("기대 SHA-256 값의 형식이 올바르지 않습니다 (64자리 16진수 필요)");
    }
    let mut file = std::fs::File::open(path).with_context(|| format!("파일 열기 실패: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).with_context(|| format!("파일 읽기 실패: {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    if bool::from(actual.as_bytes().ct_eq(expected.as_bytes())) {
        Ok(())
    } else {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        bail!("SHA-256 체크섬이 일치하지 않습니다: {name}")
    }
}

/// One dot-separated pre-release identifier. Variant order gives semver precedence:
/// numeric identifiers sort below alphanumeric ones.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PreReleaseId {
    Numeric(u64),
    Alpha(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    core: [u64; 3],
    /// Empty = a release.
    pre: Vec<PreReleaseId>,
}

impl SemVer {
    /// `[v]MAJOR[.MINOR[.PATCH]][-PRE][+BUILD]`; missing minor/patch count as 0.
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
        let text = text.split('+').next()?;
        let (core_text, pre_text) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let parts: Vec<&str> = core_text.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return None;
        }
        let mut core = [0u64; 3];
        for (slot, part) in core.iter_mut().zip(&parts) {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            *slot = part.parse().ok()?;
        }
        let mut pre = Vec::new();
        if let Some(pre_text) = pre_text {
            for id in pre_text.split('.') {
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return None;
                }
                pre.push(if id.bytes().all(|b| b.is_ascii_digit()) {
                    PreReleaseId::Numeric(id.parse().ok()?)
                } else {
                    PreReleaseId::Alpha(id.to_string())
                });
            }
        }
        Some(Self { core, pre })
    }

    fn precedence(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        self.core.cmp(&other.core).then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => self.pre.cmp(&other.pre),
        })
    }
}

/// Strictly newer? (`v` prefix ignored, release > pre-release, equal/older → `false`).
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (SemVer::parse(current), SemVer::parse(latest)) {
        (Some(current), Some(latest)) => latest.precedence(&current) == std::cmp::Ordering::Greater,
        // Never offer an update based on a version we cannot read.
        _ => false,
    }
}

pub fn release_asset_name(version: &str, kind: ReleaseAssetKind) -> String {
    match kind {
        ReleaseAssetKind::MacosAppZip { arch } => format!("TeamProxy-{version}-macos-{arch}.app.zip"),
        ReleaseAssetKind::WindowsZip { arch } => format!("TeamProxy-{version}-windows-{arch}.zip"),
        ReleaseAssetKind::LinuxDesktopTarGz { arch } => format!("TeamProxy-{version}-linux-{arch}.tar.gz"),
        ReleaseAssetKind::LinuxMuslCliTarGz { arch } => format!("TeamProxy-{version}-linux-{arch}-musl-cli.tar.gz"),
    }
}

/// The release archive a target installs from (`None` for `Unsupported` / macOS standalone CLI).
pub fn asset_kind_for_target(target: &SelfUpdateTarget) -> Option<ReleaseAssetKind> {
    match target {
        SelfUpdateTarget::MacosAppBundle { arch, .. } => Some(ReleaseAssetKind::MacosAppZip { arch: arch.clone() }),
        SelfUpdateTarget::WindowsDesktop { arch, .. } => Some(ReleaseAssetKind::WindowsZip { arch: arch.clone() }),
        SelfUpdateTarget::LinuxDesktop { arch, .. } => Some(ReleaseAssetKind::LinuxDesktopTarGz { arch: arch.clone() }),
        SelfUpdateTarget::LinuxStaticCli { arch, .. } => Some(ReleaseAssetKind::LinuxMuslCliTarGz { arch: arch.clone() }),
        SelfUpdateTarget::UnixCliBinary { .. } | SelfUpdateTarget::Unsupported(_) => None,
    }
}

/// Korean one-line explanation for an unsupported install.
pub fn unsupported_reason_message(reason: UnsupportedInstallReason) -> &'static str {
    match reason {
        UnsupportedInstallReason::TempFolder => {
            "임시 폴더(압축 파일 안 등)에서 실행 중이라 자동 업데이트할 수 없습니다 — 압축을 풀어 고정된 폴더로 옮긴 뒤 실행하세요"
        }
        UnsupportedInstallReason::MacAppTranslocation => {
            "macOS 앱 격리(App Translocation) 상태로 실행 중입니다 — TeamProxy.app을 응용 프로그램 폴더로 옮긴 뒤 다시 실행하세요"
        }
        UnsupportedInstallReason::ReadOnlyVolume => {
            "읽기 전용 볼륨(DMG 등)이나 패키지 관리자(Homebrew·Nix) 경로에서 실행 중입니다 — 패키지 관리자로 업데이트하거나 응용 프로그램 폴더로 복사한 뒤 실행하세요"
        }
        UnsupportedInstallReason::DevBuild => {
            "개발 빌드(target/debug·target/release)는 자동 업데이트하지 않습니다 — 릴리스 패키지로 설치한 TeamProxy에서 사용하세요"
        }
        UnsupportedInstallReason::Unknown => {
            "설치 형태를 알 수 없어 자동 업데이트할 수 없습니다 — 릴리스 페이지에서 새 버전을 내려받아 설치하세요"
        }
    }
}

/// Guidance for the macOS standalone CLI, which has no self-update release asset.
const UNIX_CLI_UNSUPPORTED_MESSAGE: &str =
    "macOS 단독 CLI 실행 파일은 자체 업데이트 파일이 없습니다 — TeamProxy.app(응용 프로그램 폴더)으로 설치하면 자동 업데이트됩니다";

/// Why no release can ever be installed over `target` (`None`: the updater has an archive for it).
pub fn unsupported_install_message(target: &SelfUpdateTarget) -> Option<&'static str> {
    match target {
        SelfUpdateTarget::Unsupported(reason) => Some(unsupported_reason_message(*reason)),
        target => asset_kind_for_target(target).is_none().then_some(UNIX_CLI_UNSUPPORTED_MESSAGE),
    }
}

/// Would trying the same release again fail the same way? A refused signature / checksum /
/// address or an install that cannot be replaced is final for that release; a lost network, a
/// held lock, a full disk or a read-only folder may be gone by the next check.
pub fn failure_is_final(kind: UpdateFailureKind) -> bool {
    match kind {
        UpdateFailureKind::Security | UpdateFailureKind::UnsupportedPath => true,
        UpdateFailureKind::Network
        | UpdateFailureKind::Unwritable
        | UpdateFailureKind::DiskFull
        | UpdateFailureKind::Other => false,
    }
}

/// `https` + port 443 + exact allow-listed host (no userinfo); loopback `http` only with the test seam.
pub fn validate_release_url(url: &str, allow_loopback_for_test: bool) -> UpdateResult<()> {
    crate::cli_tools::validate_installer_url(url, ALLOWED_RELEASE_HOSTS, allow_loopback_for_test)
        .map(|_| ())
        .map_err(|e| update_err(UpdateFailureKind::Security, format!("업데이트 주소가 거부되었습니다: {e}")))
}

/// A redirect hop the release policy refused (found again in the `reqwest` error chain).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct RedirectRefused(String);

/// Pure-Rust TLS client whose redirect policy re-validates every hop *before* connecting to it.
fn release_client(allow_loopback: bool, total_timeout: Option<Duration>) -> UpdateResult<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_RELEASE_REDIRECTS {
            return attempt.error(RedirectRefused(format!(
                "리다이렉트가 너무 많습니다 (최대 {MAX_RELEASE_REDIRECTS}회)"
            )));
        }
        match validate_release_url(attempt.url().as_str(), allow_loopback) {
            Ok(()) => attempt.follow(),
            Err(e) => attempt.error(RedirectRefused(format!("리다이렉트를 차단했습니다 — {}", e.message))),
        }
    });
    let tls = crate::tls::build_rustls_client_config(&[b"http/1.1"]);
    let mut builder = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(policy)
        .user_agent(format!("teamproxy/{CURRENT_VERSION}"))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_IDLE_TIMEOUT);
    if let Some(total) = total_timeout {
        builder = builder.timeout(total);
    }
    if allow_loopback {
        // A loopback mock server is never reached through a proxy.
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| {
            let e = e.without_url();
            update_err(UpdateFailureKind::Other, format!("업데이트 HTTP 클라이언트를 준비하지 못했습니다: {e}"))
        })
}

/// Classify a failed request: a refused redirect is `Security`, everything else `Network`.
/// Strips request URLs via `without_url()` so signed download query parameters (e.g. `X-Amz-Signature`)
/// never leak into errors or logs.
fn request_failure(what: &str, err: reqwest::Error) -> UpdateError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(e) = source {
        if let Some(refused) = e.downcast_ref::<RedirectRefused>() {
            return update_err(UpdateFailureKind::Security, format!("{what}을(를) 중단했습니다: {refused}"));
        }
        source = e.source();
    }
    if err.is_timeout() {
        return update_err(UpdateFailureKind::Network, format!("{what} 시간이 초과되었습니다"));
    }
    let err = err.without_url();
    let mut detail = err.to_string();
    let mut source = std::error::Error::source(&err);
    while let Some(e) = source {
        detail.push_str(": ");
        detail.push_str(&e.to_string());
        source = e.source();
    }
    update_err(UpdateFailureKind::Network, format!("{what}에 실패했습니다: {detail}"))
}

/// Validated GET (the final URL is re-checked after redirects as defense in depth).
async fn release_get(
    client: &reqwest::Client,
    url: &str,
    accept: Option<&str>,
    allow_loopback: bool,
    what: &str,
) -> UpdateResult<reqwest::Response> {
    validate_release_url(url, allow_loopback)?;
    let mut request = client.get(url);
    if let Some(accept) = accept {
        request = request.header(reqwest::header::ACCEPT, accept);
    }
    let resp = request.send().await.map_err(|e| request_failure(what, e))?;
    validate_release_url(resp.url().as_str(), allow_loopback)?;
    Ok(resp)
}

fn http_status_failure(what: &str, status: reqwest::StatusCode) -> UpdateError {
    update_err(UpdateFailureKind::Network, format!("{what}에 실패했습니다 (HTTP {})", status.as_u16()))
}

fn too_big(what: &str, max: u64) -> UpdateError {
    update_err(
        UpdateFailureKind::Security,
        format!("{what}이(가) 허용 크기(최대 {} KiB)를 넘어 거부했습니다", max.div_ceil(1024)),
    )
}

/// Read a whole (small) body, refusing anything over `max` by `Content-Length` or by actual bytes.
async fn read_body_capped(mut resp: reqwest::Response, max: usize, what: &str) -> UpdateResult<Vec<u8>> {
    if resp.content_length().is_some_and(|len| len > max as u64) {
        return Err(too_big(what, max as u64));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| request_failure(what, e))? {
        if body.len() + chunk.len() > max {
            return Err(too_big(what, max as u64));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Wait on `fut` while polling `cancel` every `CANCEL_POLL` and enforcing a whole-operation `deadline`.
async fn await_with_cancel_and_deadline<T>(
    fut: impl std::future::Future<Output = T>,
    cancel: &AtomicBool,
    deadline: tokio::time::Instant,
    what: &str,
) -> UpdateResult<T> {
    check_cancel(cancel)?;
    tokio::pin!(fut);
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(update_err(UpdateFailureKind::Network, format!("{what} 시간이 초과되었습니다")));
        }
        tokio::select! {
            res = &mut fut => return Ok(res),
            _ = tokio::time::sleep_until(deadline) => {
                return Err(update_err(UpdateFailureKind::Network, format!("{what} 시간이 초과되었습니다")));
            }
            _ = tokio::time::sleep(CANCEL_POLL) => check_cancel(cancel)?,
        }
    }
}

struct SmallDownload<'a> {
    max: usize,
    allow_loopback: bool,
    what: &'a str,
    missing_is_security: bool,
    timeout: Duration,
}

async fn download_small(
    client: &reqwest::Client,
    url: &str,
    opts: SmallDownload<'_>,
    cancel: &AtomicBool,
) -> UpdateResult<Vec<u8>> {
    let SmallDownload { max, allow_loopback, what, missing_is_security, timeout } = opts;
    check_cancel(cancel)?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut resp = await_with_cancel_and_deadline(
        release_get(client, url, None, allow_loopback, what),
        cancel,
        deadline,
        what,
    )
    .await??;
    if !resp.status().is_success() {
        if missing_is_security && matches!(resp.status(), reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE) {
            return Err(update_err(
                UpdateFailureKind::Security,
                format!("{what}이(가) 릴리스에 없어 서명을 검증할 수 없습니다 (HTTP {})", resp.status().as_u16()),
            ));
        }
        return Err(http_status_failure(what, resp.status()));
    }
    if resp.content_length().is_some_and(|len| len > max as u64) {
        return Err(too_big(what, max as u64));
    }
    let mut body = Vec::new();
    loop {
        let next = await_with_cancel_and_deadline(resp.chunk(), cancel, deadline, what)
            .await?
            .map_err(|e| request_failure(what, e))?;
        let Some(chunk) = next else {
            break;
        };
        if body.len() + chunk.len() > max {
            return Err(too_big(what, max as u64));
        }
        body.extend_from_slice(&chunk);
    }
    if missing_is_security && body.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(update_err(
            UpdateFailureKind::Security,
            format!("{what}이(가) 비어 있어 서명을 검증할 수 없습니다"),
        ));
    }
    Ok(body)
}

/// Stream `url` into a new file at `dest`: `Content-Length` and actual bytes both capped at `max`,
/// `progress(received, total)` after every chunk, `cancel` honoured even while the server stalls.
async fn download_to_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    max: u64,
    allow_loopback: bool,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
) -> UpdateResult<u64> {
    use tokio::io::AsyncWriteExt as _;
    let what = "업데이트 파일 다운로드";
    check_cancel(cancel)?;
    let header_deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT + READ_IDLE_TIMEOUT;
    let mut resp = await_with_cancel_and_deadline(
        release_get(client, url, Some("application/octet-stream"), allow_loopback, what),
        cancel,
        header_deadline,
        what,
    )
    .await??;
    if !resp.status().is_success() {
        return Err(http_status_failure(what, resp.status()));
    }
    let total = resp.content_length();
    if total.is_some_and(|t| t > max) {
        return Err(too_big("업데이트 파일", max));
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .await
        .map_err(|e| io_failure("업데이트 파일을 만들지 못했습니다", &e))?;
    let mut received = 0u64;
    progress(0, total);
    loop {
        check_cancel(cancel)?;
        let next = {
            let chunk = resp.chunk();
            tokio::pin!(chunk);
            loop {
                tokio::select! {
                    r = &mut chunk => break r,
                    _ = tokio::time::sleep(CANCEL_POLL) => check_cancel(cancel)?,
                }
            }
        };
        let Some(bytes) = next.map_err(|e| request_failure(what, e))? else {
            break;
        };
        received += bytes.len() as u64;
        if received > max {
            return Err(too_big("업데이트 파일", max));
        }
        file.write_all(&bytes)
            .await
            .map_err(|e| io_failure("업데이트 파일을 쓰지 못했습니다", &e))?;
        progress(received, total);
    }
    file.flush().await.map_err(|e| io_failure("업데이트 파일을 쓰지 못했습니다", &e))?;
    file.sync_all().await.map_err(|e| io_failure("업데이트 파일을 쓰지 못했습니다", &e))?;
    if total.is_some_and(|t| t != received) {
        return Err(update_err(UpdateFailureKind::Network, "업데이트 파일 다운로드가 중간에 끊겼습니다"));
    }
    Ok(received)
}

/// GitHub API `releases/latest` JSON (only the fields the updater reads).
#[derive(Debug, serde::Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

/// A tag the updater can bind a signature to and put into URLs: short, URL-safe, semver.
fn is_valid_release_tag(tag: &str) -> bool {
    (1..=64).contains(&tag.len())
        && tag.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
        && SemVer::parse(tag).is_some()
}

fn version_from_tag(tag: &str) -> String {
    tag.strip_prefix(['v', 'V']).unwrap_or(tag).to_string()
}

/// First lines of the release notes (the full text lives on the release page).
fn summarize_notes(body: &str) -> String {
    const MAX_LINES: usize = 12;
    const MAX_CHARS: usize = 800;
    let summary = body
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .take(MAX_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    match summary.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &summary[..cut]),
        None => summary,
    }
}

fn parse_api_release(body: &[u8]) -> Result<ReleaseInfo, String> {
    let api: ApiRelease = serde_json::from_slice(body).map_err(|e| format!("릴리스 JSON을 해석하지 못했습니다: {e}"))?;
    let tag = api.tag_name.trim().to_string();
    if !is_valid_release_tag(&tag) {
        return Err(format!("릴리스 태그 형식이 올바르지 않습니다: {tag}"));
    }
    Ok(ReleaseInfo {
        version: version_from_tag(&tag),
        assets: api
            .assets
            .into_iter()
            .map(|a| ReleaseAsset { name: a.name, url: a.browser_download_url, size: a.size })
            .collect(),
        notes: api.body.as_deref().map(summarize_notes).unwrap_or_default(),
        tag,
        via_fallback: false,
    })
}

/// `…/releases/tag/<tag>` → `<tag>` (validated).
fn tag_from_release_page_url(url: &url::Url) -> Option<String> {
    const MARKER: &str = "/releases/tag/";
    let path = url.path();
    let start = path.rfind(MARKER)? + MARKER.len();
    let tag = path[start..].trim_end_matches('/');
    (!tag.contains('/') && is_valid_release_tag(tag)).then(|| tag.to_string())
}

/// GitHub API first; on 403/429/bad JSON fall back to the HTML `/releases/latest` redirect.
pub async fn fetch_latest_release_with(config: &ReleaseSourceConfig) -> UpdateResult<ReleaseInfo> {
    let allow = config.allow_loopback_for_test;
    let client = release_client(allow, Some(LOOKUP_TIMEOUT))?;
    let what = "최신 릴리스 확인";
    let api_url = format!("{}/repos/{}/releases/latest", config.api_base.trim_end_matches('/'), config.repo);
    let resp = release_get(&client, &api_url, Some("application/vnd.github+json"), allow, what).await?;
    let status = resp.status();
    let fallback_reason = if status.is_success() {
        let body = read_body_capped(resp, MAX_API_BYTES, "릴리스 정보").await?;
        match parse_api_release(&body) {
            Ok(release) => return Ok(release),
            Err(reason) => reason,
        }
    } else if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        format!("GitHub API 응답 HTTP {} (요청 한도)", status.as_u16())
    } else {
        return Err(http_status_failure(what, status));
    };
    tracing::info!("{}", redact_log_line(&format!("릴리스 API 대신 웹 리다이렉트로 확인합니다: {fallback_reason}")));

    let web_url = format!("{}/{}/releases/latest", config.web_base.trim_end_matches('/'), config.repo);
    let resp = release_get(&client, &web_url, Some("text/html"), allow, what).await?;
    if !resp.status().is_success() {
        return Err(http_status_failure(what, resp.status()));
    }
    let tag = tag_from_release_page_url(resp.url()).ok_or_else(|| {
        update_err(
            UpdateFailureKind::Network,
            format!("최신 릴리스 태그를 찾지 못했습니다 (최종 주소: {})", resp.url().path()),
        )
    })?;
    Ok(ReleaseInfo {
        version: version_from_tag(&tag),
        tag,
        assets: Vec::new(),
        notes: String::new(),
        via_fallback: true,
    })
}

pub async fn fetch_latest_release() -> UpdateResult<ReleaseInfo> {
    fetch_latest_release_with(&ReleaseSourceConfig::production()).await
}

/// Verify that `release.tag` is valid and `release.version` matches `version_from_tag(&release.tag)`.
fn trusted_release_version(release: &ReleaseInfo) -> UpdateResult<String> {
    if !is_valid_release_tag(&release.tag) {
        return Err(update_err(
            UpdateFailureKind::Security,
            format!("릴리스 태그 형식이 올바르지 않습니다: {}", release.tag),
        ));
    }
    let expected = version_from_tag(&release.tag);
    if release.version.trim() != expected {
        return Err(update_err(
            UpdateFailureKind::Security,
            format!(
                "릴리스 버전({})이 서명 태그({})와 일치하지 않아 거부했습니다",
                release.version, release.tag
            ),
        ));
    }
    Ok(expected)
}

/// Compare a fetched release with the running install.
pub fn evaluate_update(current_version: &str, release: &ReleaseInfo, target: &SelfUpdateTarget) -> UpdateInfo {
    let trusted_ver = match trusted_release_version(release) {
        Ok(ver) => ver,
        Err(err) => {
            return UpdateInfo {
                current: current_version.to_string(),
                latest: release.version.trim().to_string(),
                update_available: false,
                supported: false,
                asset: None,
                reason: Some(err.message),
                release: release.clone(),
            };
        }
    };
    let (asset, reason) = match asset_kind_for_target(target) {
        None => (None, unsupported_install_message(target).map(str::to_string)),
        Some(kind) => {
            let name = release_asset_name(&trusted_ver, kind);
            // The API lists the release's files; the HTML fallback cannot, so it trusts the
            // canonical name (a missing file then fails at download, before anything is replaced).
            if release.via_fallback || release.assets.iter().any(|a| a.name == name) {
                (Some(name), None)
            } else {
                (None, Some(format!("최신 릴리스 {}에 이 설치 형태용 파일({name})이 없습니다", release.tag)))
            }
        }
    };
    UpdateInfo {
        current: current_version.to_string(),
        update_available: is_newer_version(current_version, &trusted_ver),
        latest: trusted_ver,
        supported: asset.is_some(),
        asset,
        reason,
        release: release.clone(),
    }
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
    check_cancel(&cancel)?;
    let work_dir = teamproxy_platform::create_unique_private_dir(work_root, "teamproxy-update-")
        .map_err(|e| anyhow_failure("업데이트 작업 폴더를 만들지 못했습니다", &e))?;
    // Removed on every way out (error, cancellation, dropped future) until handed to the caller.
    let mut guard = WorkDirGuard(Some(work_dir.clone()));
    let staged = stage_into(config, release, kind, &work_dir, progress, &cancel).await?;
    guard.0 = None;
    Ok(staged)
}

/// Deletes the work dir unless disarmed (`.0 = None`).
struct WorkDirGuard(Option<PathBuf>);

impl Drop for WorkDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

async fn stage_into(
    config: &ReleaseSourceConfig,
    release: &ReleaseInfo,
    kind: ReleaseAssetKind,
    work_dir: &Path,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
) -> UpdateResult<StagedUpdate> {
    let allow = config.allow_loopback_for_test;
    let trusted_version = trusted_release_version(release)?;
    let asset_name = release_asset_name(&trusted_version, kind.clone());
    let client = release_client(allow, None)?;

    // ① + ② The signed checksum list comes first; nothing else is requested unless it verifies.
    let sums = download_small(
        &client,
        &release.asset_url(config, CHECKSUMS_NAME),
        SmallDownload {
            max: MAX_CHECKSUM_BYTES,
            allow_loopback: allow,
            what: CHECKSUMS_NAME,
            missing_is_security: false,
            timeout: LOOKUP_TIMEOUT,
        },
        cancel,
    )
    .await?;
    let sig = download_small(
        &client,
        &release.asset_url(config, CHECKSUMS_SIG_NAME),
        SmallDownload {
            max: MAX_SIGNATURE_BYTES,
            allow_loopback: allow,
            what: CHECKSUMS_SIG_NAME,
            missing_is_security: true,
            timeout: LOOKUP_TIMEOUT,
        },
        cancel,
    )
    .await?;
    let security = |message: String| update_err(UpdateFailureKind::Security, message);
    let sig_text = std::str::from_utf8(&sig).map_err(|_| security(format!("{CHECKSUMS_SIG_NAME}이(가) 텍스트가 아닙니다")))?;
    verify_checksums_ed25519(&release.tag, &sums, sig_text, &config.public_key_refs())
        .map_err(|e| security(format!("릴리스 서명 검증에 실패해 업데이트를 중단했습니다: {e:#}")))?;
    let sums_text = std::str::from_utf8(&sums).map_err(|_| security(format!("{CHECKSUMS_NAME}이(가) 텍스트가 아닙니다")))?;
    let expected = parse_sha256sums(sums_text)
        .map_err(|e| security(format!("{CHECKSUMS_NAME} 해석 실패: {e:#}")))?
        .remove(&asset_name)
        .ok_or_else(|| security(format!("서명된 {CHECKSUMS_NAME}에 {asset_name}이(가) 없습니다")))?;
    check_cancel(cancel)?;

    // ③ Bounded streaming download.
    let archive = work_dir.join(&asset_name);
    download_to_file(
        &client,
        &release.asset_url(config, &asset_name),
        &archive,
        MAX_RELEASE_ASSET_BYTES,
        allow,
        progress,
        cancel,
    )
    .await?;
    check_cancel(cancel)?;

    // ④ + ⑤ Hash and extract off the async runtime.
    let staged_dir = work_dir.join("staged");
    let (archive_path, staged_path, name) = (archive.clone(), staged_dir.clone(), asset_name.clone());
    tokio::task::spawn_blocking(move || {
        verify_file_sha256(&archive_path, &expected)
            .map_err(|e| update_err(UpdateFailureKind::Security, format!("{name} 검증에 실패했습니다: {e:#}")))?;
        extract_release_archive(&archive_path, &kind, &staged_path, MAX_EXTRACTED_BYTES)
    })
    .await
    .map_err(|e| update_err(UpdateFailureKind::Other, format!("업데이트 압축 해제 작업이 중단되었습니다: {e}")))??;
    // The verified archive is no longer needed once extracted.
    let _ = std::fs::remove_file(&archive);

    Ok(StagedUpdate {
        tag: release.tag.clone(),
        version: trusted_version,
        asset_name,
        work_dir: work_dir.to_path_buf(),
        staged_dir,
    })
}

fn unsafe_archive(entry: &str, why: &str) -> UpdateError {
    update_err(
        UpdateFailureKind::Security,
        format!("업데이트 압축 파일에 안전하지 않은 항목이 있어 거부했습니다 ({entry}: {why})"),
    )
}

/// An archive entry name → a relative path that stays inside the extraction root.
/// Refuses `..`, absolute paths, drive letters / any `:`, backslashes and NUL.
/// `Ok(empty)` means the root itself (e.g. `./`).
fn safe_entry_path(name: &str) -> Result<PathBuf, &'static str> {
    if name.is_empty() {
        return Err("빈 경로");
    }
    if name.contains('\0') {
        return Err("NUL 문자");
    }
    if name.contains('\\') {
        return Err("역슬래시 경로");
    }
    if name.contains(':') {
        return Err("드라이브 문자 또는 콜론");
    }
    if name.starts_with('/') {
        return Err("절대 경로");
    }
    let mut out = PathBuf::new();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err("상위 경로(..)"),
            normal => out.push(normal),
        }
    }
    Ok(out)
}

/// A symlink at `link_rel` pointing at `target` must resolve inside the root. `..` is allowed only
/// as leading components (so resolution never climbs out through another symlink), and the climb
/// may not go above the root.
fn check_link_target(link_rel: &Path, target: &str) -> Result<(), &'static str> {
    if target.is_empty() || target.contains('\0') || target.contains('\\') || target.contains(':') {
        return Err("링크 대상 형식 오류");
    }
    if target.starts_with('/') {
        return Err("절대 경로를 가리키는 링크");
    }
    let mut depth = link_rel.components().count().saturating_sub(1);
    let mut descended = false;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if descended => return Err("링크 대상 중간의 상위 경로(..)"),
            ".." => depth = depth.checked_sub(1).ok_or("압축 폴더 밖을 가리키는 링크")?,
            _ => {
                descended = true;
                depth += 1;
            }
        }
    }
    Ok(())
}

/// Every existing ancestor of `rel` under `root` must be a real directory (never written through a symlink).
fn check_no_symlink_parents(root: &Path, rel: &Path) -> Result<(), &'static str> {
    let mut current = root.to_path_buf();
    let Some(parent) = rel.parent() else { return Ok(()) };
    for component in parent.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Err("링크를 거치는 경로"),
            Ok(meta) if !meta.is_dir() => return Err("파일 아래의 경로"),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

fn extract_release_archive(archive: &Path, kind: &ReleaseAssetKind, dest: &Path, max_bytes: u64) -> UpdateResult<()> {
    std::fs::create_dir(dest).map_err(|e| io_failure("압축 해제 폴더를 만들지 못했습니다", &e))?;
    match kind {
        ReleaseAssetKind::LinuxDesktopTarGz { .. } | ReleaseAssetKind::LinuxMuslCliTarGz { .. } => {
            extract_tar_gz(archive, dest, max_bytes)
        }
        ReleaseAssetKind::WindowsZip { .. } => scan_zip(archive, ZipScan::Extract(dest), max_bytes),
        ReleaseAssetKind::MacosAppZip { .. } => {
            // `ditto` keeps the code signature, symlinks and xattrs; every entry is vetted first.
            scan_zip(archive, ZipScan::ValidateOnly, max_bytes)?;
            teamproxy_platform::extract_macos_app_zip(archive, dest).map_err(|e| update_err(e.kind, e.message))
        }
    }
}

fn read_archive_failure(e: &std::io::Error) -> UpdateError {
    io_failure("업데이트 압축 파일을 읽지 못했습니다", e)
}

/// Extract a `.tar.gz` into `dest` with per-entry path/link checks and a cumulative size cap.
pub fn extract_tar_gz(archive: &Path, dest: &Path, max_bytes: u64) -> UpdateResult<()> {
    let file = std::fs::File::open(archive).map_err(|e| read_archive_failure(&e))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(std::io::BufReader::new(file)));
    tar.set_preserve_permissions(false); // keep rwx bits only (no setuid/setgid/sticky)
    tar.set_overwrite(false);
    let mut total = 0u64;
    let entries = tar.entries().map_err(|e| read_archive_failure(&e))?;
    for (count, entry) in entries.enumerate() {
        if count >= MAX_ARCHIVE_ENTRIES {
            return Err(unsafe_archive("…", "항목 수가 너무 많음"));
        }
        let mut entry = entry.map_err(|e| read_archive_failure(&e))?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_pax_global_extensions()
            || entry_type.is_pax_local_extensions()
            || entry_type.is_gnu_longname()
            || entry_type.is_gnu_longlink()
        {
            continue;
        }
        let raw = entry.path_bytes().into_owned();
        let name = String::from_utf8(raw).map_err(|_| unsafe_archive("?", "UTF-8이 아닌 경로"))?;
        let rel = safe_entry_path(&name).map_err(|why| unsafe_archive(&name, why))?;
        if rel.as_os_str().is_empty() {
            if entry_type.is_dir() {
                continue;
            }
            return Err(unsafe_archive(&name, "빈 경로"));
        }
        check_no_symlink_parents(dest, &rel).map_err(|why| unsafe_archive(&name, why))?;
        let dst = dest.join(&rel);
        let existing = std::fs::symlink_metadata(&dst).ok();
        if entry_type.is_dir() {
            match existing {
                Some(meta) if meta.is_dir() => continue,
                Some(_) => return Err(unsafe_archive(&name, "같은 이름의 항목이 이미 있음")),
                None => {
                    std::fs::create_dir_all(&dst).map_err(|e| io_failure("압축 해제 폴더를 만들지 못했습니다", &e))?;
                    continue;
                }
            }
        }
        if existing.is_some() {
            return Err(unsafe_archive(&name, "중복 항목"));
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_failure("압축 해제 폴더를 만들지 못했습니다", &e))?;
        }
        if entry_type.is_file() {
            total = total.saturating_add(entry.size());
            if total > max_bytes {
                return Err(unsafe_archive(&name, "압축 해제 크기 상한 초과"));
            }
            // The entry reader yields exactly the declared size, so the cap above bounds the write.
            entry.unpack(&dst).map_err(|e| io_failure("업데이트 파일을 풀지 못했습니다", &e))?;
        } else if entry_type.is_symlink() {
            let target = link_target(&entry).ok_or_else(|| unsafe_archive(&name, "링크 대상 형식 오류"))?;
            check_link_target(&rel, &target).map_err(|why| unsafe_archive(&name, why))?;
            entry.unpack(&dst).map_err(|e| io_failure("업데이트 링크를 만들지 못했습니다", &e))?;
        } else if entry_type.is_hard_link() {
            let target = link_target(&entry).ok_or_else(|| unsafe_archive(&name, "링크 대상 형식 오류"))?;
            let target_rel = safe_entry_path(&target).map_err(|why| unsafe_archive(&name, why))?;
            check_no_symlink_parents(dest, &target_rel).map_err(|why| unsafe_archive(&name, why))?;
            let source = dest.join(&target_rel);
            let is_regular = std::fs::symlink_metadata(&source).is_ok_and(|m| m.is_file());
            if target_rel.as_os_str().is_empty() || !is_regular {
                return Err(unsafe_archive(&name, "압축 안의 일반 파일이 아닌 하드링크 대상"));
            }
            std::fs::hard_link(&source, &dst).map_err(|e| io_failure("업데이트 링크를 만들지 못했습니다", &e))?;
        } else {
            return Err(unsafe_archive(&name, "지원하지 않는 항목 종류"));
        }
    }
    Ok(())
}

fn link_target<R: std::io::Read>(entry: &tar::Entry<'_, R>) -> Option<String> {
    let raw = entry.link_name_bytes()?.into_owned();
    String::from_utf8(raw).ok()
}

/// What [`scan_zip`] does with each vetted entry.
enum ZipScan<'a> {
    /// Check every entry (paths, symlink targets, total size) without writing — the macOS
    /// `.app.zip` is then extracted by `ditto`.
    ValidateOnly,
    /// Extract files and directories into the path (symlinks are refused: Windows zips have none).
    Extract(&'a Path),
}

fn zip_failure(e: &zip::result::ZipError) -> UpdateError {
    update_err(UpdateFailureKind::Other, format!("업데이트 압축 파일(zip)을 읽지 못했습니다: {e}"))
}

/// Copy or sink a single zip entry bounded by `declared.min(remaining) + 1`, so both
/// `ZipScan::ValidateOnly` and `ZipScan::Extract` stop immediately past the declared size
/// instead of decoding up to `remaining` bytes on a forged header.
fn copy_zip_entry_bounded<R: std::io::Read, W: std::io::Write>(
    entry: &mut R,
    dst: &mut W,
    name: &str,
    declared: u64,
    remaining: u64,
    io_context: &str,
) -> UpdateResult<u64> {
    use std::io::Read as _;
    let limit = declared.min(remaining);
    let actual = std::io::copy(&mut entry.take(limit.saturating_add(1)), dst).map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidData {
            unsafe_archive(name, &format!("압축 해제 데이터 이상: {e}"))
        } else {
            io_failure(io_context, &e)
        }
    })?;
    if actual > remaining {
        return Err(unsafe_archive(name, "압축 해제 크기 상한 초과"));
    }
    if actual != declared {
        return Err(unsafe_archive(name, "선언 크기와 실제 크기가 다름"));
    }
    Ok(actual)
}

fn scan_zip(archive: &Path, mode: ZipScan<'_>, max_bytes: u64) -> UpdateResult<()> {
    let file = std::fs::File::open(archive).map_err(|e| read_archive_failure(&e))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| zip_failure(&e))?;
    if zip.len() > MAX_ARCHIVE_ENTRIES {
        return Err(unsafe_archive("…", "항목 수가 너무 많음"));
    }
    let mut total = 0u64;
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut symlink_paths: HashSet<PathBuf> = HashSet::new();
    let mut all_paths: Vec<(String, PathBuf)> = Vec::new();
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|e| zip_failure(&e))?;
        let name = entry.name().map_err(|e| zip_failure(&e))?.to_string();
        let rel = safe_entry_path(&name).map_err(|why| unsafe_archive(&name, why))?;
        if entry.encrypted() {
            return Err(unsafe_archive(&name, "암호화된 항목"));
        }
        if !rel.as_os_str().is_empty() && !seen_paths.insert(rel.clone()) {
            return Err(unsafe_archive(&name, "중복 항목"));
        }
        if !rel.as_os_str().is_empty() {
            all_paths.push((name.clone(), rel.clone()));
        }
        if entry.is_symlink() {
            let ZipScan::ValidateOnly = mode else {
                return Err(unsafe_archive(&name, "zip 안의 심볼릭 링크"));
            };
            let mut target = String::new();
            (&mut entry)
                .take(MAX_LINK_TARGET_BYTES + 1)
                .read_to_string(&mut target)
                .map_err(|_| unsafe_archive(&name, "링크 대상 형식 오류"))?;
            if target.len() as u64 > MAX_LINK_TARGET_BYTES || rel.as_os_str().is_empty() {
                return Err(unsafe_archive(&name, "링크 대상 형식 오류"));
            }
            check_link_target(&rel, &target).map_err(|why| unsafe_archive(&name, why))?;
            symlink_paths.insert(rel);
            continue;
        }
        if entry.is_dir() {
            if let ZipScan::Extract(dest) = mode {
                if !rel.as_os_str().is_empty() {
                    std::fs::create_dir_all(dest.join(&rel))
                        .map_err(|e| io_failure("압축 해제 폴더를 만들지 못했습니다", &e))?;
                }
            }
            continue;
        }
        if rel.as_os_str().is_empty() {
            return Err(unsafe_archive(&name, "빈 경로"));
        }
        let declared = entry.size();
        if total.saturating_add(declared) > max_bytes {
            return Err(unsafe_archive(&name, "압축 해제 크기 상한 초과"));
        }
        match mode {
            ZipScan::ValidateOnly => {
                // Defend against deflate bombs even in validate-only mode: never trust the
                // header's declared size alone; decode up to declared.min(remaining) + 1 bytes.
                let remaining = max_bytes.saturating_sub(total);
                let actual = copy_zip_entry_bounded(
                    &mut entry,
                    &mut std::io::sink(),
                    &name,
                    declared,
                    remaining,
                    "업데이트 압축 파일(zip)을 검증하지 못했습니다",
                )?;
                total = total.saturating_add(actual);
            }
            ZipScan::Extract(dest) => {
                check_no_symlink_parents(dest, &rel).map_err(|why| unsafe_archive(&name, why))?;
                let dst = dest.join(&rel);
                if let Some(parent) = dst.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| io_failure("압축 해제 폴더를 만들지 못했습니다", &e))?;
                }
                let mut out = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dst)
                    .map_err(|e| match e.kind() {
                        std::io::ErrorKind::AlreadyExists => unsafe_archive(&name, "중복 항목"),
                        _ => io_failure("업데이트 파일을 풀지 못했습니다", &e),
                    })?;
                // Never trust the declared size alone: copy at most one byte more and compare.
                let remaining = max_bytes.saturating_sub(total);
                let copied = copy_zip_entry_bounded(
                    &mut entry,
                    &mut out,
                    &name,
                    declared,
                    remaining,
                    "업데이트 파일을 풀지 못했습니다",
                )?;
                total = total.saturating_add(copied);
            }
        }
    }
    // Order-independent symlink traversal guard: refuse any archive where an entry's ancestor path
    // collides with any symlink entry path (regardless of entry order inside the zip).
    if !symlink_paths.is_empty() {
        for (name, rel) in &all_paths {
            for ancestor in rel.ancestors().skip(1) {
                if !ancestor.as_os_str().is_empty() && symlink_paths.contains(ancestor) {
                    return Err(unsafe_archive(name, "링크를 거치는 경로"));
                }
            }
        }
    }
    Ok(())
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
    let work_root = teamproxy_platform::private_temp_root();
    let marker = crate::auto_update::applied_marker_path();
    perform_self_update_in(config, current_version, target, force, events, cancel, &work_root, &marker).await
}

/// [`perform_self_update`] staging under `work_root` and announcing a swap at `marker_path`
/// (the headless task passes its own marker path; tests pass temp paths, never the user's config).
#[allow(clippy::too_many_arguments)]
pub async fn perform_self_update_in(
    config: &ReleaseSourceConfig,
    current_version: &str,
    target: &SelfUpdateTarget,
    force: bool,
    events: EventFn<'_>,
    cancel: Arc<AtomicBool>,
    work_root: &Path,
    marker_path: &Path,
) -> UpdateResult<SelfUpdateOutcome> {
    // An install that must not be touched is refused before any network request.
    if let SelfUpdateTarget::Unsupported(reason) = target {
        return Err(update_err(UpdateFailureKind::UnsupportedPath, unsupported_reason_message(*reason)));
    }
    check_cancel(&cancel)?;
    let release = fetch_latest_release_with(config).await?;
    let info = evaluate_update(current_version, &release, target);
    events(UpdateEvent::Check {
        current: info.current.clone(),
        latest: info.latest.clone(),
        update_available: info.update_available,
        asset: info.asset.clone(),
    });
    // `force` only re-installs the same version; an older release is never installed.
    let latest_is_older = is_newer_version(&release.version, current_version);
    if !info.update_available && (!force || latest_is_older) {
        return Ok(SelfUpdateOutcome::UpToDate { current: info.current, latest: info.latest });
    }
    let kind = match asset_kind_for_target(target) {
        Some(kind) if info.supported => kind,
        Some(_) => return Err(update_err(UpdateFailureKind::Other, info.reason.unwrap_or_default())),
        None => return Err(update_err(UpdateFailureKind::UnsupportedPath, info.reason.unwrap_or_default())),
    };
    teamproxy_platform::check_self_update_writable(target).map_err(|e| update_err(e.kind, e.message))?;

    let last_reported = AtomicU64::new(0);
    let progress = |received: u64, total: Option<u64>| {
        let previous = last_reported.load(Ordering::Relaxed);
        if received == 0 || received >= previous + DOWNLOAD_EVENT_STEP || Some(received) == total {
            last_reported.store(received, Ordering::Relaxed);
            events(UpdateEvent::Download { received, total });
        }
    };
    let staged = download_and_stage_release(config, &release, kind, work_root, &progress, cancel.clone()).await?;
    let _work_dir = teamproxy_platform::TempDirGuard(staged.work_dir.clone());
    events(UpdateEvent::Verify { asset: staged.asset_name.clone() });
    check_cancel(&cancel)?;

    events(UpdateEvent::Apply { version: staged.version.clone() });
    let (apply_target, staged_dir) = (target.clone(), staged.staged_dir.clone());
    let applied = tokio::task::spawn_blocking(move || teamproxy_platform::apply_staged_self_update(&apply_target, &staged_dir))
        .await
        .map_err(|e| update_err(UpdateFailureKind::Other, format!("업데이트 적용 작업이 중단되었습니다: {e}")))?
        .map_err(|e| update_err(e.kind, e.message))?;
    let marker = crate::auto_update::SelfUpdateAppliedMarker {
        from: current_version.to_string(),
        to: staged.version.clone(),
        applied_at_ms: chrono::Utc::now().timestamp_millis(),
        replaced: applied.replaced.iter().map(|p| p.to_string_lossy().to_string()).collect(),
    };
    // The binary is already swapped: a lost marker only delays running servers' self-restart
    // until their next manual restart, so it never fails the update.
    if let Err(e) = crate::auto_update::write_applied_marker_at(marker_path, &marker) {
        tracing::warn!("{}", redact_log_line(&format!("업데이트 적용 표식을 기록하지 못했습니다: {e:#}")));
    }
    Ok(SelfUpdateOutcome::Applied {
        from: current_version.to_string(),
        to: staged.version,
        replaced: applied.replaced,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::sync::Mutex;
    use teamproxy_testkit::{closed_port, wait_until, HANG_GUARD};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    /// Fixed test keypairs (never the release key).
    const SEED: [u8; 32] = [7u8; 32];
    const OTHER_SEED: [u8; 32] = [9u8; 32];
    const TAG: &str = "v9.9.9";
    const VERSION: &str = "9.9.9";

    // ── loopback mock HTTP server ────────────────────────────────────────

    struct MockServer {
        addr: std::net::SocketAddr,
        hits: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl MockServer {
        fn base(&self) -> String {
            format!("http://127.0.0.1:{}", self.addr.port())
        }

        fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base())
        }

        fn hits(&self) -> Vec<String> {
            self.hits.lock().unwrap().clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// HTTP/1.1 server on 127.0.0.1: `route(path, port)` returns the raw response; every request
    /// path is recorded and the connection is closed after each response.
    async fn mock_server(route: impl Fn(&str, u16) -> Vec<u8> + Send + Sync + 'static) -> MockServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let route = Arc::new(route);
        let hits = Arc::new(Mutex::new(Vec::new()));
        let task_hits = hits.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let route = route.clone();
                let hits = task_hits.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                        if buf.len() > 64 * 1024 {
                            return;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    hits.lock().unwrap().push(path.clone());
                    let resp = route(&path, addr.port());
                    let _ = sock.write_all(&resp).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        MockServer { addr, hits, task }
    }

    fn http_ok(body: &[u8]) -> Vec<u8> {
        let mut r = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        r.extend_from_slice(body);
        r
    }

    /// 200 without `Content-Length` (the body ends at connection close).
    fn http_ok_unsized(body: &[u8]) -> Vec<u8> {
        let mut r = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n".to_vec();
        r.extend_from_slice(body);
        r
    }

    fn http_redirect(location: &str) -> Vec<u8> {
        format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
    }

    fn http_status(code: u16) -> Vec<u8> {
        format!("HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
    }

    fn test_config(base: &str) -> ReleaseSourceConfig {
        ReleaseSourceConfig {
            repo: RELEASE_REPO.to_string(),
            api_base: base.to_string(),
            web_base: base.to_string(),
            public_keys: vec![public_key_b64_from_seed(&SEED)],
            allow_loopback_for_test: true,
        }
    }

    fn no_cancel() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn ignore_progress(_: u64, _: Option<u64>) {}

    // ── archive builders ─────────────────────────────────────────────────

    enum Item<'a> {
        File(&'a str, &'a [u8]),
        Dir(&'a str),
        Symlink(&'a str, &'a str),
        Hardlink(&'a str, &'a str),
    }

    /// A `.tar.gz` whose entry names are written raw (so `..`/absolute names can be tested).
    fn tar_gz(items: &[Item<'_>]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        for item in items {
            let (name, kind, data, link): (&str, tar::EntryType, &[u8], Option<&str>) = match item {
                Item::File(n, d) => (n, tar::EntryType::Regular, d, None),
                Item::Dir(n) => (n, tar::EntryType::Directory, &[], None),
                Item::Symlink(n, t) => (n, tar::EntryType::Symlink, &[], Some(t)),
                Item::Hardlink(n, t) => (n, tar::EntryType::Link, &[], Some(t)),
            };
            let mut header = tar::Header::new_gnu();
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_entry_type(kind);
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            if let Some(link) = link {
                header.set_link_name_literal(link).unwrap();
            }
            header.set_cksum();
            builder.append(&header, data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn zip_bytes(items: &[Item<'_>]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for item in items {
            match item {
                Item::File(n, d) => {
                    writer.start_file(*n, options).unwrap();
                    writer.write_all(d).unwrap();
                }
                Item::Dir(n) => writer.add_directory(*n, options).unwrap(),
                Item::Symlink(n, t) => writer.add_symlink(*n, *t, options).unwrap(),
                Item::Hardlink(..) => unreachable!("zip has no hard links"),
            }
        }
        writer.finish().unwrap().into_inner()
    }

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn exe_name() -> String {
        format!("teamproxy{}", std::env::consts::EXE_SUFFIX)
    }

    // ── release fixture ──────────────────────────────────────────────────

    struct Release {
        asset: String,
        archive: Vec<u8>,
        sums: Vec<u8>,
        sig: String,
    }

    fn archive_for(kind: &ReleaseAssetKind, files: &[(&str, &[u8])]) -> Vec<u8> {
        let items: Vec<Item<'_>> = files.iter().map(|(n, d)| Item::File(n, d)).collect();
        match kind {
            ReleaseAssetKind::LinuxDesktopTarGz { .. } | ReleaseAssetKind::LinuxMuslCliTarGz { .. } => tar_gz(&items),
            ReleaseAssetKind::WindowsZip { .. } | ReleaseAssetKind::MacosAppZip { .. } => zip_bytes(&items),
        }
    }

    /// A release whose `SHA256SUMS.txt` lists the archive and is signed with `SEED` for `TAG`.
    fn release_fixture(kind: &ReleaseAssetKind, files: &[(&str, &[u8])]) -> Release {
        let asset = release_asset_name(VERSION, kind.clone());
        let archive = archive_for(kind, files);
        let sums = format!(
            "{}  {asset}\n{}  TeamProxy-{VERSION}-other.zip\n",
            hex::encode(Sha256::digest(&archive)),
            "0".repeat(64)
        )
        .into_bytes();
        let sig = sign_checksums_ed25519(TAG, &sums, &SEED);
        Release { asset, archive, sums, sig }
    }

    #[derive(Clone, Copy)]
    enum Api {
        Json,
        Status(u16),
        BadJson,
    }

    /// GitHub-shaped loopback release server: API JSON (assets under `/dl/`), the HTML
    /// `/releases/latest` → `/releases/tag/<tag>` redirect and canonical `/releases/download/` URLs.
    async fn release_server(rel: Arc<Release>, api: Api) -> MockServer {
        mock_server(move |path, port| {
            let base = format!("http://127.0.0.1:{port}");
            if path == format!("/repos/{RELEASE_REPO}/releases/latest") {
                return match api {
                    Api::Json => {
                        let asset = |name: &str, size: usize| {
                            serde_json::json!({"name": name, "browser_download_url": format!("{base}/dl/{name}"), "size": size})
                        };
                        let json = serde_json::json!({
                            "tag_name": TAG,
                            "body": "## 변경\n\n- 자체 자동 업데이트\n",
                            "assets": [
                                asset(CHECKSUMS_NAME, rel.sums.len()),
                                asset(CHECKSUMS_SIG_NAME, rel.sig.len()),
                                asset(&rel.asset, rel.archive.len()),
                            ],
                        });
                        http_ok(json.to_string().as_bytes())
                    }
                    Api::Status(code) => http_status(code),
                    Api::BadJson => http_ok(b"<!doctype html><title>rate limited</title>"),
                };
            }
            if path == format!("/{RELEASE_REPO}/releases/latest") {
                return http_redirect(&format!("{base}/{RELEASE_REPO}/releases/tag/{TAG}"));
            }
            if path == format!("/{RELEASE_REPO}/releases/tag/{TAG}") {
                return http_ok(b"<html>release page</html>");
            }
            let canonical = format!("/{RELEASE_REPO}/releases/download/{TAG}/");
            let file = path.strip_prefix("/dl/").or_else(|| path.strip_prefix(canonical.as_str()));
            match file {
                Some(CHECKSUMS_NAME) => http_ok(&rel.sums),
                Some(CHECKSUMS_SIG_NAME) => http_ok(rel.sig.as_bytes()),
                Some(name) if name == rel.asset => http_ok(&rel.archive),
                _ => http_status(404),
            }
        })
        .await
    }

    fn archive_requested(server: &MockServer, asset: &str) -> bool {
        server.hits().iter().any(|h| h.ends_with(asset))
    }

    fn dir_is_empty(dir: &Path) -> bool {
        std::fs::read_dir(dir).map(|mut d| d.next().is_none()).unwrap_or(true)
    }

    // ── Ed25519 signature ────────────────────────────────────────────────

    #[test]
    fn signature_verifies_and_rejects_tampering_replay_and_wrong_keys() {
        let sums = b"abc  TeamProxy-2.0.20-linux-x64.tar.gz\n";
        let public = public_key_b64_from_seed(&SEED);
        let other = public_key_b64_from_seed(&OTHER_SEED);
        let sig = sign_checksums_ed25519("v2.0.20", sums, &SEED);
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(&sig).unwrap().len(), 64);
        verify_checksums_ed25519("v2.0.20", sums, &sig, &[&public]).unwrap();
        // Trailing newline in the .sig file is fine.
        verify_checksums_ed25519("v2.0.20", sums, &format!("{sig}\n"), &[&public]).unwrap();

        // One flipped byte in SHA256SUMS.txt.
        let mut tampered = sums.to_vec();
        tampered[0] ^= 0x01;
        assert!(verify_checksums_ed25519("v2.0.20", &tampered, &sig, &[&public]).is_err());
        // Replay of an old (valid) signature under another tag = downgrade attempt.
        let err = verify_checksums_ed25519("v2.0.21", sums, &sig, &[&public]).unwrap_err();
        assert!(err.to_string().contains("일치하지 않습니다"), "{err}");
        // A signature by another key.
        assert!(verify_checksums_ed25519("v2.0.20", sums, &sig, &[&other]).is_err());
        // Malformed signature: not Base64, wrong length.
        assert!(verify_checksums_ed25519("v2.0.20", sums, "%%%", &[&public]).is_err());
        let short = base64::engine::general_purpose::STANDARD.encode([1u8; 63]);
        assert!(verify_checksums_ed25519("v2.0.20", sums, &short, &[&public]).is_err());
        // Malformed public keys are explicit errors, even next to a valid one.
        assert!(verify_checksums_ed25519("v2.0.20", sums, &sig, &["not base64!"]).is_err());
        let short_key = base64::engine::general_purpose::STANDARD.encode([1u8; 31]);
        assert!(verify_checksums_ed25519("v2.0.20", sums, &sig, &[&public, &short_key]).is_err());
        // An empty key list never passes.
        let err = verify_checksums_ed25519("v2.0.20", sums, &sig, &[]).unwrap_err();
        assert!(err.to_string().contains("비어"), "{err}");
    }

    #[test]
    fn standby_key_rotation_accepts_either_key() {
        let sums = b"sums\n";
        let current = public_key_b64_from_seed(&SEED);
        let next = public_key_b64_from_seed(&OTHER_SEED);
        // A release signed with the standby key passes while the current key is still listed first.
        let by_next = sign_checksums_ed25519("v3.0.0", sums, &OTHER_SEED);
        verify_checksums_ed25519("v3.0.0", sums, &by_next, &[&current, &next]).unwrap();
        let by_current = sign_checksums_ed25519("v3.0.0", sums, &SEED);
        verify_checksums_ed25519("v3.0.0", sums, &by_current, &[&current, &next]).unwrap();
        // Without the standby key in the list it is refused.
        assert!(verify_checksums_ed25519("v3.0.0", sums, &by_next, &[&current]).is_err());
    }

    #[test]
    fn signing_key_file_accepts_seed_or_keypair_and_never_echoes_it() {
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        assert_eq!(parse_ed25519_signing_key(&format!("{}\n", b64(&SEED))).unwrap(), SEED);
        let public = SigningKey::from_bytes(&SEED).verifying_key().to_bytes();
        let keypair = [SEED.as_slice(), public.as_slice()].concat();
        assert_eq!(parse_ed25519_signing_key(&b64(&keypair)).unwrap(), SEED);
        // A keypair whose public half does not belong to the seed.
        let mismatched = [SEED.as_slice(), [0u8; 32].as_slice()].concat();
        let err = parse_ed25519_signing_key(&b64(&mismatched)).unwrap_err().to_string();
        assert!(!err.contains(&b64(&mismatched)), "{err}");
        assert!(parse_ed25519_signing_key(&b64(&[1u8; 48])).is_err());
        let err = parse_ed25519_signing_key("secret-not-base64!").unwrap_err().to_string();
        assert!(!err.contains("secret-not-base64"), "{err}");
    }

    #[test]
    fn production_config_embeds_the_release_keys_and_resolve_never_enables_loopback() {
        let prod = ReleaseSourceConfig::production();
        assert_eq!(prod.repo, "cineraria01/teamproxy");
        assert_eq!(prod.api_base, "https://api.github.com");
        assert_eq!(prod.web_base, "https://github.com");
        assert!(!prod.allow_loopback_for_test);
        assert_eq!(prod.public_keys[0], RELEASE_PUBLIC_KEY_B64);
        assert_eq!(prod.public_keys.len(), 1 + RELEASE_NEXT_PUBLIC_KEYS_B64.len());
        for (i, key) in prod.public_keys.iter().enumerate() {
            decode_public_key(i, key).expect("embedded key is a valid Ed25519 point");
        }

        let resolved = ReleaseSourceConfig::resolve();
        assert_eq!(resolved.repo, prod.repo);
        assert_eq!(resolved.api_base, prod.api_base);
        assert_eq!(resolved.web_base, prod.web_base);
        assert_eq!(resolved.public_keys, prod.public_keys);
        assert!(!resolved.allow_loopback_for_test);
    }

    // ── checksums ────────────────────────────────────────────────────────

    #[test]
    fn sha256sums_parse_both_modes_and_skip_bad_lines() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let text = format!(
            "{a}  TeamProxy-2.0.20-linux-x64.tar.gz\r\n{b} *TeamProxy-2.0.20-windows-x64.zip\n{short}  short.zip\n{nonhex}  bad.zip\n{a} one-space.zip\n\n",
            short = "a".repeat(63),
            nonhex = "g".repeat(64),
        );
        let map = parse_sha256sums(&text).unwrap();
        assert_eq!(map.len(), 2, "{map:?}");
        assert_eq!(map["TeamProxy-2.0.20-linux-x64.tar.gz"], a);
        assert_eq!(map["TeamProxy-2.0.20-windows-x64.zip"], "b".repeat(64));

        // Identical duplicate line is harmless; conflicting duplicate hash for the same file is rejected.
        let same_dup = format!("{a}  dup.zip\n{a} *dup.zip\n");
        assert_eq!(parse_sha256sums(&same_dup).unwrap()["dup.zip"], a);
        let conflict = format!("{a}  dup.zip\n{b}  dup.zip\n");
        let err = parse_sha256sums(&conflict).unwrap_err();
        assert!(err.to_string().contains("중복"), "{err}");
    }

    #[test]
    fn file_sha256_streams_and_compares_case_insensitively() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_file(tmp.path(), "a.bin", b"hello world");
        let digest = hex::encode(Sha256::digest(b"hello world"));
        verify_file_sha256(&path, &digest).unwrap();
        verify_file_sha256(&path, &digest.to_ascii_uppercase()).unwrap();
        let err = verify_file_sha256(&path, &hex::encode(Sha256::digest(b"other"))).unwrap_err();
        assert!(err.to_string().contains("일치하지 않습니다"), "{err}");
        assert!(verify_file_sha256(&path, "abc").is_err());
        assert!(verify_file_sha256(&tmp.path().join("missing"), &digest).is_err());
    }

    // ── versions, assets, targets ────────────────────────────────────────

    #[test]
    fn semver_orders_releases_and_blocks_downgrades() {
        assert!(is_newer_version("2.0.19", "2.0.20"));
        assert!(is_newer_version("2.0.20-rc.1", "2.0.20"));
        assert!(!is_newer_version("2.0.20", "2.0.20"));
        assert!(!is_newer_version("2.0.21", "2.0.20"));
        // `v` prefixes, numeric (not lexical) parts, pre-release precedence.
        assert!(is_newer_version("v2.0.9", "v2.0.10"));
        assert!(is_newer_version("2.0.20", "v2.1.0"));
        assert!(is_newer_version("2.0.20", "2.0.21-rc.1"));
        assert!(!is_newer_version("2.0.20", "2.0.20-rc.9"));
        assert!(is_newer_version("2.0.20-rc.2", "2.0.20-rc.10"));
        assert!(is_newer_version("2.0.20-alpha", "2.0.20-beta"));
        assert!(is_newer_version("2.0.20-rc.1", "2.0.20-rc.1.1"));
        assert!(!is_newer_version("2.0.20+build.5", "2.0.20+build.6"));
        // Unreadable versions never trigger an update.
        assert!(!is_newer_version("2.0.20", "latest"));
        assert!(!is_newer_version("garbage", "9.9.9"));
        assert!(!is_newer_version("2.0.20", "2.0.21-"));
    }

    #[test]
    fn asset_names_and_target_kinds_match_the_xtask_layout() {
        let arch = |a: &str| a.to_string();
        assert_eq!(
            release_asset_name("2.0.20", ReleaseAssetKind::MacosAppZip { arch: arch("arm64") }),
            "TeamProxy-2.0.20-macos-arm64.app.zip"
        );
        assert_eq!(
            release_asset_name("2.0.20", ReleaseAssetKind::WindowsZip { arch: arch("x64") }),
            "TeamProxy-2.0.20-windows-x64.zip"
        );
        assert_eq!(
            release_asset_name("2.0.20", ReleaseAssetKind::LinuxDesktopTarGz { arch: arch("x64") }),
            "TeamProxy-2.0.20-linux-x64.tar.gz"
        );
        assert_eq!(
            release_asset_name("2.0.20", ReleaseAssetKind::LinuxMuslCliTarGz { arch: arch("arm64") }),
            "TeamProxy-2.0.20-linux-arm64-musl-cli.tar.gz"
        );

        let p = PathBuf::from("/opt/teamproxy");
        let cases = [
            (
                SelfUpdateTarget::MacosAppBundle { app_bundle: p.clone(), arch: arch("arm64") },
                Some(ReleaseAssetKind::MacosAppZip { arch: arch("arm64") }),
            ),
            (
                SelfUpdateTarget::WindowsDesktop { install_dir: p.clone(), has_gui: true, has_cli: true, arch: arch("x64") },
                Some(ReleaseAssetKind::WindowsZip { arch: arch("x64") }),
            ),
            (
                SelfUpdateTarget::LinuxDesktop { install_dir: p.clone(), arch: arch("x64") },
                Some(ReleaseAssetKind::LinuxDesktopTarGz { arch: arch("x64") }),
            ),
            (
                SelfUpdateTarget::LinuxStaticCli { bin_path: p.clone(), arch: arch("x64") },
                Some(ReleaseAssetKind::LinuxMuslCliTarGz { arch: arch("x64") }),
            ),
            (SelfUpdateTarget::UnixCliBinary { bin_path: p.clone(), arch: arch("arm64") }, None),
            (SelfUpdateTarget::Unsupported(UnsupportedInstallReason::DevBuild), None),
        ];
        for (target, kind) in cases {
            assert_eq!(asset_kind_for_target(&target), kind, "{target:?}");
        }
        for reason in [
            UnsupportedInstallReason::TempFolder,
            UnsupportedInstallReason::MacAppTranslocation,
            UnsupportedInstallReason::ReadOnlyVolume,
            UnsupportedInstallReason::DevBuild,
            UnsupportedInstallReason::Unknown,
        ] {
            let message = unsupported_reason_message(reason);
            assert!(!message.is_empty() && !message.contains('\n'), "{reason:?}");
        }
    }

    fn api_release(assets: &[&str]) -> ReleaseInfo {
        ReleaseInfo {
            tag: TAG.to_string(),
            version: VERSION.to_string(),
            assets: assets
                .iter()
                .map(|n| ReleaseAsset { name: n.to_string(), url: format!("https://github.com/x/{n}"), size: None })
                .collect(),
            notes: String::new(),
            via_fallback: false,
        }
    }

    #[test]
    fn evaluate_update_reports_asset_support_and_reasons() {
        let target = SelfUpdateTarget::LinuxStaticCli { bin_path: PathBuf::from("/opt/tp/teamproxy"), arch: "x64".into() };
        let name = format!("TeamProxy-{VERSION}-linux-x64-musl-cli.tar.gz");
        let info = evaluate_update("2.0.20", &api_release(&[&name, CHECKSUMS_NAME]), &target);
        assert_eq!((info.current.as_str(), info.latest.as_str()), ("2.0.20", VERSION));
        assert!(info.update_available && info.supported);
        assert_eq!(info.asset.as_deref(), Some(name.as_str()));
        assert_eq!(info.reason, None);

        // The API listed files and ours is not among them.
        let info = evaluate_update("2.0.20", &api_release(&[CHECKSUMS_NAME]), &target);
        assert!(!info.supported && info.asset.is_none());
        assert!(info.reason.unwrap().contains(&name));
        // The HTML fallback cannot list files: the canonical name is trusted.
        let mut fallback = api_release(&[]);
        fallback.via_fallback = true;
        assert!(evaluate_update("2.0.20", &fallback, &target).supported);
        // Same version: nothing to do.
        assert!(!evaluate_update(VERSION, &fallback, &target).update_available);

        let info = evaluate_update("2.0.20", &fallback, &SelfUpdateTarget::Unsupported(UnsupportedInstallReason::TempFolder));
        assert!(!info.supported);
        assert_eq!(info.reason.as_deref(), Some(unsupported_reason_message(UnsupportedInstallReason::TempFolder)));
        let mac_cli = SelfUpdateTarget::UnixCliBinary { bin_path: PathBuf::from("/usr/local/bin/teamproxy"), arch: "arm64".into() };
        let info = evaluate_update("2.0.20", &fallback, &mac_cli);
        assert!(!info.supported && info.update_available);
        assert_eq!(info.reason.as_deref(), Some(UNIX_CLI_UNSUPPORTED_MESSAGE));
    }

    #[test]
    fn asset_url_prefers_the_api_listing_then_the_canonical_download_url() {
        let config = ReleaseSourceConfig::production();
        let release = api_release(&["a.zip"]);
        assert_eq!(release.asset_url(&config, "a.zip"), "https://github.com/x/a.zip");
        assert_eq!(
            release.asset_url(&config, CHECKSUMS_NAME),
            format!("https://github.com/cineraria01/teamproxy/releases/download/{TAG}/{CHECKSUMS_NAME}")
        );
    }

    #[test]
    fn release_tags_are_parsed_from_the_redirect_url_and_validated() {
        let tag = |u: &str| tag_from_release_page_url(&url::Url::parse(u).unwrap());
        assert_eq!(tag("https://github.com/cineraria01/teamproxy/releases/tag/v2.0.21").as_deref(), Some("v2.0.21"));
        assert_eq!(tag("https://github.com/cineraria01/teamproxy/releases/tag/v2.0.21/").as_deref(), Some("v2.0.21"));
        assert_eq!(tag("https://github.com/cineraria01/teamproxy/releases/tag/"), None);
        assert_eq!(tag("https://github.com/cineraria01/teamproxy/releases/tag/v2.0.21/extra"), None);
        assert_eq!(tag("https://github.com/cineraria01/teamproxy/releases/tag/v1%2F..%2Fx"), None);
        assert_eq!(tag("https://github.com/cineraria01/teamproxy/releases"), None);
        assert_eq!(tag("https://github.com/cineraria01/teamproxy/releases/tag/nightly"), None);

        let bad = br#"{"tag_name":"../../evil","assets":[]}"#;
        assert!(parse_api_release(bad).is_err());
        let ok = parse_api_release(br#"{"tag_name":"v2.0.21","body":"line1\n\nline2","assets":[]}"#).unwrap();
        assert_eq!((ok.tag.as_str(), ok.version.as_str(), ok.notes.as_str()), ("v2.0.21", "2.0.21", "line1\nline2"));
    }

    // ── URL allow-list ───────────────────────────────────────────────────

    #[test]
    fn release_urls_need_https_an_exact_allowed_host_and_port_443() {
        let refused = |u: &str, loopback: bool| {
            let err = validate_release_url(u, loopback).unwrap_err();
            assert_eq!(err.kind, UpdateFailureKind::Security, "{u}");
        };
        for ok in [
            "https://api.github.com/repos/cineraria01/teamproxy/releases/latest",
            "https://github.com/cineraria01/teamproxy/releases/latest",
            "https://GitHub.com:443/x",
            "https://objects.githubusercontent.com/a",
            "https://release-assets.githubusercontent.com/a",
        ] {
            validate_release_url(ok, false).unwrap();
        }
        refused("http://github.com/cineraria01/teamproxy", false);
        refused("https://github.com.evil.com/cineraria01/teamproxy", false);
        refused("https://evilgithub.com/x", false);
        refused("https://user:pw@github.com/x", false);
        refused("https://github.com@evil.com/x", false);
        refused("https://github.com:8443/x", false);
        refused("https://140.82.112.3/x", false);
        refused("ftp://github.com/x", false);
        refused("not a url", false);
        // Loopback only with the test seam (any port, http allowed there).
        refused("http://127.0.0.1:5555/x", false);
        validate_release_url("http://127.0.0.1:5555/x", true).unwrap();
        validate_release_url("http://localhost:1/x", true).unwrap();
        validate_release_url("http://[::1]:9/x", true).unwrap();
        refused("http://evil.com/x", true);
        refused("http://10.0.0.1:80/x", true);
    }

    // ── archive safety ───────────────────────────────────────────────────

    #[test]
    fn entry_paths_and_link_targets_stay_inside_the_root() {
        assert_eq!(safe_entry_path("a/./b//c").unwrap(), PathBuf::from("a").join("b").join("c"));
        assert_eq!(safe_entry_path("./").unwrap(), PathBuf::new());
        for bad in ["", "../evil", "a/../../b", "/etc/passwd", "a\\..\\..\\b", "C:/Windows/x", "C:evil", "a\0b"] {
            assert!(safe_entry_path(bad).is_err(), "{bad:?}");
        }
        let link = |l: &str, t: &str| check_link_target(Path::new(l), t);
        assert!(link("a/b/l", "../x").is_ok());
        assert!(link("a/l", "..").is_ok(), "the root itself is inside");
        assert!(link("TeamProxy.app/Contents/Frameworks/X.framework/X", "Versions/Current/X").is_ok());
        assert!(link("l", "..").is_err());
        assert!(link("a/l", "../../x").is_err());
        assert!(link("l", "x/../..").is_err(), "`..` after a normal component is refused");
        assert!(link("l", "/etc/passwd").is_err());
        assert!(link("l", "a\\b").is_err());
        assert!(link("l", "").is_err());
    }

    #[test]
    fn tar_extraction_keeps_files_dirs_and_inside_links() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = write_file(
            tmp.path(),
            "ok.tar.gz",
            &tar_gz(&[
                Item::Dir("./"),
                Item::File("teamproxy", b"bin"),
                Item::Dir("share"),
                Item::File("share/README.txt", b"readme"),
                Item::Symlink("share/tp", "../teamproxy"),
                Item::Hardlink("share/tp-hard", "teamproxy"),
            ]),
        );
        let dest = tmp.path().join("out");
        std::fs::create_dir(&dest).unwrap();
        extract_tar_gz(&archive, &dest, MAX_EXTRACTED_BYTES).unwrap();
        assert_eq!(std::fs::read(dest.join("teamproxy")).unwrap(), b"bin");
        assert_eq!(std::fs::read(dest.join("share/README.txt")).unwrap(), b"readme");
        assert_eq!(std::fs::read(dest.join("share/tp")).unwrap(), b"bin");
        assert!(std::fs::symlink_metadata(dest.join("share/tp")).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(dest.join("share/tp-hard")).unwrap(), b"bin");
    }

    #[test]
    fn tar_slip_links_and_oversize_are_refused_without_writing_outside() {
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("dotdot", tar_gz(&[Item::File("../evil", b"x")])),
            ("absolute", tar_gz(&[Item::File("/etc/passwd", b"x")])),
            ("backslash", tar_gz(&[Item::File("a\\..\\..\\b", b"x")])),
            ("drive", tar_gz(&[Item::File("C:/evil", b"x")])),
            ("symlink escape", tar_gz(&[Item::Symlink("up", "../../evil")])),
            ("symlink absolute", tar_gz(&[Item::Symlink("etc", "/etc")])),
            ("write through link", tar_gz(&[Item::Symlink("d", "."), Item::File("d/evil", b"x")])),
            ("hardlink outside", tar_gz(&[Item::Hardlink("h", "../evil")])),
            ("hardlink to nothing", tar_gz(&[Item::Hardlink("h", "missing")])),
            ("duplicate", tar_gz(&[Item::File("a", b"1"), Item::File("a", b"2")])),
        ];
        for (label, bytes) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let archive = write_file(tmp.path(), "a.tar.gz", &bytes);
            let dest = tmp.path().join("box").join("out");
            std::fs::create_dir_all(&dest).unwrap();
            let err = extract_tar_gz(&archive, &dest, MAX_EXTRACTED_BYTES).unwrap_err();
            assert_eq!(err.kind, UpdateFailureKind::Security, "{label}: {err}");
            assert!(!tmp.path().join("box").join("evil").exists(), "{label}");
            assert!(!tmp.path().join("evil").exists(), "{label}");
        }
        // Cumulative extracted bytes are capped (cap lowered so nothing large is allocated).
        let tmp = tempfile::tempdir().unwrap();
        let archive =
            write_file(tmp.path(), "big.tar.gz", &tar_gz(&[Item::File("a", &[0u8; 700]), Item::File("b", &[0u8; 700])]));
        let dest = tmp.path().join("out");
        std::fs::create_dir(&dest).unwrap();
        let err = extract_tar_gz(&archive, &dest, 1024).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security);
        assert!(err.message.contains("상한"), "{err}");
        assert!(!dest.join("b").exists());
    }

    #[test]
    fn tar_gnu_sparse_entry_is_refused() {
        // Build a valid GNU sparse (`EntryType::GNUSparse`, header byte `'S'`) entry matching
        // what `tar::Builder` emits on Linux when `sparse(true)` (the default) packs a binary
        // with zero holes. The updater intentionally refuses non-regular entries so already-
        // shipped updaters keep rejecting sparse headers and packagers must emit `Regular`.
        let mut header = tar::Header::new_gnu();
        let name = b"teamproxy-gui";
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_size(1024);
        header.set_mode(0o755);
        {
            let gnu = header.as_gnu_mut().unwrap();
            gnu.set_real_size(4608);
            gnu.set_is_extended(false);
            gnu.sparse[0].set_offset(0);
            gnu.sparse[0].set_length(512);
            gnu.sparse[1].set_offset(4096);
            gnu.sparse[1].set_length(512);
        }
        header.set_cksum();

        let mut payload = vec![b'A'; 512];
        payload.extend_from_slice(&[b'B'; 512]);
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        builder.append(&header, payload.as_slice()).unwrap();
        let bytes = builder.into_inner().unwrap().finish().unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let archive = write_file(tmp.path(), "sparse.tar.gz", &bytes);
        let dest = tmp.path().join("out");
        std::fs::create_dir(&dest).unwrap();

        let err = extract_tar_gz(&archive, &dest, MAX_EXTRACTED_BYTES).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(err.message.contains("지원하지 않는 항목 종류"), "{err}");
        assert!(!dest.join("teamproxy-gui").exists());
    }

    #[test]
    fn zip_slip_is_refused_in_both_extract_and_validate_modes() {
        for bad in ["../evil", "/etc/passwd", "a\\..\\..\\b", "C:/evil", "ok/../../evil"] {
            let tmp = tempfile::tempdir().unwrap();
            let archive = write_file(tmp.path(), "a.zip", &zip_bytes(&[Item::File(bad, b"x")]));
            let dest = tmp.path().join("box").join("out");
            std::fs::create_dir_all(&dest).unwrap();
            for mode in [ZipScan::ValidateOnly, ZipScan::Extract(&dest)] {
                let err = scan_zip(&archive, mode, MAX_EXTRACTED_BYTES).unwrap_err();
                assert_eq!(err.kind, UpdateFailureKind::Security, "{bad}: {err}");
            }
            assert!(!tmp.path().join("box").join("evil").exists(), "{bad}");
            assert!(dir_is_empty(&dest), "{bad}");
        }
    }

    #[test]
    fn zip_extracts_files_vets_app_symlinks_and_caps_size() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = write_file(
            tmp.path(),
            "win.zip",
            &zip_bytes(&[
                Item::File("teamproxy-gui.exe", b"gui"),
                Item::File("teamproxy.exe", b"cli"),
                Item::Dir("docs/"),
                Item::File("docs/README.txt", b"readme"),
            ]),
        );
        let dest = tmp.path().join("out");
        std::fs::create_dir(&dest).unwrap();
        scan_zip(&archive, ZipScan::Extract(&dest), MAX_EXTRACTED_BYTES).unwrap();
        assert_eq!(std::fs::read(dest.join("teamproxy-gui.exe")).unwrap(), b"gui");
        assert_eq!(std::fs::read(dest.join("teamproxy.exe")).unwrap(), b"cli");
        assert_eq!(std::fs::read(dest.join("docs/README.txt")).unwrap(), b"readme");
        // Size cap.
        let err = scan_zip(&archive, ZipScan::ValidateOnly, 4).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security);

        // macOS bundle symlinks: inside targets pass validation, escapes do not.
        let app = write_file(
            tmp.path(),
            "app.zip",
            &zip_bytes(&[
                Item::File("TeamProxy.app/Contents/MacOS/teamproxy-gui", b"gui"),
                Item::Symlink("TeamProxy.app/Contents/Frameworks/X.framework/X", "Versions/Current/X"),
            ]),
        );
        scan_zip(&app, ZipScan::ValidateOnly, MAX_EXTRACTED_BYTES).unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let err = scan_zip(&app, ZipScan::Extract(&empty), MAX_EXTRACTED_BYTES).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "Windows zips never carry symlinks");
        for target in ["../../../../../etc", "/etc/passwd", "Versions/../../../x"] {
            let bad = write_file(
                tmp.path(),
                "bad.zip",
                &zip_bytes(&[Item::Symlink("TeamProxy.app/Contents/Resources/l", target)]),
            );
            let err = scan_zip(&bad, ZipScan::ValidateOnly, MAX_EXTRACTED_BYTES).unwrap_err();
            assert_eq!(err.kind, UpdateFailureKind::Security, "{target}");
        }
    }

    #[test]
    fn zip_validate_only_blocks_symlink_overlap_duplicates_and_deflate_bombs() {
        let tmp = tempfile::tempdir().unwrap();

        // Chained symlink traversal: Symlink("a", ".") -> Symlink("a/b", "..") -> File("b/evil")
        let chained = write_file(
            tmp.path(),
            "chained.zip",
            &zip_bytes(&[
                Item::Symlink("a", "."),
                Item::Symlink("a/b", ".."),
                Item::File("b/evil", b"pwn"),
            ]),
        );
        let err = scan_zip(&chained, ZipScan::ValidateOnly, MAX_EXTRACTED_BYTES).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(err.message.contains("링크를 거치는 경로"), "{err}");

        // Order-independent: file comes BEFORE the symlink occupying its parent path.
        let reversed = write_file(
            tmp.path(),
            "reversed.zip",
            &zip_bytes(&[Item::File("a/child.txt", b"hi"), Item::Symlink("a", ".")]),
        );
        let err = scan_zip(&reversed, ZipScan::ValidateOnly, MAX_EXTRACTED_BYTES).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(err.message.contains("링크를 거치는 경로"), "{err}");

        // Duplicate normalized paths are refused in ValidateOnly as well as Extract.
        let dup = write_file(
            tmp.path(),
            "dup.zip",
            &zip_bytes(&[Item::File("dir/file.txt", b"one"), Item::File("dir/./file.txt", b"two")]),
        );
        let err = scan_zip(&dup, ZipScan::ValidateOnly, MAX_EXTRACTED_BYTES).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(err.message.contains("중복"), "{err}");

        // Deflate bomb: build a real Deflated entry of 4096 zero bytes, then forge the ZIP local
        // and central-directory uncompressed_size headers down to 10 bytes. Header-only validation
        // would accept it under a 512-byte cap; real decoding catches and rejects it immediately.
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("bomb.bin", opts).unwrap();
        writer.write_all(&vec![0u8; 4096]).unwrap();
        let mut raw_zip = writer.finish().unwrap().into_inner();
        let forged_size: [u8; 4] = 10u32.to_le_bytes();
        // Patch Local File Header (PK\x03\x04, uncompressed_size at offset 22..26).
        let lfh = raw_zip.windows(4).position(|w| w == b"PK\x03\x04").unwrap();
        assert_eq!(u32::from_le_bytes(raw_zip[lfh + 22..lfh + 26].try_into().unwrap()), 4096);
        raw_zip[lfh + 22..lfh + 26].copy_from_slice(&forged_size);
        // Patch Central Directory Header (PK\x01\x02, uncompressed_size at offset 24..28).
        let cdh = raw_zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        assert_eq!(u32::from_le_bytes(raw_zip[cdh + 24..cdh + 28].try_into().unwrap()), 4096);
        raw_zip[cdh + 24..cdh + 28].copy_from_slice(&forged_size);
        let bomb = write_file(tmp.path(), "bomb.zip", &raw_zip);
        let err = scan_zip(&bomb, ZipScan::ValidateOnly, 512).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");

        // Cumulative extracted size across multiple deflated entries exceeding the cap is refused.
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer.start_file("part1.bin", opts).unwrap();
        writer.write_all(&vec![b'A'; 300]).unwrap();
        writer.start_file("part2.bin", opts).unwrap();
        writer.write_all(&vec![b'B'; 300]).unwrap();
        let multi = write_file(tmp.path(), "multi.zip", &writer.finish().unwrap().into_inner());
        let err = scan_zip(&multi, ZipScan::ValidateOnly, 512).unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(err.message.contains("상한"), "{err}");
    }

    #[test]
    fn copy_zip_entry_bounded_stops_at_declared_plus_one_instead_of_remaining() {
        struct CountingRepeat {
            bytes_read: u64,
        }
        impl std::io::Read for CountingRepeat {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                buf.fill(b'z');
                self.bytes_read = self.bytes_read.saturating_add(buf.len() as u64);
                Ok(buf.len())
            }
        }
        let mut reader = CountingRepeat { bytes_read: 0 };
        let err = copy_zip_entry_bounded(&mut reader, &mut std::io::sink(), "bomb.bin", 10, 512, "verify")
            .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(err.message.contains("선언 크기와 실제 크기가 다름"), "{err}");
        assert_eq!(reader.bytes_read, 11, "must stop at declared + 1, not remaining + 1");

        // When declared exceeds remaining, cap at remaining + 1 and report cap exceeded.
        let mut reader2 = CountingRepeat { bytes_read: 0 };
        let err2 = copy_zip_entry_bounded(&mut reader2, &mut std::io::sink(), "big.bin", 1000, 64, "verify")
            .unwrap_err();
        assert_eq!(err2.kind, UpdateFailureKind::Security, "{err2}");
        assert!(err2.message.contains("압축 해제 크기 상한 초과"), "{err2}");
        assert_eq!(reader2.bytes_read, 65);
    }

    // ── network (loopback only) ──────────────────────────────────────────

    #[tokio::test]
    async fn redirect_from_an_allowed_url_to_a_disallowed_host_is_blocked_before_connecting() {
        let server = mock_server(|path, _| match path {
            "/redir" => http_redirect("https://evil.example.invalid/payload"),
            _ => http_status(404),
        })
        .await;
        let client = release_client(true, Some(LOOKUP_TIMEOUT)).unwrap();
        let err = download_small(
            &client,
            &server.url("/redir"),
            SmallDownload {
                max: 1024,
                allow_loopback: true,
                what: "테스트",
                missing_is_security: false,
                timeout: LOOKUP_TIMEOUT,
            },
            &no_cancel(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(err.message.contains("리다이렉트"), "{err}");
        assert_eq!(server.hits(), vec!["/redir".to_string()]);

        // The same refusal applies to the release lookup itself.
        let api = mock_server(|_, _| http_redirect("https://evil.example.invalid/")).await;
        let err = fetch_latest_release_with(&test_config(&api.base())).await.unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
    }

    #[tokio::test]
    async fn redirect_chains_longer_than_the_limit_are_refused() {
        let server = mock_server(|path, port| {
            let n: usize = path.trim_start_matches("/hop/").parse().unwrap_or(0);
            http_redirect(&format!("http://127.0.0.1:{port}/hop/{}", n + 1))
        })
        .await;
        let client = release_client(true, Some(LOOKUP_TIMEOUT)).unwrap();
        let err = download_small(
            &client,
            &server.url("/hop/0"),
            SmallDownload {
                max: 1024,
                allow_loopback: true,
                what: "테스트",
                missing_is_security: false,
                timeout: LOOKUP_TIMEOUT,
            },
            &no_cancel(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert_eq!(server.hits().len(), MAX_RELEASE_REDIRECTS + 1);
    }

    #[tokio::test]
    async fn downloads_over_the_cap_are_refused_by_header_and_by_actual_bytes() {
        let server = mock_server(|path, _| match path {
            // Claims 300 MiB and sends nothing: refused from the header alone.
            "/huge" => b"HTTP/1.1 200 OK\r\nContent-Length: 314572800\r\nConnection: close\r\n\r\n".to_vec(),
            "/unsized" => http_ok_unsized(&[7u8; 4096]),
            _ => http_status(404),
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let client = release_client(true, None).unwrap();
        let cancel = AtomicBool::new(false);
        let dest = tmp.path().join("huge.bin");
        let err = download_to_file(&client, &server.url("/huge"), &dest, MAX_RELEASE_ASSET_BYTES, true, &ignore_progress, &cancel)
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(!dest.exists());
        // No Content-Length: the streamed bytes are counted (cap lowered to keep the test small).
        let dest = tmp.path().join("unsized.bin");
        let err = download_to_file(&client, &server.url("/unsized"), &dest, 1024, true, &ignore_progress, &cancel)
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        // Small bodies have their own cap too.
        let err = download_small(
            &client,
            &server.url("/unsized"),
            SmallDownload {
                max: 100,
                allow_loopback: true,
                what: "테스트",
                missing_is_security: false,
                timeout: LOOKUP_TIMEOUT,
            },
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
    }

    #[tokio::test]
    async fn request_failure_strips_signed_download_url_query_params() {
        // Connect to a closed loopback port with a signed-style query string.
        let port = closed_port();
        let url = format!("http://127.0.0.1:{port}/asset.zip?X-Amz-Signature=TOPSECRET999&X-Amz-Credential=LEAKME");
        let client = release_client(true, Some(HANG_GUARD)).unwrap();
        let err = download_small(
            &client,
            &url,
            SmallDownload {
                max: 1024,
                allow_loopback: true,
                what: "다운로드",
                missing_is_security: false,
                timeout: LOOKUP_TIMEOUT,
            },
            &no_cancel(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Network, "{err}");
        assert!(!err.message.contains("TOPSECRET999"), "signed query leaked: {err}");
        assert!(!err.message.contains("X-Amz-Signature"), "signed query key leaked: {err}");
        assert!(!err.message.contains("LEAKME"), "credential query leaked: {err}");
    }

    #[tokio::test]
    async fn stage_rejects_mismatched_release_version_and_tag() {
        let kind = ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() };
        let mut release = api_release(&["TeamProxy-8.8.8-linux-x64-musl-cli.tar.gz"]);
        release.tag = "v9.9.9".to_string();
        release.version = "8.8.8".to_string();

        let target = SelfUpdateTarget::LinuxStaticCli { bin_path: PathBuf::from("/opt/tp/teamproxy"), arch: "x64".into() };
        let info = evaluate_update("2.0.20", &release, &target);
        assert!(!info.update_available, "mismatched tag/version must not advertise update_available");
        assert!(!info.supported && info.asset.is_none());
        assert!(info.reason.as_deref().is_some_and(|r| r.contains("일치하지 않아")), "{:?}", info.reason);

        // Invalid tag with a newer version must also refuse update_available even on Unsupported target.
        let mut bad_tag = api_release(&[]);
        bad_tag.tag = "not-a-tag".to_string();
        bad_tag.version = "9.9.9".to_string();
        let bad_info = evaluate_update(
            "2.0.20",
            &bad_tag,
            &SelfUpdateTarget::Unsupported(UnsupportedInstallReason::TempFolder),
        );
        assert!(!bad_info.update_available && !bad_info.supported);

        let tmp = tempfile::tempdir().unwrap();
        let cfg = test_config("http://127.0.0.1:1");
        let err = download_and_stage_release(&cfg, &release, kind, tmp.path(), &ignore_progress, no_cancel())
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(err.message.contains("일치하지 않아"), "{err}");
    }

    #[tokio::test]
    async fn stage_and_evaluate_return_normalized_trusted_version() {
        let kind = ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() };
        let rel = Arc::new(release_fixture(&kind, &[("teamproxy", b"bin-data")]));
        let rel_srv = rel.clone();
        let server = mock_server(move |path, _| {
            if path.ends_with(CHECKSUMS_NAME) {
                http_ok(&rel_srv.sums)
            } else if path.ends_with(CHECKSUMS_SIG_NAME) {
                http_ok(rel_srv.sig.as_bytes())
            } else if path.ends_with(&rel_srv.asset) {
                http_ok(&rel_srv.archive)
            } else {
                http_status(404)
            }
        })
        .await;
        let cfg = test_config(&server.base());
        let mut release = api_release(&[&rel.asset, CHECKSUMS_NAME, CHECKSUMS_SIG_NAME]);
        release.version = format!("  {VERSION}  ");
        release.assets.clear();
        release.via_fallback = true;

        let target = SelfUpdateTarget::LinuxStaticCli { bin_path: PathBuf::from("/opt/tp/teamproxy"), arch: "x64".into() };
        let info = evaluate_update("2.0.20", &release, &target);
        assert!(info.update_available && info.supported);
        assert_eq!(info.latest, VERSION);

        let tmp = tempfile::tempdir().unwrap();
        let staged = download_and_stage_release(&cfg, &release, kind, tmp.path(), &ignore_progress, no_cancel())
            .await
            .unwrap();
        assert_eq!(staged.version, VERSION);
    }

    #[tokio::test]
    async fn download_small_classifies_missing_sig_as_security_and_honours_cancel_and_timeout() {
        let kind = ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() };
        let rel = Arc::new(release_fixture(&kind, &[("teamproxy", b"x")]));
        // 404 on SHA256SUMS.txt.sig -> Security (not Network) and archive is never requested.
        let rel_404 = rel.clone();
        let server_404 = mock_server(move |path, _| {
            if path.ends_with(CHECKSUMS_NAME) {
                http_ok(&rel_404.sums)
            } else {
                http_status(404)
            }
        })
        .await;
        let cfg = test_config(&server_404.base());
        let release = ReleaseInfo {
            tag: TAG.to_string(),
            version: VERSION.to_string(),
            assets: Vec::new(),
            notes: String::new(),
            via_fallback: true,
        };
        let tmp = tempfile::tempdir().unwrap();
        let err = download_and_stage_release(&cfg, &release, kind.clone(), tmp.path(), &ignore_progress, no_cancel())
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(!archive_requested(&server_404, &rel.asset));

        // Empty .sig -> Security too.
        let client = release_client(true, None).unwrap();
        let server_empty = mock_server(|_, _| http_ok(b"   \n")).await;
        let err = download_small(
            &client,
            &server_empty.url("/SHA256SUMS.txt.sig"),
            SmallDownload {
                max: MAX_SIGNATURE_BYTES,
                allow_loopback: true,
                what: CHECKSUMS_SIG_NAME,
                missing_is_security: true,
                timeout: LOOKUP_TIMEOUT,
            },
            &no_cancel(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");

        // Stalled server: cancel flag interrupts promptly, and whole timeout aborts when not cancelled.
        // Holds every connection and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicBool::new(false));
        let seen = accepted.clone();
        let stall_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
                seen.store(true, Ordering::SeqCst);
            }
        });
        let stall_url = format!("http://127.0.0.1:{port}/stall");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            wait_until("the download to reach the stalled server", || accepted.load(Ordering::SeqCst)).await;
            cancel_trigger.store(true, Ordering::SeqCst);
        });
        let err = download_small(
            &client,
            &stall_url,
            SmallDownload {
                max: 1024,
                allow_loopback: true,
                what: CHECKSUMS_NAME,
                missing_is_security: false,
                timeout: HANG_GUARD,
            },
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("취소"), "{err}");

        let err = download_small(
            &client,
            &stall_url,
            SmallDownload {
                max: 1024,
                allow_loopback: true,
                what: CHECKSUMS_NAME,
                missing_is_security: false,
                timeout: Duration::from_millis(120),
            },
            &no_cancel(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Network, "{err}");
        assert!(err.message.contains("시간이 초과"), "{err}");
        stall_task.abort();
    }

    #[tokio::test]
    async fn download_to_file_honours_cancel_while_waiting_for_response_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicBool::new(false));
        let seen = accepted.clone();
        let stall_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
                seen.store(true, Ordering::SeqCst);
            }
        });
        let stall_url = format!("http://127.0.0.1:{port}/asset.tar.gz");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            wait_until("download_to_file to reach stalled server", || accepted.load(Ordering::SeqCst)).await;
            cancel_trigger.store(true, Ordering::SeqCst);
        });
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("asset.tar.gz");
        let client = release_client(true, None).unwrap();
        let err = teamproxy_testkit::within(
            "download_to_file cancel while awaiting headers",
            download_to_file(&client, &stall_url, &dest, 1024, true, &ignore_progress, &cancel),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Other, "{err}");
        assert!(err.message.contains("취소"), "{err}");
        assert!(!dest.exists(), "cancelled header wait must not create output file");
        stall_task.abort();
    }

    #[tokio::test]
    async fn lookup_falls_back_on_rate_limits_and_bad_json_but_not_on_other_errors() {
        let rel = Arc::new(release_fixture(&ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() }, &[("teamproxy", b"x")]));
        for api in [Api::Status(403), Api::Status(429), Api::BadJson] {
            let server = release_server(rel.clone(), api).await;
            let release = fetch_latest_release_with(&test_config(&server.base())).await.unwrap();
            assert!(release.via_fallback);
            assert_eq!((release.tag.as_str(), release.version.as_str()), (TAG, VERSION));
            assert!(release.assets.is_empty());
        }
        let server = release_server(rel.clone(), Api::Json).await;
        let release = fetch_latest_release_with(&test_config(&server.base())).await.unwrap();
        assert!(!release.via_fallback);
        assert_eq!(release.assets.len(), 3);
        assert!(release.notes.contains("자체 자동 업데이트"), "{}", release.notes);

        let server = release_server(rel, Api::Status(500)).await;
        let err = fetch_latest_release_with(&test_config(&server.base())).await.unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Network, "{err}");
        assert_eq!(server.hits().len(), 1, "a 5xx is not a rate limit: no fallback");

        // Nothing listening: a network failure.
        let port = closed_port();
        let err = fetch_latest_release_with(&test_config(&format!("http://127.0.0.1:{port}"))).await.unwrap_err();
        assert_eq!(err.kind, UpdateFailureKind::Network, "{err}");
    }

    // ── end to end (loopback release server + platform swap) ─────────────

    async fn stage_and_swap(api: Api) {
        let new_bin: &[u8] = b"#!teamproxy 9.9.9 build\n";
        let kind = ReleaseAssetKind::LinuxMuslCliTarGz { arch: teamproxy_platform::current_release_arch().into() };
        let exe = exe_name();
        let rel = Arc::new(release_fixture(&kind, &[(exe.as_str(), new_bin), ("README.txt", b"readme")]));
        let server = release_server(rel.clone(), api).await;
        let config = test_config(&server.base());

        let release = fetch_latest_release_with(&config).await.unwrap();
        assert_eq!(release.tag, TAG);
        let tmp = tempfile::tempdir().unwrap();
        let calls = Mutex::new(Vec::new());
        let progress = |received: u64, total: Option<u64>| calls.lock().unwrap().push((received, total));
        let staged = download_and_stage_release(&config, &release, kind, &tmp.path().join("work"), &progress, no_cancel())
            .await
            .unwrap();
        let len = rel.archive.len() as u64;
        let calls = calls.into_inner().unwrap();
        assert_eq!(calls.first(), Some(&(0, Some(len))), "{calls:?}");
        assert_eq!(calls.last(), Some(&(len, Some(len))), "{calls:?}");
        assert_eq!((staged.tag.as_str(), staged.version.as_str(), staged.asset_name.as_str()), (TAG, VERSION, rel.asset.as_str()));
        assert_eq!(std::fs::read(staged.staged_dir.join(&exe)).unwrap(), new_bin);
        assert!(staged.staged_dir.starts_with(&staged.work_dir));
        // Signature + checksum list were fetched before the archive.
        let hits = server.hits();
        let pos = |suffix: &str| hits.iter().position(|h| h.ends_with(suffix)).unwrap();
        assert!(pos(CHECKSUMS_NAME) < pos(&rel.asset) && pos(CHECKSUMS_SIG_NAME) < pos(&rel.asset), "{hits:?}");

        // Atomic in-place swap of a standalone CLI through the platform layer.
        let install = tmp.path().join("install");
        std::fs::create_dir(&install).unwrap();
        let bin = write_file(&install, &exe, b"old build");
        let target = teamproxy_platform::standalone_cli_target(&bin, teamproxy_platform::current_release_arch());
        let applied = teamproxy_platform::apply_staged_self_update(&target, &staged.staged_dir).unwrap();
        assert_eq!(std::fs::read(&bin).unwrap(), new_bin);
        assert!(applied.replaced.iter().any(|p| p.file_name() == bin.file_name()), "{applied:?}");
        std::fs::remove_dir_all(&staged.work_dir).unwrap();
    }

    #[tokio::test]
    async fn e2e_api_lookup_verify_download_extract_and_atomic_swap() {
        stage_and_swap(Api::Json).await;
    }

    #[tokio::test]
    async fn e2e_rate_limited_api_falls_back_to_the_html_redirect() {
        stage_and_swap(Api::Status(403)).await;
    }

    async fn stage_expecting_failure(rel: Release, cancel: Arc<AtomicBool>, cancel_on_progress: bool) -> (UpdateError, bool) {
        let kind = ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() };
        let asset = rel.asset.clone();
        let server = release_server(Arc::new(rel), Api::Json).await;
        let config = test_config(&server.base());
        let release = fetch_latest_release_with(&config).await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let work_root = tmp.path().join("work");
        let flag = cancel.clone();
        let progress = move |_: u64, _: Option<u64>| {
            if cancel_on_progress {
                flag.store(true, Ordering::SeqCst);
            }
        };
        let err = download_and_stage_release(&config, &release, kind, &work_root, &progress, cancel).await.unwrap_err();
        assert!(dir_is_empty(&work_root), "the work dir is removed on failure");
        (err, archive_requested(&server, &asset))
    }

    #[tokio::test]
    async fn e2e_tampered_signature_never_requests_the_archive() {
        let kind = ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() };
        // Signed by a key the config does not trust.
        let mut rel = release_fixture(&kind, &[("teamproxy", b"x")]);
        rel.sig = sign_checksums_ed25519(TAG, &rel.sums, &OTHER_SEED);
        let (err, archive_hit) = stage_expecting_failure(rel, no_cancel(), false).await;
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(!archive_hit, "the archive must not be requested after a bad signature");

        // A list changed after signing (one byte).
        let mut rel = release_fixture(&kind, &[("teamproxy", b"x")]);
        rel.sums[0] = if rel.sums[0] == b'a' { b'b' } else { b'a' };
        let (err, archive_hit) = stage_expecting_failure(rel, no_cancel(), false).await;
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(!archive_hit);

        // A valid signature for another tag (replayed old release).
        let mut rel = release_fixture(&kind, &[("teamproxy", b"x")]);
        rel.sig = sign_checksums_ed25519("v2.0.19", &rel.sums, &SEED);
        let (err, archive_hit) = stage_expecting_failure(rel, no_cancel(), false).await;
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(!archive_hit);
    }

    #[tokio::test]
    async fn e2e_unlisted_or_mismatched_archive_is_a_security_failure() {
        let kind = ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() };
        // Signed list without our archive: never downloaded.
        let mut rel = release_fixture(&kind, &[("teamproxy", b"x")]);
        rel.sums = format!("{}  TeamProxy-{VERSION}-something-else.tar.gz\n", "1".repeat(64)).into_bytes();
        rel.sig = sign_checksums_ed25519(TAG, &rel.sums, &SEED);
        let (err, archive_hit) = stage_expecting_failure(rel, no_cancel(), false).await;
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(!archive_hit);

        // Archive swapped on the server after signing.
        let mut rel = release_fixture(&kind, &[("teamproxy", b"x")]);
        rel.archive = tar_gz(&[Item::File("teamproxy", b"evil")]);
        let (err, archive_hit) = stage_expecting_failure(rel, no_cancel(), false).await;
        assert_eq!(err.kind, UpdateFailureKind::Security, "{err}");
        assert!(err.message.contains("SHA-256"), "{err}");
        assert!(archive_hit);
    }

    #[tokio::test]
    async fn e2e_cancel_during_download_stops_and_cleans_up() {
        let kind = ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() };
        let rel = release_fixture(&kind, &[("teamproxy", b"x")]);
        let (err, _) = stage_expecting_failure(rel, no_cancel(), true).await;
        assert_eq!(err.kind, UpdateFailureKind::Other, "{err}");
        assert!(err.message.contains("취소"), "{err}");
    }

    #[tokio::test]
    async fn perform_refuses_unsupported_installs_before_any_request() {
        let rel = Arc::new(release_fixture(&ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() }, &[("teamproxy", b"x")]));
        let server = release_server(rel, Api::Json).await;
        let config = test_config(&server.base());
        for reason in [UnsupportedInstallReason::DevBuild, UnsupportedInstallReason::TempFolder] {
            let events = Mutex::new(Vec::new());
            let on_event = |e: UpdateEvent| events.lock().unwrap().push(e);
            let target = SelfUpdateTarget::Unsupported(reason);
            let work = tempfile::tempdir().unwrap();
            let marker = work.path().join("self-update-applied.json");
            let err = perform_self_update_in(&config, "2.0.20", &target, true, &on_event, no_cancel(), work.path(), &marker)
                .await
                .unwrap_err();
            assert!(!marker.exists(), "a refused update writes no applied marker");
            assert_eq!(err.kind, UpdateFailureKind::UnsupportedPath, "{reason:?}");
            assert_eq!(err.message, unsupported_reason_message(reason));
            assert!(events.lock().unwrap().is_empty());
        }
        assert!(server.hits().is_empty(), "{:?}", server.hits());
    }

    #[tokio::test]
    async fn perform_stops_when_up_to_date_and_force_never_downgrades() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = write_file(tmp.path(), &exe_name(), b"current");
        let target = teamproxy_platform::standalone_cli_target(&bin, teamproxy_platform::current_release_arch());
        let kind = asset_kind_for_target(&target).unwrap_or(ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() });
        let rel = Arc::new(release_fixture(&kind, &[("teamproxy", b"x")]));
        let server = release_server(rel.clone(), Api::Json).await;
        let config = test_config(&server.base());
        let ignore = |_: UpdateEvent| {};
        let marker = tmp.path().join("self-update-applied.json");
        for (current, force) in [(VERSION, false), ("10.0.0", false), ("10.0.0", true)] {
            let outcome = perform_self_update_in(&config, current, &target, force, &ignore, no_cancel(), tmp.path(), &marker)
                .await
                .unwrap();
            assert_eq!(outcome, SelfUpdateOutcome::UpToDate { current: current.to_string(), latest: VERSION.to_string() });
        }
        assert!(!marker.exists(), "an up-to-date check writes no applied marker");
        assert!(!archive_requested(&server, &rel.asset));
        assert!(!server.hits().iter().any(|h| h.ends_with(CHECKSUMS_NAME)));
        assert_eq!(std::fs::read(&bin).unwrap(), b"current");
    }

    #[tokio::test]
    async fn e2e_perform_self_update_replaces_a_standalone_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = exe_name();
        let bin = write_file(tmp.path(), &exe, b"old build");
        let target = teamproxy_platform::standalone_cli_target(&bin, teamproxy_platform::current_release_arch());
        let new_bin: &[u8] = b"#!teamproxy 9.9.9 build\n";
        let supported_kind = asset_kind_for_target(&target);
        // macOS standalone CLIs have no release asset; serve the Linux archive and expect a refusal.
        let kind = supported_kind.clone().unwrap_or(ReleaseAssetKind::LinuxMuslCliTarGz { arch: "x64".into() });
        let rel = Arc::new(release_fixture(&kind, &[(exe.as_str(), new_bin), ("README.txt", b"readme")]));
        let server = release_server(rel.clone(), Api::Json).await;
        let config = test_config(&server.base());
        let events = Mutex::new(Vec::new());
        let on_event = |e: UpdateEvent| events.lock().unwrap().push(e);
        let work_root = tmp.path().join("work");
        let marker = tmp.path().join("state").join("self-update-applied.json");
        let result =
            perform_self_update_in(&config, "2.0.20", &target, false, &on_event, no_cancel(), &work_root, &marker).await;
        assert!(dir_is_empty(&work_root), "the work dir is removed after apply or refusal");
        let events = events.into_inner().unwrap();
        assert!(matches!(events.first(), Some(UpdateEvent::Check { update_available: true, .. })), "{events:?}");

        if supported_kind.is_none() {
            let err = result.unwrap_err();
            assert_eq!(err.kind, UpdateFailureKind::UnsupportedPath, "{err}");
            assert!(!archive_requested(&server, &rel.asset));
            assert_eq!(std::fs::read(&bin).unwrap(), b"old build");
            assert!(!marker.exists(), "a refused update writes no applied marker");
            return;
        }
        let outcome = result.unwrap();
        let SelfUpdateOutcome::Applied { from, to, replaced } = outcome else {
            panic!("expected Applied: {outcome:?}");
        };
        assert_eq!((from.as_str(), to.as_str()), ("2.0.20", VERSION));
        assert!(replaced.iter().any(|p| p.file_name() == bin.file_name()), "{replaced:?}");
        // The swap is announced to running servers through the injected (temp) marker path only.
        let written = crate::auto_update::read_applied_marker_at(&marker).expect("applied marker");
        assert_eq!((written.from.as_str(), written.to.as_str()), ("2.0.20", VERSION));
        assert!(written.applied_at_ms > 0);
        assert_eq!(written.replaced, replaced.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>());
        assert_eq!(std::fs::read(&bin).unwrap(), new_bin);
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| match e {
                UpdateEvent::Check { .. } => "check",
                UpdateEvent::Download { .. } => "download",
                UpdateEvent::Verify { .. } => "verify",
                UpdateEvent::Apply { .. } => "apply",
            })
            .collect();
        let first = |k: &str| kinds.iter().position(|x| *x == k).unwrap();
        assert!(first("check") < first("download") && first("download") < first("verify") && first("verify") < first("apply"), "{kinds:?}");
        assert!(events.contains(&UpdateEvent::Download { received: rel.archive.len() as u64, total: Some(rel.archive.len() as u64) }));
    }
}
