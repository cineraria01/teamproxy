//! Declarative external AI CLI catalog + on-demand prerequisite installer.
//!
//! The one source of truth for the five pool CLIs (`claude`, `codex`, `agy`, `grok`,
//! `cursor-agent`): which binary names to look for, the env override, the official installer URLs
//! and the hosts they (and every redirect hop) may live on, and whether a login needs the binary.
//! [`detect_external_cli`] finds a binary (env override → platform default install dirs → `PATH`)
//! so a fresh install is found before `PATH` is refreshed; [`install_external_cli`] downloads the
//! official script (https + host allow-list on every hop, 2 MiB cap) and runs it through
//! [`teamproxy_platform::run_installer_script`] with every output line redacted.
//!
//! `TeamGateway` needs no external CLI: [`external_cli_for_pool`] returns `None` for it.

use crate::config::PoolKind;
use anyhow::Result;
use serde::Serialize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use teamproxy_platform::InstallerKind;

/// Whether logging into a pool needs its external CLI on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CliLoginRequirement {
    /// Login cannot start without the binary (`agy`: the OAuth client is read out of it).
    RequiredForLogin,
    /// Login works without it, but running the pool CLI from a terminal needs it.
    RecommendedBeforeLogin,
}

/// One external CLI's official, static description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalCliSpec {
    pub pool: PoolKind,
    /// Stable id used in `--json` output and GUI keys (`claude`, `codex`, `agy`, `grok`, `cursor-agent`).
    pub id: &'static str,
    pub display_name: &'static str,
    /// Binary names in lookup order (first one is the canonical name / bare fallback).
    pub binary_names: &'static [&'static str],
    /// Env var naming an explicit binary path (checked first).
    pub env_override: &'static str,
    /// Older env vars honoured after [`Self::env_override`] (e.g. `TEAMCURSOR_CURSOR_BIN`).
    pub legacy_env_overrides: &'static [&'static str],
    /// Official POSIX (`install.sh`) installer URL — macOS / Linux.
    pub unix_installer_url: &'static str,
    /// Official PowerShell (`install.ps1`) installer URL — Windows.
    pub windows_installer_url: &'static str,
    /// Hosts the installer URL and every redirect hop may resolve to (exact, case-insensitive).
    pub allowed_hosts: &'static [&'static str],
    pub login_requirement: CliLoginRequirement,
    /// Manual alternative shown when the one-click install fails — macOS / Linux.
    pub manual_fallback_unix: &'static str,
    /// Manual alternative shown when the one-click install fails — Windows.
    pub manual_fallback_windows: &'static str,
}

impl ExternalCliSpec {
    /// The installer URL for an installer flavour.
    pub fn installer_url_for(&self, kind: InstallerKind) -> &'static str {
        match kind {
            InstallerKind::PosixShell => self.unix_installer_url,
            InstallerKind::PowerShell => self.windows_installer_url,
        }
    }

    /// The installer URL for this OS.
    pub fn installer_url(&self) -> &'static str {
        self.installer_url_for(teamproxy_platform::current_os_installer_kind())
    }

    /// The manual alternative for an installer flavour.
    pub fn manual_fallback_for(&self, kind: InstallerKind) -> &'static str {
        match kind {
            InstallerKind::PosixShell => self.manual_fallback_unix,
            InstallerKind::PowerShell => self.manual_fallback_windows,
        }
    }

    /// The manual alternative for this OS.
    pub fn manual_fallback_hint(&self) -> &'static str {
        self.manual_fallback_for(teamproxy_platform::current_os_installer_kind())
    }

    /// The one-line terminal command equivalent to the one-click install, for a flavour
    /// (`curl -fsSL <url> | bash` / `irm <url> | iex`) — what "수동 명령 복사" copies.
    pub fn manual_install_command_for(&self, kind: InstallerKind) -> String {
        match kind {
            InstallerKind::PosixShell => format!("curl -fsSL {} | bash", self.unix_installer_url),
            InstallerKind::PowerShell => format!("irm {} | iex", self.windows_installer_url),
        }
    }

    /// [`Self::manual_install_command_for`] for this OS.
    pub fn manual_install_command(&self) -> String {
        self.manual_install_command_for(teamproxy_platform::current_os_installer_kind())
    }

    pub fn required_for_login(&self) -> bool {
        self.login_requirement == CliLoginRequirement::RequiredForLogin
    }

    /// `teamproxy cli install <pool>` for this CLI.
    pub fn install_cli_command(&self) -> String {
        format!("teamproxy cli install {}", self.pool.pool_key())
    }
}

/// The five external CLIs, in pool order (Claude, Codex, Agy, Grok, Cursor).
pub static ALL_EXTERNAL_CLIS: [ExternalCliSpec; 5] = [
    ExternalCliSpec {
        pool: PoolKind::Anthropic,
        id: "claude",
        display_name: "Claude Code CLI",
        binary_names: &["claude"],
        env_override: "TEAMCLAUDE_CLAUDE_BIN",
        legacy_env_overrides: &[],
        unix_installer_url: "https://claude.ai/install.sh",
        windows_installer_url: "https://claude.ai/install.ps1",
        allowed_hosts: &["claude.ai", "downloads.claude.ai"],
        login_requirement: CliLoginRequirement::RecommendedBeforeLogin,
        manual_fallback_unix: "brew install --cask claude-code",
        manual_fallback_windows: "winget install Anthropic.ClaudeCode",
    },
    ExternalCliSpec {
        pool: PoolKind::Codex,
        id: "codex",
        display_name: "OpenAI Codex CLI",
        binary_names: &["codex"],
        env_override: "TEAMCODEX_CODEX_BIN",
        legacy_env_overrides: &[],
        unix_installer_url: "https://chatgpt.com/codex/install.sh",
        windows_installer_url: "https://chatgpt.com/codex/install.ps1",
        allowed_hosts: &["chatgpt.com", "releases.openai.com"],
        login_requirement: CliLoginRequirement::RecommendedBeforeLogin,
        manual_fallback_unix: "npm install -g @openai/codex 또는 brew install --cask codex",
        manual_fallback_windows: "npm install -g @openai/codex",
    },
    ExternalCliSpec {
        pool: PoolKind::Agy,
        id: "agy",
        display_name: "Antigravity (agy) CLI",
        binary_names: &["agy"],
        env_override: "TEAMAGY_AGY_BIN",
        legacy_env_overrides: &[],
        unix_installer_url: "https://antigravity.google/cli/install.sh",
        windows_installer_url: "https://antigravity.google/cli/install.ps1",
        allowed_hosts: &["antigravity.google", "storage.googleapis.com", "dl.google.com"],
        login_requirement: CliLoginRequirement::RequiredForLogin,
        manual_fallback_unix: "공식 페이지 https://antigravity.google 에서 설치",
        manual_fallback_windows: "공식 페이지 https://antigravity.google 에서 설치",
    },
    ExternalCliSpec {
        pool: PoolKind::Grok,
        id: "grok",
        display_name: "xAI Grok CLI",
        binary_names: &["grok"],
        env_override: "TEAMGROK_GROK_BIN",
        legacy_env_overrides: &[],
        unix_installer_url: "https://x.ai/cli/install.sh",
        windows_installer_url: "https://x.ai/cli/install.ps1",
        allowed_hosts: &["x.ai", "downloads.x.ai", "releases.x.ai"],
        login_requirement: CliLoginRequirement::RecommendedBeforeLogin,
        manual_fallback_unix: "공식 페이지 https://x.ai 에서 설치",
        manual_fallback_windows: "공식 페이지 https://x.ai 에서 설치",
    },
    ExternalCliSpec {
        pool: PoolKind::Cursor,
        id: "cursor-agent",
        display_name: "Cursor CLI",
        binary_names: &["cursor-agent", "agent"],
        env_override: "TEAMBUILD_CURSOR_BIN",
        legacy_env_overrides: &["TEAMCURSOR_CURSOR_BIN"],
        unix_installer_url: "https://cursor.com/install",
        windows_installer_url: "https://cursor.com/install.ps1",
        allowed_hosts: &["cursor.com", "downloads.cursor.com", "cursor.sh"],
        login_requirement: CliLoginRequirement::RecommendedBeforeLogin,
        manual_fallback_unix: "공식 페이지 https://cursor.com 에서 설치",
        manual_fallback_windows: "공식 페이지 https://cursor.com 에서 설치",
    },
];

/// Pools whose CLI a fresh install sets up without a click (`teamproxy install`, the GUI's first
/// normal start): Claude Code, Codex and Antigravity. Grok and Cursor stay a one-click choice;
/// Gateway has no CLI.
pub const AUTO_INSTALL_POOLS: [PoolKind; 3] = [PoolKind::Anthropic, PoolKind::Codex, PoolKind::Agy];

/// Whether an automatic install should set up `pool`'s CLI: one of [`AUTO_INSTALL_POOLS`] and no
/// binary path is known at all (`bin_path_known` = [`ExternalCliStatus::bin_path`] is `Some`). An
/// installed CLI is kept, and an env override naming a missing file is the user's choice — the
/// launch uses that path, so installing another copy would not help.
pub fn wants_auto_install(pool: PoolKind, bin_path_known: bool) -> bool {
    AUTO_INSTALL_POOLS.contains(&pool) && !bin_path_known
}

/// The external CLI a pool launches; `None` for `Gateway` (no CLI needed).
pub fn external_cli_for_pool(pool: PoolKind) -> Option<&'static ExternalCliSpec> {
    ALL_EXTERNAL_CLIS.iter().find(|s| s.pool == pool)
}

/// The config names its own Antigravity OAuth client (`agyOAuthClientId` + `agyOAuthClientSecret`,
/// both non-blank), so an `agy` login does not need the binary to read one out of.
pub fn agy_config_has_custom_oauth(cfg: &crate::config::TeamProxyConfig) -> bool {
    let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    set(&cfg.agy_oauth_client_id) && set(&cfg.agy_oauth_client_secret)
}

/// Why a pool's interactive login (browser OAuth / device code / delegated CLI login) cannot start
/// while its external CLI is missing — `None` when it can. The one rule the CLI `login` preflight
/// and the GUI login modal share; credential import never needs the binary.
/// - Agy: the OAuth client is read out of the `agy` binary unless the config names one.
/// - Codex: teamproxy's Codex login is `codex login` itself.
pub fn oauth_login_blocked_without_cli(pool: PoolKind, agy_custom_oauth: bool) -> Option<String> {
    match pool {
        PoolKind::Agy if !agy_custom_oauth => Some(format!(
            "{} 로그인은 이 CLI에서 OAuth 클라이언트를 읽어 오므로 먼저 설치해야 합니다 (직접 지정하려면 설정에 agyOAuthClientId·agyOAuthClientSecret).",
            pool.display_title()
        )),
        PoolKind::Codex => Some(format!(
            "{} 로그인은 'codex login'으로 진행하므로 먼저 설치해야 합니다 (기존 로그인 가져오기는 설치 없이 됩니다).",
            pool.display_title()
        )),
        _ => None,
    }
}

/// Where a detected binary came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CliDetectSource {
    /// The spec's env override (or a legacy one) named the binary. The override wins even when the
    /// file is missing — then [`ExternalCliStatus::installed`] is `false`.
    EnvOverride,
    /// A platform default install location (`~/.local/bin`, `~/.grok/bin`, …).
    DefaultLocation,
    /// Found on `PATH`.
    Path,
    /// Every Cursor name found belongs to the Grok unified build, which cannot go through the
    /// proxy, and no standalone Cursor build is left on disk ([`UnifiedCliOnly`]).
    UnifiedOnly,
    /// Not found anywhere.
    NotFound,
}

/// The pool's CLI names lead only to the Grok unified build: nothing may be launched. The message
/// is the one text the lane, `teambuild run`, `cli status`/`install` and `doctor` show.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Cursor CLI 자리에 Grok 통합판만 있습니다 ({}). 통합판은 프록시를 거칠 수 없어 실행하지 않았습니다. \
     Cursor 단독판을 설치하거나('teamproxy cli install cursor') TEAMBUILD_CURSOR_BIN으로 단독판 실행 파일을 지정하세요.",
    .path.display()
)]
pub struct UnifiedCliOnly {
    /// The name that leads to the unified build.
    pub path: PathBuf,
}

/// One CLI's detected state. Serialized as the `cli status --json` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalCliStatus {
    /// Pool key (`claude`, `codex`, `agy`, `grok`, `cursor`).
    pub pool: &'static str,
    pub id: &'static str,
    pub display_name: &'static str,
    pub installed: bool,
    pub bin_path: Option<PathBuf>,
    pub source: CliDetectSource,
    /// First meaningful `--version` line (only when probed).
    pub version: Option<String>,
    pub installer_url: &'static str,
    pub manual_fallback_hint: &'static str,
    pub manual_install_command: String,
    pub required_for_login: bool,
    /// The binary's directory is on the current process `PATH` (a new terminal finds it).
    pub path_in_env: bool,
}

impl ExternalCliStatus {
    /// Set when only the Grok unified build was found (not the same as "not installed").
    pub fn unified_only(&self) -> Option<UnifiedCliOnly> {
        let path = self.bin_path.clone()?;
        (self.source == CliDetectSource::UnifiedOnly).then_some(UnifiedCliOnly { path })
    }
}

/// Inputs of a detection: the process env by default ([`DetectContext::from_process`]), or
/// explicit values in tests so no global env is touched.
#[derive(Debug, Clone, Default)]
pub struct DetectContext {
    /// Values of the env override variables (`name → value`); `None` = read the process env.
    pub env: Option<Vec<(String, OsString)>>,
    /// Default install candidates; `None` = [`default_bin_candidates`].
    pub candidates: Option<Vec<PathBuf>>,
    /// `PATH` value; `None` = the process `PATH`.
    pub path_var: Option<OsString>,
    /// The Cursor installer's builds folder; `None` =
    /// [`teamproxy_platform::default_cursor_versions_dir`].
    pub cursor_versions_dir: Option<PathBuf>,
}

impl DetectContext {
    pub fn from_process() -> Self {
        Self::default()
    }
}

/// The platform default install candidates for a pool's CLI (empty for `Gateway`).
pub fn default_bin_candidates(pool: PoolKind) -> Vec<PathBuf> {
    match pool {
        PoolKind::Anthropic => teamproxy_platform::default_claude_bin_candidates(),
        PoolKind::Codex => teamproxy_platform::default_codex_bin_candidates(),
        PoolKind::Agy => teamproxy_platform::default_agy_bin_candidates(),
        PoolKind::Grok => teamproxy_platform::default_grok_bin_candidates(),
        PoolKind::Cursor => teamproxy_platform::default_cursor_bin_candidates(),
        PoolKind::Gateway => Vec::new(),
    }
}

/// Timeout of one `<bin> --version` probe.
pub const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum installer script size.
pub const MAX_INSTALLER_SCRIPT_BYTES: usize = 2 * 1024 * 1024;
/// Maximum redirect hops followed (each one re-validated).
pub const MAX_INSTALLER_REDIRECTS: usize = 5;
/// Default wall-clock limit of one installer run.
pub const DEFAULT_INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Resolve the binary a pool should launch: env override (returned even when missing, as before)
/// → first existing default candidate → `PATH` → the bare canonical name. `Err` (Cursor only) when
/// just the Grok unified build is there, so no caller can launch it.
pub fn resolve_external_cli_bin(spec: &ExternalCliSpec) -> Result<PathBuf, UnifiedCliOnly> {
    resolve_external_cli_bin_in(spec, &DetectContext::from_process())
}

/// [`resolve_external_cli_bin`] against an explicit [`DetectContext`].
pub fn resolve_external_cli_bin_in(spec: &ExternalCliSpec, ctx: &DetectContext) -> Result<PathBuf, UnifiedCliOnly> {
    let LocatedCli { path, source, .. } = locate_external_cli(spec, ctx);
    match source {
        CliDetectSource::UnifiedOnly => Err(UnifiedCliOnly { path }),
        _ => Ok(path),
    }
}

/// Where the one shared lookup ([`locate_external_cli`]) landed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LocatedCli {
    /// The binary to launch (the bare canonical name when nothing was found; for
    /// [`CliDetectSource::UnifiedOnly`] the refused name, which must not be launched).
    path: PathBuf,
    source: CliDetectSource,
    /// `path` is an existing file to launch (always `false` for [`CliDetectSource::NotFound`] and
    /// [`CliDetectSource::UnifiedOnly`]).
    exists: bool,
}

/// Which Grok program a Cursor CLI name really starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrokProgram {
    /// The unified build (`agent-host`) that took over Cursor's names.
    Unified,
    /// The Grok CLI under its own `agent` name (`~/.grok/bin/agent`): never Cursor's CLI, but no
    /// sign that Cursor's was replaced either.
    OwnCli,
}

/// Links followed from one candidate (the usual kernel limit).
const MAX_LINK_HOPS: usize = 40;
/// Text the Cursor CLI writes into the Windows launchers it switched to the unified build; its own
/// installer recognizes them by it.
const UNIFIED_LAUNCHER_MARK: &str = "cursor-agent-host-switch";
/// Largest launcher script read when looking for [`UNIFIED_LAUNCHER_MARK`].
const MAX_LAUNCHER_BYTES: u64 = 256 * 1024;

/// Whether a file found under a Cursor name is in fact a Grok program, from where its links lead
/// (each hop counts: `~/.grok/bin/agent-host` may itself be a link to a versioned download) and,
/// for a Windows script launcher, its text. Nothing is started.
fn grok_program_behind(candidate: &Path) -> Option<GrokProgram> {
    let is_named = |p: &Path, name: &str| p.file_stem().is_some_and(|s| s.eq_ignore_ascii_case(name));
    let switched_launcher = candidate
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
        && std::fs::metadata(candidate).is_ok_and(|m| m.len() <= MAX_LAUNCHER_BYTES)
        && std::fs::read(candidate).is_ok_and(|b| String::from_utf8_lossy(&b).contains(UNIFIED_LAUNCHER_MARK));
    let hops = link_hops(candidate);
    if switched_launcher || hops.iter().any(|p| is_named(p, "agent-host")) {
        return Some(GrokProgram::Unified);
    }
    let in_grok_home = hops.iter().any(|p| p.components().any(|c| c.as_os_str() == ".grok"));
    in_grok_home.then(|| {
        // The Grok installer itself only makes `grok` and `agent`; `cursor-agent` is a takeover.
        if is_named(candidate, "cursor-agent") {
            GrokProgram::Unified
        } else {
            GrokProgram::OwnCli
        }
    })
}

/// `path` and every path its links lead through, the real file last.
fn link_hops(path: &Path) -> Vec<PathBuf> {
    let mut current = path.to_path_buf();
    let mut hops = vec![current.clone()];
    for _ in 0..MAX_LINK_HOPS {
        // A relative target counts from the link's real folder, which may itself be behind a link.
        if let (Some(Ok(dir)), Some(name)) = (current.parent().map(std::fs::canonicalize), current.file_name()) {
            current = dir.join(name);
            hops.push(current.clone());
        }
        let Ok(target) = std::fs::read_link(&current) else {
            break;
        };
        current = match current.parent() {
            Some(dir) => dir.join(target),
            None => target,
        };
        hops.push(current.clone());
    }
    hops
}

/// The date of a Cursor build folder named `YYYY.MM.DD-<hash>`; `None` for any other name
/// (`.tmp-…` downloads, `….previous` leftovers).
fn cursor_build_date(folder: &str) -> Option<(u16, u8, u8)> {
    let (date, hash) = folder.split_once('-')?;
    if hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let parts: Vec<&str> = date.split('.').collect();
    let [year, month, day] = parts[..] else {
        return None;
    };
    let digits = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_digit());
    if !(digits(year, 4) && digits(month, 2) && digits(day, 2)) {
        return None;
    }
    let (month, day) = (month.parse().ok()?, day.parse().ok()?);
    ((1..=12).contains(&month) && (1..=31).contains(&day)).then_some((year.parse().ok()?, month, day))
}

/// The newest runnable standalone Cursor build under `versions_dir` (by the date in the folder
/// name; two builds of one day by their file time).
fn newest_cursor_build(versions_dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(versions_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let date = cursor_build_date(entry.file_name().to_str()?)?;
            let bin = teamproxy_platform::cursor_build_executable(&entry.path())?;
            let modified = std::fs::metadata(&bin).and_then(|m| m.modified()).ok();
            grok_program_behind(&bin).is_none().then_some((date, modified, bin))
        })
        .max()
        .map(|(_, _, bin)| bin)
}

/// An env override variable's value from the context (process env when `ctx.env` is `None`).
fn ctx_env_value(ctx: &DetectContext, name: &str) -> Option<OsString> {
    match &ctx.env {
        Some(vars) => vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()),
        None => std::env::var_os(name),
    }
}

/// The first env override (primary, then legacy) holding a non-blank value, with that value.
fn env_override_in(spec: &ExternalCliSpec, ctx: &DetectContext) -> Option<(&'static str, OsString)> {
    std::iter::once(spec.env_override)
        .chain(spec.legacy_env_overrides.iter().copied())
        .find_map(|name| {
            ctx_env_value(ctx, name)
                .filter(|v| !v.to_string_lossy().trim().is_empty())
                .map(|v| (name, v))
        })
}

/// The name of the env override that currently decides this CLI's path (primary before legacy),
/// e.g. for a "check <VAR>" hint when that path cannot be started.
pub fn active_env_override(spec: &ExternalCliSpec) -> Option<&'static str> {
    env_override_in(spec, &DetectContext::from_process()).map(|(name, _)| name)
}

/// The single lookup rule both [`resolve_external_cli_bin`] (what to launch) and
/// [`detect_external_cli_in`] (what to show) use:
/// 1. `env_override`, then each legacy override — a non-blank value wins even when the file is
///    missing (the launch then fails loudly on the path the user set, as before);
/// 2. for each of `binary_names` in order: the first existing platform default install candidate
///    of that name (found before `PATH` is refreshed), then that name on `PATH`. For Cursor, a
///    file that is really a Grok program ([`grok_program_behind`]) is passed over;
/// 3. when Cursor's names were passed over and nothing else was found: the newest standalone build
///    the Cursor installer left on disk ([`newest_cursor_build`]), else
///    [`CliDetectSource::UnifiedOnly`] when the unified build was among them;
/// 4. the bare canonical name (`binary_names[0]`).
fn locate_external_cli(spec: &ExternalCliSpec, ctx: &DetectContext) -> LocatedCli {
    if let Some((_, value)) = env_override_in(spec, ctx) {
        let path = PathBuf::from(&value);
        if path.is_file() {
            return LocatedCli { path, source: CliDetectSource::EnvOverride, exists: true };
        }
        // A bare-name override (e.g. `TEAMCLAUDE_CLAUDE_BIN=claude`) is launched via `PATH` by
        // `Command::new`, so look it up on `PATH` instead of only checking `./<name>` in CWD.
        let is_bare_name = !path.is_absolute()
            && !value.to_string_lossy().contains(['/', '\\'])
            && matches!(path.components().next(), Some(std::path::Component::Normal(_)))
            && path.components().count() == 1;
        if is_bare_name {
            if let Some(name) = value.to_str() {
                let found = match &ctx.path_var {
                    Some(path_var) => teamproxy_platform::resolve_binary_in_path_var(name, path_var),
                    None => teamproxy_platform::resolve_binary_in_path(name),
                };
                if let Some(resolved) = found {
                    return LocatedCli { path: resolved, source: CliDetectSource::EnvOverride, exists: true };
                }
            }
        }
        return LocatedCli { path, source: CliDetectSource::EnvOverride, exists: false };
    }
    let defaults;
    let candidates: &[PathBuf] = match &ctx.candidates {
        Some(c) => c,
        None => {
            defaults = default_bin_candidates(spec.pool);
            &defaults
        }
    };
    // Each binary name is looked up everywhere (its default candidates, then `PATH`) before the
    // next one, so a generic later name (Cursor's `agent`) never beats a real `cursor-agent` on
    // `PATH`. A candidate belongs to the name its file stem matches (case-insensitive, `.exe`/
    // `.cmd` ignored); one matching no name belongs to the canonical first name, so single-name
    // pools keep "all candidates → PATH".
    let name_index = |cand: &Path| -> usize {
        let stem = cand.file_stem().map(|s| s.to_string_lossy());
        spec.binary_names
            .iter()
            .position(|n| stem.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(n)))
            .unwrap_or(0)
    };
    let mut passed_over: Vec<(GrokProgram, PathBuf)> = Vec::new();
    let mut usable = |path: &Path| {
        let grok = if spec.pool == PoolKind::Cursor { grok_program_behind(path) } else { None };
        passed_over.extend(grok.map(|program| (program, path.to_path_buf())));
        grok.is_none()
    };
    let path_var = ctx.path_var.clone().or_else(|| std::env::var_os("PATH"));
    let path_dirs: Vec<PathBuf> = path_var.iter().flat_map(std::env::split_paths).collect();
    for (index, name) in spec.binary_names.iter().enumerate() {
        if let Some(found) = candidates.iter().find(|c| name_index(c) == index && c.is_file() && usable(c)) {
            return LocatedCli { path: found.clone(), source: CliDetectSource::DefaultLocation, exists: true };
        }
        // One `PATH` folder at a time, so a copy behind a passed-over one is still found.
        let found = path_dirs
            .iter()
            .filter_map(|dir| {
                let one = std::env::join_paths([dir]).ok()?;
                teamproxy_platform::resolve_binary_in_path_var(name, &one)
            })
            .find(|p| usable(p));
        if let Some(path) = found {
            return LocatedCli { path, source: CliDetectSource::Path, exists: true };
        }
    }
    if !passed_over.is_empty() {
        let versions_dir =
            ctx.cursor_versions_dir.clone().unwrap_or_else(teamproxy_platform::default_cursor_versions_dir);
        if let Some(path) = newest_cursor_build(&versions_dir) {
            return LocatedCli { path, source: CliDetectSource::DefaultLocation, exists: true };
        }
        if let Some((_, path)) = passed_over.into_iter().find(|(program, _)| *program == GrokProgram::Unified) {
            return LocatedCli { path, source: CliDetectSource::UnifiedOnly, exists: false };
        }
    }
    LocatedCli {
        path: PathBuf::from(spec.binary_names.first().copied().unwrap_or(spec.id)),
        source: CliDetectSource::NotFound,
        exists: false,
    }
}

/// `dir` is one of the entries of `path_var` (the process `PATH` when `None`). Windows paths
/// compare case-insensitively.
fn dir_on_path(dir: &Path, path_var: Option<&std::ffi::OsStr>) -> bool {
    let process_path;
    let path_var = match path_var {
        Some(v) => v,
        None => {
            process_path = std::env::var_os("PATH");
            match process_path.as_deref() {
                Some(v) => v,
                None => return false,
            }
        }
    };
    let case_insensitive = teamproxy_platform::current_os_installer_kind() == InstallerKind::PowerShell;
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['/', '\\']).to_string();
    let want = norm(dir);
    std::env::split_paths(path_var).any(|entry| {
        if entry.as_os_str().is_empty() {
            return false;
        }
        entry == dir || {
            let got = norm(&entry);
            if case_insensitive {
                got.eq_ignore_ascii_case(&want)
            } else {
                got == want
            }
        }
    })
}

/// [`resolve_external_cli_bin`] for the pools whose CLI names are their own: every pool but
/// `Gateway` (never launches one) and `Cursor` (its names may lead to the Grok unified build — use
/// [`crate::providers::cursor::resolve_cursor_bin`]). Calling this for those two is a programming error.
pub fn resolve_pool_cli_bin(pool: PoolKind) -> PathBuf {
    let spec = external_cli_for_pool(pool).expect("every pool except Gateway has an external CLI spec");
    resolve_external_cli_bin(spec).expect("only Cursor's names can lead to the unified build")
}

/// Detect one pool's CLI from the process env (`None` for `Gateway`).
pub fn detect_external_cli(pool: PoolKind, probe_version: bool) -> Option<ExternalCliStatus> {
    external_cli_for_pool(pool).map(|spec| detect_external_cli_in(spec, &DetectContext::from_process(), probe_version))
}

/// [`detect_external_cli`] without spawning anything (file existence only) — the hot-path check.
pub fn detect_external_cli_fast(pool: PoolKind) -> Option<ExternalCliStatus> {
    detect_external_cli(pool, false)
}

/// All five CLIs, in catalog order.
pub fn detect_all_external_clis(probe_version: bool) -> Vec<ExternalCliStatus> {
    ALL_EXTERNAL_CLIS
        .iter()
        .map(|spec| detect_external_cli_in(spec, &DetectContext::from_process(), probe_version))
        .collect()
}

/// Detection against an explicit [`DetectContext`] (test seam).
///
/// Uses the same lookup as [`resolve_external_cli_bin`]. `installed` is `true` only when the
/// binary that would be launched is an existing file: an env override naming a missing file gives
/// `installed = false`, `source = EnvOverride`, `bin_path = Some(<that path>)` (so the broken
/// override is visible instead of silently falling through to another copy the launch would not
/// use). `bin_path` is `None` only for [`CliDetectSource::NotFound`]; for
/// [`CliDetectSource::UnifiedOnly`] it is the refused name, with `installed = false`. A bare-name override
/// (`TEAMCLAUDE_CLAUDE_BIN=claude`) is resolved on `PATH` when not a file in the current dir.
pub fn detect_external_cli_in(spec: &ExternalCliSpec, ctx: &DetectContext, probe_version: bool) -> ExternalCliStatus {
    let located = locate_external_cli(spec, ctx);
    let installed = located.exists;
    let version = if installed && probe_version {
        probe_cli_version(&located.path, VERSION_PROBE_TIMEOUT)
    } else {
        None
    };
    let path_in_env = installed
        && located
            .path
            .parent()
            .is_some_and(|dir| !dir.as_os_str().is_empty() && dir_on_path(dir, ctx.path_var.as_deref()));
    ExternalCliStatus {
        pool: spec.pool.pool_key(),
        id: spec.id,
        display_name: spec.display_name,
        installed,
        bin_path: (located.source != CliDetectSource::NotFound).then_some(located.path),
        source: located.source,
        version,
        installer_url: spec.installer_url(),
        manual_fallback_hint: spec.manual_fallback_hint(),
        manual_install_command: spec.manual_install_command(),
        required_for_login: spec.required_for_login(),
        path_in_env,
    }
}

/// Bytes of each `--version` output stream kept (the rest is drained and dropped).
const VERSION_PROBE_OUTPUT_CAP: u64 = 64 * 1024;
/// How long to wait for the output readers after the probed process exited.
const VERSION_PROBE_READER_GRACE: Duration = Duration::from_millis(500);
/// Maximum characters of an extracted version line.
const MAX_VERSION_LINE_CHARS: usize = 120;

/// Run `<bin> --version` once (stdin null, `TEAMCLAUDE_*` removed, hidden window) and return the
/// first meaningful line; `None` on timeout / failure.
///
/// A non-zero exit is a failure (its output is an error message, not a version). stdout is
/// preferred; stderr is used when stdout has no meaningful line. On timeout the process is killed
/// and reaped. The line is redacted.
pub fn probe_cli_version(bin: &Path, timeout: Duration) -> Option<String> {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(bin);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("TEAMCLAUDE_") {
            cmd.env_remove(&key);
        }
    }
    teamproxy_platform::configure_isolated_process_group(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    let pid = child.id();

    // Readers on their own threads so a chatty child never blocks on a full pipe while we poll.
    let (tx, rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
    let mut readers = 0;
    if let Some(out) = child.stdout.take() {
        readers += 1;
        spawn_probe_reader(out, true, tx.clone());
    }
    if let Some(err) = child.stderr.take() {
        readers += 1;
        spawn_probe_reader(err, false, tx.clone());
    }
    drop(tx);

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                teamproxy_platform::kill_process_tree(pid);
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    }?;
    if !status.success() {
        return None;
    }

    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let grace_end = std::time::Instant::now() + VERSION_PROBE_READER_GRACE;
    for _ in 0..readers {
        let left = grace_end.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok((true, bytes)) => stdout = bytes,
            Ok((false, bytes)) => stderr = bytes,
            Err(_) => {
                teamproxy_platform::kill_process_tree(pid);
                break;
            }
        }
    }
    extract_version_line(&String::from_utf8_lossy(&stdout))
        .or_else(|| extract_version_line(&String::from_utf8_lossy(&stderr)))
        .map(|line| crate::config::redact_log_line(&line))
}

/// Read one probe stream (capped), drain the rest, and hand the bytes back.
fn spawn_probe_reader(
    stream: impl std::io::Read + Send + 'static,
    is_stdout: bool,
    tx: std::sync::mpsc::Sender<(bool, Vec<u8>)>,
) {
    std::thread::spawn(move || {
        use std::io::Read;
        let mut stream = stream;
        let mut buf = Vec::new();
        let _ = (&mut stream).take(VERSION_PROBE_OUTPUT_CAP).read_to_end(&mut buf);
        let _ = std::io::copy(&mut stream, &mut std::io::sink());
        let _ = tx.send((is_stdout, buf));
    });
}

/// The version text out of `--version` output (first non-empty line, trimmed, length-capped).
///
/// ANSI escape sequences and other control characters are removed (a tab becomes a space) before
/// the emptiness check, and the line is cut at [`MAX_VERSION_LINE_CHARS`] characters.
pub fn extract_version_line(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let clean = strip_terminal_controls(line);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            return None;
        }
        let capped: String = trimmed.chars().take(MAX_VERSION_LINE_CHARS).collect();
        Some(capped.trim_end().to_string())
    })
}

/// Drop ANSI CSI/OSC escape sequences and control characters from one line.
fn strip_terminal_controls(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek() {
                // CSI: ESC [ params… final byte in '@'..='~'.
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] … terminated by BEL or ESC \.
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                // Any other two-byte escape.
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Why an installer URL was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstallerUrlError {
    #[error("설치 주소를 해석할 수 없습니다")]
    Unparseable,
    #[error("설치 주소는 https만 허용됩니다")]
    NotHttps,
    #[error("설치 주소에 사용자 정보(user:pass@)를 넣을 수 없습니다")]
    UserInfo,
    #[error("설치 주소의 포트는 443만 허용됩니다")]
    BadPort,
    #[error("허용되지 않은 설치 호스트입니다: {0}")]
    HostNotAllowed(String),
}

/// Check one installer URL (initial or redirect hop): `https`, port absent/443, no userinfo, and
/// host exactly (case-insensitive) one of `allowed_hosts`. `allow_loopback_http_for_test` also
/// accepts `http://127.0.0.1:<any>` / `http://localhost:<any>` — test seam only.
pub fn validate_installer_url(
    url: &str,
    allowed_hosts: &[&str],
    allow_loopback_http_for_test: bool,
) -> Result<url::Url, InstallerUrlError> {
    use url::Host;
    let parsed = url::Url::parse(url).map_err(|_| InstallerUrlError::Unparseable)?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(InstallerUrlError::UserInfo);
    }
    if allow_loopback_http_for_test && matches!(parsed.scheme(), "http" | "https") {
        let loopback = match parsed.host() {
            Some(Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
            None => false,
        };
        if loopback {
            return Ok(parsed);
        }
    }
    if parsed.scheme() != "https" {
        return Err(InstallerUrlError::NotHttps);
    }
    // `port()` is `None` for the scheme default, so an explicit `:443` passes too.
    if parsed.port().is_some_and(|p| p != 443) {
        return Err(InstallerUrlError::BadPort);
    }
    match parsed.host() {
        // Exact (case-insensitive) match only: no suffix/subdomain logic, so `evilclaude.ai`,
        // `claude.ai.evil.com` and a trailing-dot `claude.ai.` are all refused.
        Some(Host::Domain(d)) if allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(d)) => Ok(parsed),
        // IP literals are never allowed, even when listed.
        Some(other) => Err(InstallerUrlError::HostNotAllowed(other.to_string())),
        None => Err(InstallerUrlError::HostNotAllowed(String::new())),
    }
}

/// TCP/TLS connect limit of an installer download.
const INSTALLER_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Whole-request limit of an installer download (headers + ≤ 2 MiB body).
const INSTALLER_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// A redirect hop the installer download policy refused (found again in the `reqwest` error chain).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct RedirectRefused(String);

/// Download an official installer script (validated URL and redirect hops, ≤ 2 MiB, non-empty,
/// no NUL, valid UTF-8).
pub async fn download_installer_script(url: &str, allowed_hosts: &[&str]) -> Result<String> {
    let hosts: Vec<String> = allowed_hosts.iter().map(|h| h.to_string()).collect();
    download_installer_script_inner(url, &hosts, false).await
}

/// A redacted Korean `anyhow` error.
fn redacted_err(message: String) -> anyhow::Error {
    anyhow::anyhow!(crate::config::redact_log_line(&message))
}

/// A Korean summary of a failed download request.
fn download_request_error(err: &reqwest::Error) -> anyhow::Error {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = source {
        if let Some(refused) = e.downcast_ref::<RedirectRefused>() {
            return redacted_err(format!("설치 스크립트 다운로드를 중단했습니다: {refused}"));
        }
        source = e.source();
    }
    if err.is_timeout() {
        return redacted_err("설치 스크립트 다운로드 시간이 초과되었습니다".to_string());
    }
    let mut detail = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(e) = source {
        detail.push_str(": ");
        detail.push_str(&e.to_string());
        source = e.source();
    }
    redacted_err(format!("설치 스크립트를 내려받지 못했습니다: {detail}"))
}

/// [`download_installer_script`] with the loopback test seam (`allow_loopback` is only ever
/// `true` for [`InstallerSource::Custom`] in tests).
async fn download_installer_script_inner(url: &str, allowed_hosts: &[String], allow_loopback: bool) -> Result<String> {
    let host_refs: Vec<&str> = allowed_hosts.iter().map(String::as_str).collect();
    let first = validate_installer_url(url, &host_refs, allow_loopback)
        .map_err(|e| redacted_err(format!("설치 스크립트 주소가 거부되었습니다: {e}")))?;

    // Every redirect hop is re-validated *before* reqwest connects to it.
    let policy_hosts = allowed_hosts.to_vec();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_INSTALLER_REDIRECTS {
            return attempt.error(RedirectRefused(format!(
                "리다이렉트가 너무 많습니다 (최대 {MAX_INSTALLER_REDIRECTS}회)"
            )));
        }
        let refs: Vec<&str> = policy_hosts.iter().map(String::as_str).collect();
        match validate_installer_url(attempt.url().as_str(), &refs, allow_loopback) {
            Ok(_) => attempt.follow(),
            Err(e) => attempt.error(RedirectRefused(format!("리다이렉트 주소가 거부되었습니다: {e}"))),
        }
    });
    let tls = crate::tls::build_rustls_client_config(&[b"http/1.1"]);
    let mut builder = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(policy)
        .connect_timeout(INSTALLER_CONNECT_TIMEOUT)
        .timeout(INSTALLER_DOWNLOAD_TIMEOUT);
    if allow_loopback {
        // A loopback mock server is never reached through a proxy.
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| redacted_err(format!("설치 스크립트 다운로드를 준비하지 못했습니다: {e}")))?;

    let mut resp = client.get(first).send().await.map_err(|e| download_request_error(&e))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(redacted_err(format!("설치 스크립트를 내려받지 못했습니다 (HTTP {})", status.as_u16())));
    }
    // Defense in depth: the final URL went through the policy, check it once more.
    validate_installer_url(resp.url().as_str(), &host_refs, allow_loopback)
        .map_err(|e| redacted_err(format!("설치 스크립트 주소가 거부되었습니다: {e}")))?;
    let too_big = || redacted_err(format!("설치 스크립트가 너무 큽니다 (최대 {} MiB)", MAX_INSTALLER_SCRIPT_BYTES / (1024 * 1024)));
    if resp.content_length().is_some_and(|len| len > MAX_INSTALLER_SCRIPT_BYTES as u64) {
        return Err(too_big());
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| download_request_error(&e))? {
        if body.len() + chunk.len() > MAX_INSTALLER_SCRIPT_BYTES {
            return Err(too_big());
        }
        body.extend_from_slice(&chunk);
    }
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(redacted_err("설치 스크립트가 비어 있습니다".to_string()));
    }
    if body.contains(&0) {
        return Err(redacted_err("설치 스크립트에 NUL 바이트가 있어 거부했습니다".to_string()));
    }
    String::from_utf8(body).map_err(|_| redacted_err("설치 스크립트가 올바른 UTF-8 텍스트가 아닙니다".to_string()))
}

/// Where the installer script comes from. Production code only ever uses `Official`; `Custom`
/// exists for tests (a loopback mock server) — there is deliberately no env var to set it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallerSource {
    Official,
    Custom { url: String, allowed_hosts: Vec<String>, allow_loopback_http: bool },
}

/// Knobs of [`install_external_cli_with`].
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub source: InstallerSource,
    pub timeout: Duration,
    /// Detection used to re-verify after the script exits.
    pub detect: DetectContext,
    /// Runner options (scratch dir parent, child-only env). `timeout` here is overwritten by
    /// [`Self::timeout`].
    pub run: teamproxy_platform::InstallerRunOptions,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            source: InstallerSource::Official,
            timeout: DEFAULT_INSTALL_TIMEOUT,
            detect: DetectContext::from_process(),
            run: teamproxy_platform::InstallerRunOptions::new(DEFAULT_INSTALL_TIMEOUT),
        }
    }
}

/// Result of one install.
#[derive(Debug, Clone)]
pub struct CliInstallOutcome {
    pub spec: &'static ExternalCliSpec,
    /// `true` = the script exited 0 and the binary is now detected.
    pub ok: bool,
    /// Detection after the run (probed with `--version`).
    pub status: ExternalCliStatus,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub timed_out: bool,
    /// Redacted output lines (capped).
    pub logs: Vec<String>,
    /// Set when the binary's dir is not on `PATH`: "새 터미널에서 바로 쓰려면 <경로>가 PATH에 포함되어야 합니다".
    pub path_hint: Option<String>,
    /// Redacted Korean failure summary when `!ok`.
    pub error: Option<String>,
}

/// Maximum redacted log lines kept in [`CliInstallOutcome::logs`].
pub const MAX_OUTCOME_LOG_LINES: usize = 400;

/// Install a pool's CLI from its official installer. `on_line` gets every redacted output line as
/// it arrives. `Err` = nothing ran (gateway pool, download/validation/spawn failure — redacted);
/// `Ok` with `ok == false` = the script ran but failed / was cancelled / the binary is still missing.
pub async fn install_external_cli(
    pool: PoolKind,
    cancel: Arc<AtomicBool>,
    on_line: impl FnMut(&str) + Send + 'static,
) -> Result<CliInstallOutcome> {
    install_external_cli_with(pool, InstallOptions::default(), cancel, on_line).await
}

/// [`install_external_cli`] with explicit [`InstallOptions`] (test seam).
pub async fn install_external_cli_with(
    pool: PoolKind,
    opts: InstallOptions,
    cancel: Arc<AtomicBool>,
    on_line: impl FnMut(&str) + Send + 'static,
) -> Result<CliInstallOutcome> {
    let spec = external_cli_for_pool(pool).ok_or_else(|| anyhow::anyhow!("별도 외부 CLI가 필요 없는 풀입니다"))?;
    let (url, hosts, allow_loopback) = match &opts.source {
        InstallerSource::Official => (
            spec.installer_url().to_string(),
            spec.allowed_hosts.iter().map(|h| h.to_string()).collect::<Vec<_>>(),
            false,
        ),
        InstallerSource::Custom { url, allowed_hosts, allow_loopback_http } => {
            (url.clone(), allowed_hosts.clone(), *allow_loopback_http)
        }
    };
    let _install_lock = lock_cli_install(&opts.run.temp_parent, spec)?;
    // A cancel during the download (up to connect + total timeout) ends the install at once, and
    // one that lands after the download but before the spawn never starts the installer: both
    // give the same `cancelled` outcome as a cancel while the script runs.
    let script = tokio::select! {
        biased;
        _ = wait_for_cancel(&cancel) => None,
        downloaded = download_installer_script_inner(&url, &hosts, allow_loopback) => Some(downloaded?),
    };

    let (run, logs) = match script {
        None => (cancelled_before_spawn(), Vec::new()),
        Some(script) => {
            let mut run_opts = opts.run.clone();
            run_opts.timeout = opts.timeout;
            let mut on_line = on_line;
            let (run, logs) = tokio::task::spawn_blocking(move || {
                if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                    return (Ok(cancelled_before_spawn()), Vec::new());
                }
                // Keep the most recent lines: the tail is what explains a failure.
                let mut logs: std::collections::VecDeque<String> = std::collections::VecDeque::new();
                let run = teamproxy_platform::run_installer_script_with(&script, &run_opts, cancel, |line| {
                    let redacted = crate::config::redact_log_line(line);
                    if logs.len() == MAX_OUTCOME_LOG_LINES {
                        logs.pop_front();
                    }
                    logs.push_back(redacted.clone());
                    on_line(&redacted);
                });
                (run, Vec::from(logs))
            })
            .await
            .map_err(|e| redacted_err(format!("설치 작업이 비정상 종료되었습니다: {e}")))?;
            let run = run.map_err(|e| redacted_err(format!("설치 스크립트를 실행하지 못했습니다: {e:#}")))?;
            (run, logs)
        }
    };

    let detect_ctx = opts.detect.clone();
    let status = tokio::task::spawn_blocking(move || detect_external_cli_in(spec, &detect_ctx, true))
        .await
        .map_err(|e| redacted_err(format!("설치 뒤 확인 작업이 비정상 종료되었습니다: {e}")))?;

    let ok = run.success && status.installed;
    let path_hint = if status.installed {
        status
            .bin_path
            .as_deref()
            .and_then(|bin| path_hint_for(bin, opts.detect.path_var.as_deref()))
            .map(|hint| crate::config::redact_log_line(&hint))
    } else {
        None
    };
    let error = (!ok).then(|| {
        let manual = format!("수동 설치: {} (또는 {})", spec.manual_install_command(), spec.manual_fallback_hint());
        let message = if run.cancelled {
            "설치가 취소되었습니다".to_string()
        } else if run.timed_out {
            format!("설치 시간이 초과되었습니다 ({}초) — {manual}", opts.timeout.as_secs())
        } else if !run.success {
            match run.exit_code {
                Some(code) => format!("설치 스크립트가 종료 코드 {code}로 실패했습니다 — {manual}"),
                None => format!("설치 스크립트가 비정상 종료되었습니다 — {manual}"),
            }
        } else if status.source == CliDetectSource::EnvOverride {
            let var_name = env_override_in(spec, &opts.detect)
                .map(|(name, _)| name)
                .unwrap_or(spec.env_override);
            let target_path = status
                .bin_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            format!(
                "설치 스크립트는 끝났지만 환경변수 {var_name}({target_path})가 존재하지 않는 경로를 가리켜 설치된 {} 실행 파일을 가렸습니다 — {var_name} 설정을 확인하거나 해제한 뒤 다시 확인해 주세요",
                spec.display_name
            )
        } else if let Some(unified) = status.unified_only() {
            format!("설치 스크립트는 끝났지만 {unified}")
        } else {
            format!("설치 스크립트는 끝났지만 {} 실행 파일을 찾지 못했습니다 — {manual}", spec.display_name)
        };
        crate::config::redact_log_line(&message)
    });
    Ok(CliInstallOutcome {
        spec,
        ok,
        status,
        exit_code: run.exit_code,
        cancelled: run.cancelled,
        timed_out: run.timed_out,
        logs,
        path_hint,
        error,
    })
}

/// Filename of the shared CLI/GUI inter-process install lock inside the config directory.
pub const INSTALL_LOCK_FILENAME: &str = "teamproxy-install.lock";

/// Error text returned immediately when another CLI or GUI process already holds the install lock.
pub const INSTALL_LOCK_BUSY_MESSAGE: &str = "다른 설치가 진행 중입니다. 완료 후 다시 시도하세요.";

/// Why the shared CLI/GUI inter-process install lock could not be acquired.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstallLockError {
    /// Another process (or another install entrypoint in this process) already holds the lock.
    #[error("{INSTALL_LOCK_BUSY_MESSAGE}")]
    Busy,
    /// Creating the config directory or opening/locking the lock file failed (fail-closed).
    #[error("설치 잠금 파일을 열지 못했습니다: {0}")]
    Failed(String),
}

/// Path of the shared CLI/GUI inter-process install lock under `config_dir`.
pub fn cli_install_lock_path_in(config_dir: &Path) -> PathBuf {
    config_dir.join(INSTALL_LOCK_FILENAME)
}

/// Path of the shared CLI/GUI inter-process install lock under the default config directory.
pub fn cli_install_lock_path() -> PathBuf {
    cli_install_lock_path_in(&teamproxy_platform::default_config_dir())
}

/// Acquire the shared CLI/GUI inter-process install lock under `config_dir` without blocking.
///
/// Uses [`teamproxy_platform::try_lock_private_file`] so CLI (`install`, `cli install`) and GUI
/// (`install_cli_and_services`, `install_external_cli`) share one OS lock file. Returns
/// [`InstallLockError::Busy`] immediately when already held, and [`InstallLockError::Failed`] on
/// symlink / permission / I/O errors (fail-closed).
pub fn try_acquire_install_lock_in(
    config_dir: &Path,
) -> std::result::Result<teamproxy_platform::PrivateFileLock, InstallLockError> {
    std::fs::create_dir_all(config_dir)
        .map_err(|e| InstallLockError::Failed(crate::config::redact_log_line(&e.to_string())))?;
    let path = cli_install_lock_path_in(config_dir);
    match teamproxy_platform::try_lock_private_file(&path) {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) => Err(InstallLockError::Busy),
        Err(e) => Err(InstallLockError::Failed(crate::config::redact_log_line(&e.to_string()))),
    }
}

/// [`try_acquire_install_lock_in`] for the default config directory.
pub fn try_acquire_install_lock(
) -> std::result::Result<teamproxy_platform::PrivateFileLock, InstallLockError> {
    try_acquire_install_lock_in(&teamproxy_platform::default_config_dir())
}

/// One installer per CLI per user at a time (a GUI click or first start, `teamproxy install`,
/// `cli install`): the config lock protocol on `<temp_parent>/../external-cli-<id>.lock` (pid +
/// nonce record, a dead owner's lock is reclaimed — an fd lock would leak into children forked
/// meanwhile). Refuses at once, without waiting, while another install of that CLI holds it.
fn lock_cli_install(temp_parent: &Path, spec: &ExternalCliSpec) -> Result<crate::config::ConfigLockGuard> {
    teamproxy_platform::create_private_dir_all(temp_parent)
        .map_err(|e| redacted_err(format!("설치 작업 폴더를 만들지 못했습니다: {e:#}")))?;
    let base = temp_parent.parent().unwrap_or(temp_parent).join(format!("external-cli-{}", spec.id));
    crate::config::acquire_config_lock(&base, Duration::ZERO).map_err(|e| {
        redacted_err(format!(
            "{} 설치가 이미 다른 창이나 터미널에서 진행 중입니다 — 끝난 뒤 다시 시도하세요 ({e:#})",
            spec.display_name
        ))
    })
}

/// How often a pending download checks the cancel flag.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Resolves once `cancel` is set (polled every [`CANCEL_POLL_INTERVAL`]).
async fn wait_for_cancel(cancel: &AtomicBool) {
    while !cancel.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
}

/// The run result of an install cancelled before the installer was spawned (same shape as a
/// cancel while it runs: no exit code, not successful).
fn cancelled_before_spawn() -> teamproxy_platform::InstallerRunResult {
    teamproxy_platform::InstallerRunResult {
        exit_code: None,
        success: false,
        timed_out: false,
        cancelled: true,
        lines_emitted: 0,
        truncated: false,
    }
}

/// "새 터미널에서 바로 쓰려면 <dir>가 PATH에 포함되어야 합니다" when `bin`'s dir is not on `path_var`.
///
/// `path_var = None` reads the process `PATH`. A bare name (no directory) gives `None`.
pub fn path_hint_for(bin: &Path, path_var: Option<&std::ffi::OsStr>) -> Option<String> {
    let dir = bin.parent().filter(|d| !d.as_os_str().is_empty())?;
    if dir_on_path(dir, path_var) {
        None
    } else {
        Some(format!("새 터미널에서 바로 쓰려면 {}가 PATH에 포함되어야 합니다", dir.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use teamproxy_testkit::{wait_until, wait_until_blocking, HANG_GUARD, NEVER_HAPPENS};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // ── helpers ──────────────────────────────────────────────────────────

    fn spec(pool: PoolKind) -> &'static ExternalCliSpec {
        external_cli_for_pool(pool).expect("spec")
    }

    fn posix() -> bool {
        teamproxy_platform::current_os_installer_kind() == InstallerKind::PosixShell
    }

    /// A context that reads nothing from the process: no env, the given candidates, the given PATH.
    fn ctx(env: &[(&str, &Path)], candidates: Vec<PathBuf>, path_var: Option<&Path>) -> DetectContext {
        DetectContext {
            env: Some(env.iter().map(|(k, v)| (k.to_string(), v.as_os_str().to_os_string())).collect()),
            candidates: Some(candidates),
            path_var: Some(path_var.map(|p| p.as_os_str().to_os_string()).unwrap_or_default()),
            cursor_versions_dir: Some(PathBuf::from("/nonexistent-cursor-versions")),
        }
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"bin").unwrap();
    }

    /// Write an executable POSIX script (only called when [`posix`]). `install` writes the file in
    /// its own process, so this process never holds a write fd to it: a child another test thread
    /// forks meanwhile cannot inherit one and make running the script fail with `ETXTBSY`.
    fn write_exec(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let src = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(src.path(), body).unwrap();
        let st = std::process::Command::new("install").arg("-m").arg("755").arg(src.path()).arg(path).status().unwrap();
        assert!(st.success());
    }

    struct MockServer {
        addr: SocketAddr,
        hits: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl MockServer {
        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// Loopback HTTP/1.1 server: `route(path, port)` returns the raw response bytes; the
    /// connection is closed after each response.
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
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        r.extend_from_slice(body);
        r
    }

    /// 200 with no `Content-Length` (body ends at connection close).
    fn http_ok_unsized(body: &[u8]) -> Vec<u8> {
        let mut r = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n".to_vec();
        r.extend_from_slice(body);
        r
    }

    fn http_redirect(location: &str) -> Vec<u8> {
        format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .into_bytes()
    }

    fn http_status(code: u16) -> Vec<u8> {
        format!("HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
    }

    async fn loopback_download(url: &str) -> Result<String> {
        download_installer_script_inner(url, &[], true).await
    }

    // ── catalog ──────────────────────────────────────────────────────────

    #[test]
    fn catalog_has_the_five_pool_clis_and_gateway_has_none() {
        assert!(external_cli_for_pool(PoolKind::Gateway).is_none());
        let pools = [PoolKind::Anthropic, PoolKind::Codex, PoolKind::Agy, PoolKind::Grok, PoolKind::Cursor];
        assert_eq!(ALL_EXTERNAL_CLIS.len(), 5);
        for (i, pool) in pools.iter().enumerate() {
            assert_eq!(ALL_EXTERNAL_CLIS[i].pool, *pool, "catalog order");
            assert_eq!(spec(*pool).pool, *pool);
        }
        assert!(default_bin_candidates(PoolKind::Gateway).is_empty());
    }

    #[test]
    fn catalog_matches_the_order_sheet() {
        // (pool, id, display, binaries, env, unix url, windows url, hosts, required)
        type Row = (
            PoolKind,
            &'static str,
            &'static str,
            &'static [&'static str],
            &'static str,
            &'static str,
            &'static str,
            &'static [&'static str],
            bool,
        );
        let rows: [Row; 5] = [
            (
                PoolKind::Anthropic,
                "claude",
                "Claude Code CLI",
                &["claude"],
                "TEAMCLAUDE_CLAUDE_BIN",
                "https://claude.ai/install.sh",
                "https://claude.ai/install.ps1",
                &["claude.ai", "downloads.claude.ai"],
                false,
            ),
            (
                PoolKind::Codex,
                "codex",
                "OpenAI Codex CLI",
                &["codex"],
                "TEAMCODEX_CODEX_BIN",
                "https://chatgpt.com/codex/install.sh",
                "https://chatgpt.com/codex/install.ps1",
                &["chatgpt.com", "releases.openai.com"],
                false,
            ),
            (
                PoolKind::Agy,
                "agy",
                "Antigravity (agy) CLI",
                &["agy"],
                "TEAMAGY_AGY_BIN",
                "https://antigravity.google/cli/install.sh",
                "https://antigravity.google/cli/install.ps1",
                &["antigravity.google", "storage.googleapis.com", "dl.google.com"],
                true,
            ),
            (
                PoolKind::Grok,
                "grok",
                "xAI Grok CLI",
                &["grok"],
                "TEAMGROK_GROK_BIN",
                "https://x.ai/cli/install.sh",
                "https://x.ai/cli/install.ps1",
                &["x.ai", "downloads.x.ai", "releases.x.ai"],
                false,
            ),
            (
                PoolKind::Cursor,
                "cursor-agent",
                "Cursor CLI",
                &["cursor-agent", "agent"],
                "TEAMBUILD_CURSOR_BIN",
                "https://cursor.com/install",
                "https://cursor.com/install.ps1",
                &["cursor.com", "downloads.cursor.com", "cursor.sh"],
                false,
            ),
        ];
        for (pool, id, display, bins, env, unix, win, hosts, required) in rows {
            let s = spec(pool);
            assert_eq!(s.id, id);
            assert_eq!(s.display_name, display);
            assert_eq!(s.binary_names, bins);
            assert_eq!(s.env_override, env);
            assert_eq!(s.unix_installer_url, unix);
            assert_eq!(s.windows_installer_url, win);
            assert_eq!(s.allowed_hosts, hosts);
            assert_eq!(s.required_for_login(), required, "{id}");
            assert_eq!(s.installer_url_for(InstallerKind::PosixShell), unix);
            assert_eq!(s.installer_url_for(InstallerKind::PowerShell), win);
            assert_eq!(s.manual_install_command_for(InstallerKind::PosixShell), format!("curl -fsSL {unix} | bash"));
            assert_eq!(s.manual_install_command_for(InstallerKind::PowerShell), format!("irm {win} | iex"));
        }
        assert_eq!(spec(PoolKind::Cursor).legacy_env_overrides, &["TEAMCURSOR_CURSOR_BIN"]);
        assert_eq!(spec(PoolKind::Cursor).install_cli_command(), "teamproxy cli install cursor");
    }

    // ── URL validation ───────────────────────────────────────────────────

    #[test]
    fn all_ten_official_installer_urls_pass_production_validation() {
        let mut n = 0;
        for s in &ALL_EXTERNAL_CLIS {
            for url in [s.unix_installer_url, s.windows_installer_url] {
                let parsed = validate_installer_url(url, s.allowed_hosts, false)
                    .unwrap_or_else(|e| panic!("{url}: {e}"));
                assert_eq!(parsed.as_str(), url);
                n += 1;
            }
        }
        assert_eq!(n, 10);
    }

    #[test]
    fn validation_refuses_downgrade_spoofing_userinfo_ports_and_ips() {
        let hosts = spec(PoolKind::Anthropic).allowed_hosts;
        let cases: [(&str, InstallerUrlError); 11] = [
            ("http://claude.ai/install.sh", InstallerUrlError::NotHttps),
            ("ftp://claude.ai/install.sh", InstallerUrlError::NotHttps),
            ("https://evilclaude.ai/install.sh", InstallerUrlError::HostNotAllowed("evilclaude.ai".into())),
            ("https://claude.ai.evil.com/install.sh", InstallerUrlError::HostNotAllowed("claude.ai.evil.com".into())),
            ("https://claude.ai./install.sh", InstallerUrlError::HostNotAllowed("claude.ai.".into())),
            ("https://claude.ai@evil.com/install.sh", InstallerUrlError::UserInfo),
            ("https://user:pw@claude.ai/x", InstallerUrlError::UserInfo),
            ("https://claude.ai:8443/install.sh", InstallerUrlError::BadPort),
            ("https://93.184.216.34/install.sh", InstallerUrlError::HostNotAllowed("93.184.216.34".into())),
            ("https://[2606:4700::1]/install.sh", InstallerUrlError::HostNotAllowed("[2606:4700::1]".into())),
            ("not a url", InstallerUrlError::Unparseable),
        ];
        for (url, want) in cases {
            assert_eq!(validate_installer_url(url, hosts, false).unwrap_err(), want, "{url}");
        }
        // An IP literal stays refused even when someone lists it as a host.
        assert!(validate_installer_url("https://1.2.3.4/x", &["1.2.3.4"], false).is_err());
    }

    #[test]
    fn validation_accepts_explicit_443_and_any_host_case() {
        let hosts = spec(PoolKind::Anthropic).allowed_hosts;
        assert!(validate_installer_url("https://claude.ai:443/install.sh", hosts, false).is_ok());
        assert!(validate_installer_url("https://CLAUDE.AI/install.sh", hosts, false).is_ok());
        assert!(validate_installer_url("https://downloads.claude.ai/x/y", hosts, false).is_ok());
        assert!(validate_installer_url("https://claude.ai/install.sh", &["CLAUDE.ai"], false).is_ok());
    }

    #[test]
    fn loopback_http_is_only_a_test_seam() {
        for url in ["http://127.0.0.1:8080/x", "http://localhost:1/x", "http://[::1]:9/x", "https://127.0.0.1:4443/x"] {
            assert!(validate_installer_url(url, &[], false).is_err(), "production must refuse {url}");
            assert!(validate_installer_url(url, &[], true).is_ok(), "test seam must accept {url}");
        }
        // The seam is loopback only, and never lifts the userinfo ban.
        assert_eq!(validate_installer_url("http://10.0.0.1/x", &[], true).unwrap_err(), InstallerUrlError::NotHttps);
        assert_eq!(
            validate_installer_url("http://evil.example/x", &[], true).unwrap_err(),
            InstallerUrlError::NotHttps
        );
        assert_eq!(validate_installer_url("http://u:p@127.0.0.1/x", &[], true).unwrap_err(), InstallerUrlError::UserInfo);
    }

    // ── download (loopback mock server) ──────────────────────────────────

    #[tokio::test]
    async fn download_returns_the_script_from_a_loopback_server() {
        let server = mock_server(|path, _| match path {
            "/install.sh" => http_ok(b"#!/bin/sh\necho hi\n"),
            _ => http_status(404),
        })
        .await;
        let body = loopback_download(&server.url("/install.sh")).await.unwrap();
        assert_eq!(body, "#!/bin/sh\necho hi\n");
        // Allowed loopback redirect hops are followed.
        let server2 = mock_server(|path, port| match path {
            "/a" => http_redirect(&format!("http://127.0.0.1:{port}/b")),
            "/b" => http_ok(b"echo b\n"),
            _ => http_status(404),
        })
        .await;
        assert_eq!(loopback_download(&server2.url("/a")).await.unwrap(), "echo b\n");
        assert_eq!(*server2.hits.lock().unwrap(), vec!["/a".to_string(), "/b".to_string()]);
    }

    #[tokio::test]
    async fn download_refuses_a_redirect_to_a_disallowed_host_before_connecting() {
        let server = mock_server(|_, _| http_redirect("https://evil.example/x")).await;
        let err = loopback_download(&server.url("/install.sh")).await.unwrap_err().to_string();
        assert!(err.contains("리다이렉트 주소가 거부되었습니다"), "{err}");
        assert!(err.contains("evil.example"), "{err}");
        // An https→http downgrade hop is refused the same way.
        let server2 = mock_server(|_, _| http_redirect("http://claude.ai/install.sh")).await;
        let err = loopback_download(&server2.url("/x")).await.unwrap_err().to_string();
        assert!(err.contains("https만 허용"), "{err}");
    }

    #[tokio::test]
    async fn download_refuses_more_than_the_redirect_limit() {
        let server = mock_server(|path, port| {
            let n: usize = path.trim_start_matches("/r").parse().unwrap_or(0);
            http_redirect(&format!("http://127.0.0.1:{port}/r{}", n + 1))
        })
        .await;
        let err = loopback_download(&server.url("/r0")).await.unwrap_err().to_string();
        assert!(err.contains("리다이렉트가 너무 많습니다"), "{err}");
        assert_eq!(server.hits.lock().unwrap().len(), MAX_INSTALLER_REDIRECTS + 1);
    }

    #[tokio::test]
    async fn download_refuses_scripts_over_two_mib() {
        // Declared too big: refused from the header alone.
        let server = mock_server(|_, _| {
            let mut r = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_INSTALLER_SCRIPT_BYTES + 1
            )
            .into_bytes();
            r.extend_from_slice(b"echo partial\n");
            r
        })
        .await;
        let err = loopback_download(&server.url("/big")).await.unwrap_err().to_string();
        assert!(err.contains("너무 큽니다"), "{err}");
        // No length: refused while streaming.
        let server2 = mock_server(|_, _| http_ok_unsized(&vec![b'a'; MAX_INSTALLER_SCRIPT_BYTES + 1])).await;
        let err = loopback_download(&server2.url("/big")).await.unwrap_err().to_string();
        assert!(err.contains("너무 큽니다"), "{err}");
        // Exactly at the cap is fine.
        let server3 = mock_server(|_, _| http_ok_unsized(&vec![b'a'; MAX_INSTALLER_SCRIPT_BYTES])).await;
        assert_eq!(loopback_download(&server3.url("/ok")).await.unwrap().len(), MAX_INSTALLER_SCRIPT_BYTES);
    }

    #[tokio::test]
    async fn download_refuses_empty_nul_non_utf8_and_error_statuses() {
        let server = mock_server(|path, _| match path {
            "/empty" => http_ok(b""),
            "/blank" => http_ok(b" \n\t\n"),
            "/nul" => http_ok(b"echo a\0b\n"),
            "/latin1" => http_ok(b"echo \xff\xfe\n"),
            _ => http_status(404),
        })
        .await;
        for (path, want) in [
            ("/empty", "비어 있습니다"),
            ("/blank", "비어 있습니다"),
            ("/nul", "NUL"),
            ("/latin1", "UTF-8"),
            ("/missing", "HTTP 404"),
        ] {
            let err = loopback_download(&server.url(path)).await.unwrap_err().to_string();
            assert!(err.contains(want), "{path}: {err}");
        }
    }

    #[tokio::test]
    async fn production_download_refuses_loopback_and_unlisted_hosts_without_connecting() {
        let server = mock_server(|_, _| http_ok(b"echo hi\n")).await;
        let err = download_installer_script(&server.url("/install.sh"), &["127.0.0.1", "localhost"])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("https만 허용"), "{err}");
        let err = download_installer_script("https://evil.example/install.sh", spec(PoolKind::Anthropic).allowed_hosts)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("허용되지 않은 설치 호스트"), "{err}");
        assert!(server.hits.lock().unwrap().is_empty());
    }

    // ── detection ────────────────────────────────────────────────────────

    #[test]
    fn detect_prefers_env_override_then_candidate_then_path() {
        let dir = tempfile::tempdir().unwrap();
        let over = dir.path().join("override").join("claude");
        let cand = dir.path().join("cand").join("claude");
        touch(&over);
        touch(&cand);
        let s = spec(PoolKind::Anthropic);

        let st = detect_external_cli_in(s, &ctx(&[("TEAMCLAUDE_CLAUDE_BIN", &over)], vec![cand.clone()], None), false);
        assert!(st.installed);
        assert_eq!(st.source, CliDetectSource::EnvOverride);
        assert_eq!(st.bin_path.as_deref(), Some(over.as_path()));
        assert_eq!(st.version, None);
        assert_eq!((st.pool, st.id), ("claude", "claude"));
        assert_eq!(st.installer_url, s.installer_url());
        assert_eq!(st.manual_install_command, s.manual_install_command());
        assert!(!st.required_for_login);

        // A blank override is ignored; the first *existing* candidate wins.
        let missing = dir.path().join("nope").join("claude");
        let blank = PathBuf::from("   ");
        let st = detect_external_cli_in(
            s,
            &ctx(&[("TEAMCLAUDE_CLAUDE_BIN", &blank)], vec![missing.clone(), cand.clone()], None),
            false,
        );
        assert!(st.installed);
        assert_eq!(st.source, CliDetectSource::DefaultLocation);
        assert_eq!(st.bin_path.as_deref(), Some(cand.as_path()));
        assert!(!st.path_in_env, "candidate dir is not on the (empty) PATH");

        let st = detect_external_cli_in(s, &ctx(&[], vec![cand.clone()], Some(cand.parent().unwrap())), false);
        assert!(st.path_in_env, "candidate dir listed on PATH");

        let st = detect_external_cli_in(s, &ctx(&[], vec![missing], None), false);
        assert!(!st.installed);
        assert_eq!(st.source, CliDetectSource::NotFound);
        assert_eq!(st.bin_path, None);
        assert!(!st.path_in_env);
    }

    #[test]
    fn an_override_naming_a_missing_file_is_reported_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone").join("agy");
        let cand = dir.path().join("cand").join("agy");
        touch(&cand);
        let s = spec(PoolKind::Agy);
        let c = ctx(&[("TEAMAGY_AGY_BIN", &missing)], vec![cand], None);
        let st = detect_external_cli_in(s, &c, true);
        assert!(!st.installed);
        assert_eq!(st.source, CliDetectSource::EnvOverride);
        assert_eq!(st.bin_path.as_deref(), Some(missing.as_path()));
        assert_eq!(st.version, None);
        assert!(st.required_for_login);
        // The launch path is the override too (it does not fall through to the candidate).
        assert_eq!(locate_external_cli(s, &c).path, missing);
    }

    #[test]
    fn bare_name_env_override_resolves_on_path() {
        if !posix() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path_dir = dir.path().join("bin");
        let custom = path_dir.join("custom-claude");
        write_exec(&custom, "#!/bin/sh\necho 'custom-claude 3.0.0'\n");
        let s = spec(PoolKind::Anthropic);

        // Bare name on PATH resolves as EnvOverride + installed = true.
        let c = ctx(&[("TEAMCLAUDE_CLAUDE_BIN", Path::new("custom-claude"))], vec![], Some(&path_dir));
        let st = detect_external_cli_in(s, &c, true);
        assert!(st.installed, "bare-name override on PATH must be detected as installed");
        assert_eq!(st.source, CliDetectSource::EnvOverride);
        assert_eq!(st.bin_path.as_deref(), Some(custom.as_path()));
        assert_eq!(st.version.as_deref(), Some("custom-claude 3.0.0"));
        assert!(st.path_in_env);
        assert_eq!(locate_external_cli(s, &c).path, custom);

        // Bare name missing from PATH stays EnvOverride + installed = false (no fallback to defaults).
        let cand = dir.path().join("default").join("claude");
        touch(&cand);
        let c_missing = ctx(&[("TEAMCLAUDE_CLAUDE_BIN", Path::new("nonexistent-claude"))], vec![cand], Some(&path_dir));
        let st_missing = detect_external_cli_in(s, &c_missing, false);
        assert!(!st_missing.installed);
        assert_eq!(st_missing.source, CliDetectSource::EnvOverride);
        assert_eq!(st_missing.bin_path, Some(PathBuf::from("nonexistent-claude")));
    }

    #[test]
    fn cursor_honours_the_legacy_env_and_both_binary_names() {
        let dir = tempfile::tempdir().unwrap();
        let s = spec(PoolKind::Cursor);
        let new_bin = dir.path().join("new").join("cursor-agent");
        let old_bin = dir.path().join("old").join("cursor-agent");
        touch(&new_bin);
        touch(&old_bin);
        let both = ctx(&[("TEAMCURSOR_CURSOR_BIN", &old_bin), ("TEAMBUILD_CURSOR_BIN", &new_bin)], vec![], None);
        assert_eq!(locate_external_cli(s, &both).path, new_bin, "the current name wins over the legacy one");
        // The "check <VAR>" hint names the variable that actually decided the path.
        assert_eq!(env_override_in(s, &both).map(|(n, _)| n), Some("TEAMBUILD_CURSOR_BIN"));
        let legacy = ctx(&[("TEAMCURSOR_CURSOR_BIN", &old_bin)], vec![], None);
        assert_eq!(env_override_in(s, &legacy).map(|(n, _)| n), Some("TEAMCURSOR_CURSOR_BIN"));
        let blank = ctx(&[("TEAMBUILD_CURSOR_BIN", Path::new("  "))], vec![], None);
        assert_eq!(env_override_in(s, &blank), None, "a blank override is no override");
        let st = detect_external_cli_in(s, &legacy, false);
        assert_eq!((st.source, st.bin_path.as_deref()), (CliDetectSource::EnvOverride, Some(old_bin.as_path())));

        let st = detect_external_cli_in(s, &ctx(&[], vec![], None), false);
        assert_eq!(st.source, CliDetectSource::NotFound);
        assert_eq!(locate_external_cli(s, &ctx(&[], vec![], None)).path, PathBuf::from("cursor-agent"));

        if !posix() {
            return;
        }
        // On PATH only the second name (`agent`) exists.
        let path_dir = dir.path().join("pathdir");
        write_exec(&path_dir.join("agent"), "#!/bin/sh\necho agent\n");
        let st = detect_external_cli_in(s, &ctx(&[], vec![], Some(&path_dir)), false);
        assert!(st.installed);
        assert_eq!(st.source, CliDetectSource::Path);
        assert_eq!(st.bin_path, Some(path_dir.join("agent")));
        assert!(st.path_in_env);
    }

    fn symlink(target: &Path, link: &Path) {
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        assert!(std::process::Command::new("ln").arg("-s").arg(target).arg(link).status().unwrap().success());
    }

    #[test]
    fn cursor_passes_over_the_unified_build_wherever_its_links_lead() {
        if !posix() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let s = spec(PoolKind::Cursor);
        // As installed: ~/.local/bin/{cursor-agent,agent} → ~/.grok/bin/agent-host → a versioned download.
        let download = home.join(".grok/downloads/grok-2.0.25-linux-x86_64");
        write_exec(&download, "#!/bin/sh\necho grok\n");
        symlink(Path::new("../downloads/grok-2.0.25-linux-x86_64"), &home.join(".grok/bin/agent-host"));
        let bin = home.join(".local/bin");
        let names = [bin.join("cursor-agent"), bin.join("agent")];
        for name in &names {
            symlink(&home.join(".grok/bin/agent-host"), name);
        }
        let versions = home.join("versions");
        let with = |path_var: Option<&Path>| DetectContext {
            cursor_versions_dir: Some(versions.clone()),
            ..ctx(&[], names.to_vec(), path_var)
        };

        // Nothing else: refused, told apart from "not installed", and no path to launch.
        let refused = resolve_external_cli_bin_in(s, &with(Some(&bin))).unwrap_err();
        assert_eq!(refused.path, names[0]);
        let text = refused.to_string();
        assert!(text.contains("통합판") && text.contains("TEAMBUILD_CURSOR_BIN"), "{text}");
        assert!(text.contains(&s.install_cli_command()), "{text}");
        let st = detect_external_cli_in(s, &with(None), true);
        assert_eq!((st.installed, st.source, st.version.clone()), (false, CliDetectSource::UnifiedOnly, None));
        assert_eq!(st.unified_only(), Some(refused));
        assert_eq!(serde_json::to_value(st.source).unwrap(), "unifiedOnly");

        // The newest standalone build, by date and not by text order of anything else in there.
        for build in ["2025.12.31-fffffff", "2026.11.22-aaaaaaa", "2026.12.04-1111111"] {
            write_exec(&versions.join(build).join("cursor-agent"), "#!/bin/sh\n");
        }
        for not_a_build in ["2026.12.15-99da7c2.previous", ".tmp-2026.12.16-99da7c2-abc", "latest"] {
            write_exec(&versions.join(not_a_build).join("cursor-agent"), "#!/bin/sh\n");
        }
        touch(&versions.join("2026.12.20-ccccccc").join("cursor-agent")); // not executable
        std::fs::create_dir_all(versions.join("2026.12.21-ddddddd")).unwrap();
        symlink(&home.join(".grok/bin/agent-host"), &versions.join("2026.12.22-eeeeeee").join("cursor-agent"));
        let newest = versions.join("2026.12.04-1111111").join("cursor-agent");
        assert_eq!(resolve_external_cli_bin_in(s, &with(None)), Ok(newest));

        // A real Cursor CLI further down `PATH` still comes first.
        let later = home.join("usr/bin");
        write_exec(&later.join("cursor-agent"), "#!/bin/sh\n");
        let both = std::env::join_paths([&bin, &later]).unwrap();
        assert_eq!(resolve_external_cli_bin_in(s, &with(Some(Path::new(&both)))), Ok(later.join("cursor-agent")));

        // An explicit override is the user's word, whatever it names.
        let forced = DetectContext {
            env: Some(vec![("TEAMBUILD_CURSOR_BIN".into(), names[0].clone().into_os_string())]),
            ..with(None)
        };
        assert_eq!(resolve_external_cli_bin_in(s, &forced), Ok(names[0].clone()));
    }

    #[test]
    fn a_link_to_a_standalone_cursor_build_is_used_as_is() {
        if !posix() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let versions = home.join("versions");
        for build in ["2026.11.22-aaaaaaa", "2026.12.04-1111111"] {
            write_exec(&versions.join(build).join("cursor-agent"), "#!/bin/sh\n");
        }
        let link = home.join(".local/bin/cursor-agent");
        symlink(&versions.join("2026.11.22-aaaaaaa").join("cursor-agent"), &link);
        let c = DetectContext { cursor_versions_dir: Some(versions), ..ctx(&[], vec![link.clone()], None) };
        assert_eq!(resolve_external_cli_bin_in(spec(PoolKind::Cursor), &c), Ok(link));
    }

    #[test]
    fn the_grok_clis_own_agent_name_is_not_a_cursor_cli() {
        if !posix() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let grok_bin = home.join(".grok/bin");
        write_exec(&grok_bin.join("grok"), "#!/bin/sh\n");
        symlink(Path::new("grok"), &grok_bin.join("agent"));
        let agent = home.join(".local/bin/agent");
        symlink(&grok_bin.join("agent"), &agent);
        // No sign that Cursor's own name was taken: Cursor is simply not installed.
        let st = detect_external_cli_in(spec(PoolKind::Cursor), &ctx(&[], vec![agent], Some(&grok_bin)), false);
        assert_eq!((st.installed, st.source, st.bin_path), (false, CliDetectSource::NotFound, None));
        // The Grok pool's own lookup is untouched.
        let st = detect_external_cli_in(spec(PoolKind::Grok), &ctx(&[], vec![grok_bin.join("grok")], None), false);
        assert_eq!((st.installed, st.bin_path), (true, Some(grok_bin.join("grok"))));
    }

    #[test]
    fn a_windows_launcher_switched_to_the_unified_build_is_recognized() {
        let dir = tempfile::tempdir().unwrap();
        let switched = dir.path().join("cursor-agent.cmd");
        std::fs::write(&switched, "@echo off\r\nrem cursor-agent-host-switch\r\n").unwrap();
        assert_eq!(grok_program_behind(&switched), Some(GrokProgram::Unified));
        let own = dir.path().join("agent.cmd");
        std::fs::write(&own, "@echo off\r\nnode.exe index.js %*\r\n").unwrap();
        assert_eq!(grok_program_behind(&own), None);
        assert_eq!(grok_program_behind(Path::new("agent-host.exe")), Some(GrokProgram::Unified));
    }

    #[test]
    fn cursor_build_folders_are_a_date_and_a_hash() {
        assert_eq!(cursor_build_date("2026.12.04-1111111"), Some((2026, 12, 4)));
        assert_eq!(cursor_build_date("2026.12.15-99da7c2"), Some((2026, 12, 15)));
        for other in ["2026.12.04", "2026.12.04-", "2026.13.04-abc", "2026.12.00-abc", "26.12.04-abc", "2026.12.4-abc",
            "2026.12-abc", "2026.12.04.1-abc", "2026.12.04-abc.previous", ".tmp-2026.12.04-abc", "+026.12.04-abc", "latest"]
        {
            assert_eq!(cursor_build_date(other), None, "{other}");
        }
    }

    #[test]
    fn detect_finds_a_binary_on_path_and_probes_its_version() {
        if !posix() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path_dir = dir.path().join("bin");
        write_exec(&path_dir.join("grok"), "#!/bin/sh\nprintf '\\033[1mgrok 1.2.3\\033[0m\\n'\n");
        let s = spec(PoolKind::Grok);
        let c = ctx(&[], vec![dir.path().join("none").join("grok")], Some(&path_dir));
        let st = detect_external_cli_in(s, &c, false);
        assert!(st.installed);
        assert_eq!(st.source, CliDetectSource::Path);
        assert!(st.path_in_env);
        assert_eq!(st.version, None, "fast detection never spawns");
        assert_eq!(probe_cli_version(&path_dir.join("grok"), HANG_GUARD).as_deref(), Some("grok 1.2.3"));
        assert_eq!(locate_external_cli(s, &c).path, path_dir.join("grok"));
    }

    // ── version probe ────────────────────────────────────────────────────

    #[test]
    fn extract_version_line_takes_the_first_meaningful_line() {
        assert_eq!(extract_version_line("\n  \n  2.1.0 (Claude Code)  \nmore"), Some("2.1.0 (Claude Code)".into()));
        assert_eq!(extract_version_line("\u{1b}[32mcodex-cli 0.9\u{1b}[0m\r\n"), Some("codex-cli 0.9".into()));
        assert_eq!(extract_version_line("\u{1b}]0;title\u{7}v1\tbeta"), Some("v1 beta".into()));
        assert_eq!(extract_version_line("\u{0}\u{8}\n\u{1b}[0m\n"), None);
        assert_eq!(extract_version_line(""), None);
        let long = "x".repeat(500);
        assert_eq!(extract_version_line(&long).unwrap().chars().count(), MAX_VERSION_LINE_CHARS);
        let wide = "가".repeat(500);
        assert_eq!(extract_version_line(&wide).unwrap().chars().count(), MAX_VERSION_LINE_CHARS);
    }

    #[test]
    fn probe_reads_stdout_falls_back_to_stderr_and_fails_on_error_or_timeout() {
        if !posix() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let err = dir.path().join("err");
        let fail = dir.path().join("fail");
        let slow = dir.path().join("slow");
        let secret = dir.path().join("secret");
        write_exec(&out, "#!/bin/sh\n[ \"$1\" = --version ] || exit 9\necho '0.42.0'\n");
        write_exec(&err, "#!/bin/sh\necho 'agy 3.0' >&2\n");
        write_exec(&fail, "#!/bin/sh\necho 'unknown flag' ; exit 2\n");
        write_exec(&slow, "#!/bin/sh\nexec sleep 30\n");
        write_exec(&secret, "#!/bin/sh\necho 'v1 token=sk-ant-oat01-SECRETSECRETSECRET'\n");
        assert_eq!(probe_cli_version(&out, HANG_GUARD).as_deref(), Some("0.42.0"));
        assert_eq!(probe_cli_version(&err, HANG_GUARD).as_deref(), Some("agy 3.0"));
        assert_eq!(probe_cli_version(&fail, HANG_GUARD), None);
        // `slow` never exits on its own: the probe's deadline fires, and killing the child (not
        // waiting out its 30 s sleep) is what lets it return.
        let started = std::time::Instant::now();
        assert_eq!(probe_cli_version(&slow, NEVER_HAPPENS), None);
        assert!(started.elapsed() < Duration::from_secs(30), "timeout kills the probe");
        let v = probe_cli_version(&secret, HANG_GUARD).unwrap();
        assert!(!v.contains("SECRET"), "{v}");
        assert_eq!(probe_cli_version(&dir.path().join("missing"), HANG_GUARD), None);
    }

    #[test]
    fn probe_cli_version_timeout_kills_grandchild_holding_pipe() {
        if !posix() {
            return;
        }
        struct CleanPid(u32);
        impl Drop for CleanPid {
            fn drop(&mut self) {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &self.0.to_string()])
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let tmp_pid_file = dir.path().join("grandchild.pid.tmp");
        let wrapper = dir.path().join("slow-wrapper");
        write_exec(
            &wrapper,
            &format!(
                "#!/bin/sh\nsleep 120 &\necho $! > '{}'\nmv '{}' '{}'\nwait\n",
                tmp_pid_file.display(),
                tmp_pid_file.display(),
                pid_file.display()
            ),
        );
        // On a busy machine the deadline may fire before the wrapper has started its child: again.
        wait_until_blocking("a probe that outlives the wrapper's start", || {
            assert_eq!(probe_cli_version(&wrapper, NEVER_HAPPENS), None);
            pid_file.exists()
        });
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("wrapper wrote grandchild pid")
            .trim()
            .parse()
            .expect("numeric grandchild pid");
        let _cleanup = CleanPid(pid);
        wait_until_blocking("grandchild process to exit after probe_cli_version timeout", || {
            !teamproxy_platform::is_process_alive(pid)
        });
    }

    // ── PATH hint ────────────────────────────────────────────────────────

    #[test]
    fn path_hint_only_when_the_dir_is_off_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        let bin = bin_dir.join("claude");
        let other = dir.path().join("other");
        let on = std::env::join_paths([other.clone(), bin_dir.clone()]).unwrap();
        assert_eq!(path_hint_for(&bin, Some(&on)), None);
        let with_slash = std::env::join_paths([PathBuf::from(format!("{}/", bin_dir.display()))]).unwrap();
        assert_eq!(path_hint_for(&bin, Some(&with_slash)), None, "trailing separator is the same dir");
        let off = std::env::join_paths([other]).unwrap();
        let hint = path_hint_for(&bin, Some(&off)).unwrap();
        assert_eq!(hint, format!("새 터미널에서 바로 쓰려면 {}가 PATH에 포함되어야 합니다", bin_dir.display()));
        assert_eq!(path_hint_for(Path::new("claude"), Some(&off)), None, "bare name has no dir");
    }

    // ── install orchestrator ─────────────────────────────────────────────

    #[tokio::test]
    async fn installing_the_gateway_pool_is_refused_before_anything_runs() {
        let err = install_external_cli_with(
            PoolKind::Gateway,
            InstallOptions::default(),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "별도 외부 CLI가 필요 없는 풀입니다");
    }

    #[tokio::test]
    async fn install_refuses_a_redirect_off_the_allow_list_without_running_anything() {
        let tmp = tempfile::tempdir().unwrap();
        let server = mock_server(|_, _| http_redirect("https://evil.example/install.sh")).await;
        let mut opts = e2e_options(&server.url("/install.sh"), tmp.path());
        opts.timeout = HANG_GUARD;
        let err = install_external_cli_with(PoolKind::Anthropic, opts, Arc::new(AtomicBool::new(false)), |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("리다이렉트 주소가 거부되었습니다"), "{err}");
        assert!(!tmp.path().join("home").join(".local").join("bin").join("claude").exists());
    }

    #[test]
    fn auto_install_covers_only_missing_claude_codex_and_agy() {
        assert_eq!(AUTO_INSTALL_POOLS, [PoolKind::Anthropic, PoolKind::Codex, PoolKind::Agy]);
        for pool in AUTO_INSTALL_POOLS {
            assert!(wants_auto_install(pool, false), "{pool:?}");
            // Installed, or an env override names a path: keep it.
            assert!(!wants_auto_install(pool, true), "{pool:?}");
        }
        for pool in [PoolKind::Grok, PoolKind::Cursor, PoolKind::Gateway] {
            assert!(!wants_auto_install(pool, false), "{pool:?}");
        }
    }

    #[tokio::test]
    async fn a_second_install_of_the_same_cli_is_refused_while_the_first_holds_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        // Nothing listens on a closed port: the refusal must come before any download.
        let url = format!("http://127.0.0.1:{}/install.sh", teamproxy_testkit::closed_port());
        let opts = e2e_options(&url, tmp.path());
        let held = lock_cli_install(&opts.run.temp_parent, external_cli_for_pool(PoolKind::Anthropic).unwrap()).unwrap();
        let err = install_external_cli_with(PoolKind::Anthropic, opts.clone(), Arc::new(AtomicBool::new(false)), |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("이미 다른 창이나 터미널에서 진행 중"), "{err}");
        // Another CLI is not blocked by it.
        let other = lock_cli_install(&opts.run.temp_parent, external_cli_for_pool(PoolKind::Codex).unwrap());
        assert!(other.is_ok());
        drop(held);
        assert!(lock_cli_install(&opts.run.temp_parent, external_cli_for_pool(PoolKind::Anthropic).unwrap()).is_ok());
        assert!(scratch_is_empty(tmp.path()), "the lock lives beside the scratch dir, not in it");
    }

    /// Options pointing the install at a loopback script, a temp `HOME`, a temp scratch parent and a
    /// detection that only looks at `<HOME>/.local/bin/claude` (empty PATH, no env).
    fn e2e_options(url: &str, tmp: &Path) -> InstallOptions {
        let home = tmp.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut run = teamproxy_platform::InstallerRunOptions::new(Duration::from_secs(60));
        run.temp_parent = tmp.join("scratch");
        run.extra_env = vec![(OsString::from("HOME"), home.clone().into_os_string())];
        InstallOptions {
            source: InstallerSource::Custom { url: url.to_string(), allowed_hosts: Vec::new(), allow_loopback_http: true },
            timeout: Duration::from_secs(60),
            detect: DetectContext {
                env: Some(Vec::new()),
                candidates: Some(vec![home.join(".local").join("bin").join("claude")]),
                path_var: Some(OsString::new()),
                cursor_versions_dir: None,
            },
            run,
        }
    }

    fn scratch_is_empty(tmp: &Path) -> bool {
        match std::fs::read_dir(tmp.join("scratch")) {
            Ok(mut entries) => entries.next().is_none(),
            Err(_) => true,
        }
    }

    const FAKE_CLAUDE_INSTALLER: &str = r#"#!/bin/sh
set -e
mkdir -p "$HOME/.local/bin"
cat > "$HOME/.local/bin/claude" <<'EOF'
#!/bin/sh
echo "9.9.9 (Claude Code)"
EOF
chmod 755 "$HOME/.local/bin/claude"
echo "Installing Claude Code into $HOME/.local/bin"
echo "debug access_token=sk-ant-oat01-SECRETSECRETSECRET"
exit 0
"#;

    #[tokio::test]
    async fn e2e_install_downloads_runs_redacts_cleans_up_and_redetects() {
        if !posix() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let server = mock_server(|path, _| match path {
            "/install.sh" => http_ok(FAKE_CLAUDE_INSTALLER.as_bytes()),
            _ => http_status(404),
        })
        .await;
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        let outcome = install_external_cli_with(
            PoolKind::Anthropic,
            e2e_options(&server.url("/install.sh"), tmp.path()),
            Arc::new(AtomicBool::new(false)),
            move |line| sink.lock().unwrap().push(line.to_string()),
        )
        .await
        .unwrap();

        let bin = tmp.path().join("home").join(".local").join("bin").join("claude");
        assert!(outcome.ok, "{:?} logs={:?}", outcome.error, outcome.logs);
        assert_eq!(outcome.spec.id, "claude");
        assert_eq!(outcome.exit_code, Some(0));
        assert!(!outcome.cancelled && !outcome.timed_out);
        assert_eq!(outcome.error, None);
        assert!(outcome.status.installed);
        assert_eq!(outcome.status.source, CliDetectSource::DefaultLocation);
        assert_eq!(outcome.status.bin_path.as_deref(), Some(bin.as_path()));
        assert_eq!(outcome.status.version.as_deref(), Some("9.9.9 (Claude Code)"));
        assert_eq!(
            outcome.path_hint,
            Some(format!("새 터미널에서 바로 쓰려면 {}가 PATH에 포함되어야 합니다", bin.parent().unwrap().display()))
        );

        let seen = seen.lock().unwrap().clone();
        for lines in [&seen, &outcome.logs] {
            assert!(lines.iter().any(|l| l.starts_with("Installing Claude Code")), "{lines:?}");
            assert!(lines.iter().any(|l| l.contains("[redacted]")), "{lines:?}");
            assert!(lines.iter().all(|l| !l.contains("SECRETSECRET") && !l.contains("sk-ant-")), "{lines:?}");
        }
        assert_eq!(seen, outcome.logs);
        assert!(scratch_is_empty(tmp.path()), "the scratch script dir is removed");
    }

    #[tokio::test]
    async fn e2e_failing_installer_reports_the_exit_code_and_a_manual_fallback() {
        if !posix() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let server = mock_server(|_, _| http_ok(b"#!/bin/sh\necho 'downloading failed' >&2\nexit 3\n")).await;
        let outcome = install_external_cli_with(
            PoolKind::Anthropic,
            e2e_options(&server.url("/install.sh"), tmp.path()),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .await
        .unwrap();
        assert!(!outcome.ok);
        assert_eq!(outcome.exit_code, Some(3));
        assert!(!outcome.status.installed);
        assert_eq!(outcome.path_hint, None);
        let error = outcome.error.unwrap();
        assert!(error.contains("종료 코드 3"), "{error}");
        assert!(error.contains("curl -fsSL"), "{error}");
        assert!(outcome.logs.iter().any(|l| l.contains("downloading failed")), "{:?}", outcome.logs);
        assert!(scratch_is_empty(tmp.path()));

        // Exit 0 but nothing installed: not ok, says the binary is missing.
        let server2 = mock_server(|_, _| http_ok(b"#!/bin/sh\necho done\n")).await;
        let outcome = install_external_cli_with(
            PoolKind::Anthropic,
            e2e_options(&server2.url("/install.sh"), tmp.path()),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .await
        .unwrap();
        assert!(!outcome.ok);
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.error.unwrap().contains("실행 파일을 찾지 못했습니다"));
    }

    #[tokio::test]
    async fn e2e_missing_env_override_reports_masking_instead_of_install_failure() {
        if !posix() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let server = mock_server(|_, _| http_ok(FAKE_CLAUDE_INSTALLER.as_bytes())).await;
        let missing = tmp.path().join("missing-override").join("claude");
        let mut opts = e2e_options(&server.url("/install.sh"), tmp.path());
        opts.detect.env = Some(vec![(
            "TEAMCLAUDE_CLAUDE_BIN".to_string(),
            missing.as_os_str().to_os_string(),
        )]);
        let outcome = install_external_cli_with(
            PoolKind::Anthropic,
            opts,
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .await
        .unwrap();
        assert!(!outcome.ok);
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.status.source, CliDetectSource::EnvOverride);
        let err = outcome.error.unwrap();
        assert!(err.contains("TEAMCLAUDE_CLAUDE_BIN"), "error must name masking env var: {err}");
        assert!(err.contains(&missing.display().to_string()), "error must show missing override path: {err}");
        assert!(
            !err.contains("실행 파일을 찾지 못했습니다"),
            "must not blame installer when env override masks installed binary: {err}"
        );
    }

    #[tokio::test]
    async fn e2e_cancel_stops_the_installer_and_leaves_no_orphan_or_scratch_dir() {
        if !posix() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let script = "#!/bin/sh\nsleep 30 &\necho $! > \"$HOME/sleep.pid\"\necho started\nwait\necho never\n";
        let server = mock_server(move |_, _| http_ok(script.as_bytes())).await;
        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = cancel.clone();
        let started = std::time::Instant::now();
        let outcome = install_external_cli_with(
            PoolKind::Anthropic,
            e2e_options(&server.url("/install.sh"), tmp.path()),
            cancel,
            move |line| {
                if line.contains("started") {
                    trigger.store(true, Ordering::SeqCst);
                }
            },
        )
        .await
        .unwrap();
        // Bounded by the script's own `sleep 30`, which an uncancelled install would wait out.
        assert!(started.elapsed() < Duration::from_secs(30), "cancel returns promptly: {:?}", started.elapsed());
        assert!(outcome.cancelled);
        assert!(!outcome.ok);
        assert_eq!(outcome.error.as_deref(), Some("설치가 취소되었습니다"));
        assert!(!outcome.logs.iter().any(|l| l.contains("never")));
        assert!(scratch_is_empty(tmp.path()));

        // The backgrounded `sleep` was in the installer's process group and must be gone.
        let pid = std::fs::read_to_string(tmp.path().join("home").join("sleep.pid")).unwrap();
        let pid = pid.trim().to_string();
        wait_until_blocking(&format!("orphan sleep {pid} to be gone"), || {
            !std::process::Command::new("kill")
                .arg("-0")
                .arg(&pid)
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        });
    }

    /// An installer that only leaves a marker file — its presence means the installer ran.
    const MARKER_INSTALLER: &str = "#!/bin/sh\ntouch \"$HOME/installer-ran\"\necho ran\n";

    fn assert_cancelled_before_spawn(outcome: &CliInstallOutcome, tmp: &Path) {
        assert!(outcome.cancelled);
        assert!(!outcome.ok);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.exit_code, None);
        assert!(outcome.logs.is_empty(), "{:?}", outcome.logs);
        assert_eq!(outcome.error.as_deref(), Some("설치가 취소되었습니다"));
        assert!(!outcome.status.installed);
        assert!(!tmp.join("home").join("installer-ran").exists(), "the installer must never run");
        assert!(scratch_is_empty(tmp), "no scratch dir is created");
    }

    #[tokio::test]
    async fn an_install_cancelled_up_front_never_downloads_or_spawns() {
        let tmp = tempfile::tempdir().unwrap();
        let server = mock_server(|_, _| http_ok(MARKER_INSTALLER.as_bytes())).await;
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = lines.clone();
        let outcome = install_external_cli_with(
            PoolKind::Anthropic,
            e2e_options(&server.url("/install.sh"), tmp.path()),
            Arc::new(AtomicBool::new(true)),
            move |line| sink.lock().unwrap().push(line.to_string()),
        )
        .await
        .unwrap();
        assert_cancelled_before_spawn(&outcome, tmp.path());
        assert!(lines.lock().unwrap().is_empty());
        assert!(server.hits.lock().unwrap().is_empty(), "no download request is sent");
    }

    #[tokio::test]
    async fn cancelling_during_a_stalled_download_returns_promptly_without_spawning() {
        let tmp = tempfile::tempdir().unwrap();
        // Accepts the request, then never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requested = Arc::new(AtomicBool::new(false));
        let seen = requested.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    seen.store(true, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                });
            }
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = cancel.clone();
        let trigger_seen = requested.clone();
        tokio::spawn(async move {
            wait_until("the download request reached the server", || trigger_seen.load(Ordering::SeqCst)).await;
            trigger.store(true, Ordering::SeqCst);
        });
        let outcome = install_external_cli_with(
            PoolKind::Anthropic,
            e2e_options(&format!("http://{addr}/install.sh"), tmp.path()),
            cancel,
            |_| {},
        )
        .await
        .unwrap();
        server.abort();
        assert!(requested.load(Ordering::SeqCst), "the download had started");
        // The server never answers, so only the cancel can end the download: `cancelled` and not
        // `timed_out` (checked below) is the proof it returned without waiting out the timeout.
        assert_cancelled_before_spawn(&outcome, tmp.path());
    }

    #[test]
    fn cursor_agent_on_path_beats_a_generic_agent_candidate() {
        if !posix() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let s = spec(PoolKind::Cursor);
        let local_bin = dir.path().join("home").join(".local").join("bin");
        let generic = local_bin.join("agent");
        write_exec(&generic, "#!/bin/sh\necho generic\n");
        let path_dir = dir.path().join("usr-local-bin");
        write_exec(&path_dir.join("cursor-agent"), "#!/bin/sh\necho real\n");
        let c = ctx(&[], vec![local_bin.join("cursor-agent"), generic.clone()], Some(&path_dir));
        let st = detect_external_cli_in(s, &c, false);
        assert_eq!(st.source, CliDetectSource::Path);
        assert_eq!(st.bin_path, Some(path_dir.join("cursor-agent")));
        assert_eq!(locate_external_cli(s, &c).path, path_dir.join("cursor-agent"));
        // With no `cursor-agent` anywhere, the generic `agent` candidate still counts.
        let only_generic = ctx(&[], vec![local_bin.join("cursor-agent"), generic.clone()], None);
        let st = detect_external_cli_in(s, &only_generic, false);
        assert_eq!((st.source, st.bin_path), (CliDetectSource::DefaultLocation, Some(generic)));
    }

    #[test]
    fn a_candidate_matching_no_binary_name_belongs_to_the_canonical_name() {
        let dir = tempfile::tempdir().unwrap();
        // e.g. a vendored `codex-x86_64-pc-windows-msvc.exe`: still checked before `PATH`.
        let odd = dir.path().join("vendor").join("codex-x86_64.exe");
        touch(&odd);
        let st = detect_external_cli_in(spec(PoolKind::Codex), &ctx(&[], vec![odd.clone()], None), false);
        assert_eq!((st.source, st.bin_path), (CliDetectSource::DefaultLocation, Some(odd)));
    }

    #[test]
    fn shared_install_lock_refuses_second_holder_immediately_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join("cfg");
        assert_eq!(cli_install_lock_path_in(&cfg_dir), cfg_dir.join(INSTALL_LOCK_FILENAME));

        let first = try_acquire_install_lock_in(&cfg_dir).expect("first handle takes the lock");
        let second = try_acquire_install_lock_in(&cfg_dir).unwrap_err();
        assert_eq!(second, InstallLockError::Busy);
        assert!(second.to_string().contains("다른 설치가 진행 중"), "{second}");

        drop(first);

        let reacquired = try_acquire_install_lock_in(&cfg_dir).expect("lock released on drop");
        drop(reacquired);

        // Fail-closed when the config directory path is blocked by a regular file.
        let blocked_dir = dir.path().join("not-a-dir");
        std::fs::write(&blocked_dir, b"x").unwrap();
        let err = try_acquire_install_lock_in(&blocked_dir).unwrap_err();
        assert!(matches!(err, InstallLockError::Failed(_)), "{err:?}");

        // Fail-closed when the lock path itself is a directory (cannot open/lock as private file).
        let dir_as_lock_cfg = dir.path().join("dir-as-lock");
        std::fs::create_dir_all(cli_install_lock_path_in(&dir_as_lock_cfg)).unwrap();
        let err = try_acquire_install_lock_in(&dir_as_lock_cfg).unwrap_err();
        assert!(matches!(err, InstallLockError::Failed(_)), "{err:?}");
    }
}
