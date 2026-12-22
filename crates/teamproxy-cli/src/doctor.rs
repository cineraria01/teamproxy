//! `teamproxy doctor [--json] [--config-dir <dir>]`: a read-only self-check.
//!
//! [`gather`] reads the machine (config files, `.server.json` + the local port, OS / legacy
//! services, the live `/teamclaude/status` of a running local server, PATH) without writing
//! anything; [`evaluate`] turns those facts into checks. The rules live in pure functions so
//! they are unit-tested without a real server, service or PATH.

use crate::commands::{canonical_current_exe, config_dir_arg, has_flag_before_double_dash, shell_arg};
use teamproxy_platform::SELF_LINK_NAME;
use crate::statusline::probe_running_server;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use teamproxy_core::app_json::{account_views, describe_error_reason_ko, AccountView};
use teamproxy_core::byok::{load_shared_byok_config, SHARED_BYOK_ENV_VAR, SHARED_BYOK_FILENAME};
use teamproxy_core::cli_tools::{
    detect_external_cli_fast, external_cli_for_pool, ExternalCliStatus, UnifiedCliOnly, ALL_EXTERNAL_CLIS,
};
use teamproxy_core::config::{
    default_shared_byok_path, load_config_readonly, pool_config_path, read_server_state,
    relative_shared_byok_config, shared_byok_path_for_dir, PoolKind, ServerStateFile,
    SharedByokLocation, TeamProxyConfig,
};
use teamproxy_core::lifecycle::{owned_legacy, service_owns_config, MULTICALL_BIN_NAMES};
use teamproxy_platform::{LegacyService, ServiceConfig, ServiceStatus};
use teamproxy_server::lifecycle::{local_server_port, probe_local_server};

/// External CLIs the pools launch (and `tailscale` for remote sharing). The five pool CLIs are
/// the ids of [`ALL_EXTERNAL_CLIS`], found by the shared catalog rule (env override → default
/// install dirs → `PATH`); `tailscale` is looked up on `PATH` and its default location.
pub const EXTERNAL_CLIS: &[&str] = &["claude", "codex", "agy", "grok", "cursor-agent", "tailscale"];

/// How serious a check result is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Ok,
    Warn,
    Error,
}

impl Level {
    pub fn key(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Level::Info => "[정보]",
            Level::Ok => "[정상]",
            Level::Warn => "[주의]",
            Level::Error => "[오류]",
        }
    }
}

/// One finding.
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    /// `config` | `server` | `service` | `remote` | `account` | `byok` | `path` | `cli`.
    pub area: &'static str,
    /// The pool it is about (`pool_key`), when it is about one.
    pub pool: Option<PoolKind>,
    pub level: Level,
    pub message: String,
    /// The command (or step) that fixes it.
    pub fix: Option<String>,
}

impl Check {
    fn new(area: &'static str, pool: Option<PoolKind>, level: Level, message: impl Into<String>) -> Self {
        Self { area, pool, level, message: message.into(), fix: None }
    }

    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }

    fn to_json(&self) -> Value {
        json!({
            "area": self.area,
            "pool": self.pool.map(|p| p.pool_key()),
            "level": self.level.key(),
            "message": self.message,
            "fix": self.fix,
        })
    }
}

// ── Facts ────────────────────────────────────────────────────────────────

/// What the config file of a pool looks like.
#[derive(Debug, Clone)]
pub enum ConfigState {
    Missing,
    Unreadable(String),
    Loaded(Box<TeamProxyConfig>),
}

/// The local server of a pool, as the OS sees it.
#[derive(Debug, Clone, Default)]
pub struct ServerFacts {
    /// `.server.json`, verified or not.
    pub state: Option<ServerStateFile>,
    /// The recorded process passed the identity check.
    pub verified: bool,
    /// The port probed (the verified record's port, else the configured one).
    pub port: u16,
    pub port_open: bool,
    /// The port the config asks for.
    pub configured_port: u16,
}

/// The OS service picture of a pool.
#[derive(Debug, Clone, Default)]
pub struct ServiceFacts {
    pub status: Option<ServiceStatus>,
    /// The installed service runs this config.
    pub owns_config: bool,
    /// Legacy services found for the pool (only asked when the service would run this config).
    pub legacy: Vec<LegacyService>,
    /// Why the installed service definition cannot start the server (Windows `.cmd` whose
    /// program is not a file), from `teamproxy_platform::service_definition_problem`.
    pub definition_problem: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PoolFacts {
    pub pool: PoolKind,
    pub config_path: PathBuf,
    pub config: ConfigState,
    /// The config file is private (`Some(false)`: readable by others; `None`: not checkable).
    pub config_private: Option<bool>,
    pub server: ServerFacts,
    pub service: ServiceFacts,
    /// Accounts with the live server's view merged in (config-only when it is not running).
    pub accounts: Vec<AccountView>,
    /// True when the local pool server answered live status for `accounts`; false when offline/remote.
    pub live_checked: bool,
}

/// The shared BYOK file.
#[derive(Debug, Clone)]
pub enum ByokState {
    Missing,
    Unreadable(String),
    Loaded { enabled: bool, has_key: bool, basic_auth: bool },
}

#[derive(Debug, Clone)]
pub struct ByokFacts {
    pub path: PathBuf,
    pub state: ByokState,
    pub private: Option<bool>,
}

/// Where the shared BYOK file is, beside the one [`ByokFacts`] describes.
#[derive(Debug, Clone, Default)]
pub struct ByokLocationFacts {
    /// `(pool, file)` when the pool configs resolve to different files.
    pub split: Vec<(PoolKind, PathBuf)>,
    /// `<config dir>/teamproxy-byok.json` when it exists but no pool server opens it (a copy an
    /// older `install --config-dir` made).
    pub unused_copy: Option<PathBuf>,
    /// `TEAMPROXY_BYOK_CONFIG` in this process's environment.
    pub env_override: Option<PathBuf>,
    /// With [`Self::env_override`] set: the file a pool server run without it (an OS service
    /// teamproxy registers) opens, when that differs from the shell's answer.
    pub service_file: Option<PathBuf>,
    /// The other pools' files when they disagree (the first one is [`DoctorFacts::byok`]).
    pub other_files: Vec<ByokFacts>,
    /// `(pool, sharedByokConfig)` written as a relative path (server and CLI open different files).
    pub relative: Vec<(PoolKind, String)>,
}

/// A name looked up on PATH.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathEntry {
    pub name: String,
    pub found: Option<PathBuf>,
    /// For multicall names: the found file is this teamproxy binary.
    pub is_this_binary: bool,
    /// For external CLIs: the pool that launches it (`None` for `tailscale` / multicall names) —
    /// a missing one gets its `teamproxy cli install <pool>` fix.
    pub pool: Option<PoolKind>,
    /// Cursor's names lead only to the Grok unified build (`found` is `None` then).
    pub unified_only: Option<UnifiedCliOnly>,
}

#[derive(Debug, Clone)]
pub struct DoctorFacts {
    pub pools: Vec<PoolFacts>,
    pub byok: ByokFacts,
    pub byok_location: ByokLocationFacts,
    /// `teamproxy` and every pool alias.
    pub multicall: Vec<PathEntry>,
    pub externals: Vec<PathEntry>,
}

// ── Rules (pure) ─────────────────────────────────────────────────────────

fn private_check(area: &'static str, pool: Option<PoolKind>, path: &Path, private: Option<bool>) -> Option<Check> {
    match private {
        Some(true) => None,
        Some(false) => Some(
            Check::new(
                area,
                pool,
                Level::Warn,
                format!("{}의 권한이 0600보다 넓습니다 (토큰·키가 다른 사용자에게 보일 수 있음).", path.display()),
            )
            .fix(format!("chmod 600 '{}'", path.display())),
        ),
        None => Some(Check::new(
            area,
            pool,
            Level::Info,
            format!("{}의 파일 권한은 확인할 수 없습니다 (이 OS는 사용자 프로필 ACL로 보호).", path.display()),
        )),
    }
}

/// (a) The pool config: present, valid JSON, private.
pub fn check_config(p: &PoolFacts) -> Vec<Check> {
    let cli = p.pool.cli_name();
    let path = p.config_path.display();
    match p.config {
        ConfigState::Missing => vec![Check::new(
            "config",
            Some(p.pool),
            Level::Info,
            format!("설정 파일이 없습니다 ({path}) — 아직 쓰지 않는 풀입니다."),
        )
        .fix(format!("{cli} login"))],
        ConfigState::Unreadable(ref e) => vec![Check::new(
            "config",
            Some(p.pool),
            Level::Error,
            format!("설정 파일을 읽지 못했습니다 ({path}): {e}"),
        )
        .fix(format!("'{path}'의 JSON을 고치거나 백업 후 다시 만드세요"))],
        ConfigState::Loaded(ref cfg) => {
            let mut out = vec![Check::new(
                "config",
                Some(p.pool),
                Level::Ok,
                format!("설정 파일 정상 ({path}, 계정 {}개, 포트 {}).", cfg.accounts.len(), cfg.effective_port()),
            )];
            out.extend(private_check("config", Some(p.pool), &p.config_path, p.config_private));
            out
        }
    }
}

/// (b) Does `.server.json` agree with the process and the port?
pub fn check_server(pool: PoolKind, s: &ServerFacts) -> Check {
    let cli = pool.cli_name();
    let pid = s.state.as_ref().map(|st| st.pid);
    match (s.state.is_some(), s.verified, s.port_open) {
        (_, true, true) => {
            let mut msg = format!("서버 실행 중 (pid {}, 포트 {}).", pid.unwrap_or(0), s.port);
            if s.port != s.configured_port {
                msg.push_str(&format!(" 설정 포트 {}가 아니라 --port로 시작되었습니다.", s.configured_port));
            }
            Check::new("server", Some(pool), Level::Ok, msg)
        }
        (_, true, false) => Check::new(
            "server",
            Some(pool),
            Level::Warn,
            format!(
                "서버 프로세스(pid {})는 살아 있지만 포트 {}가 응답하지 않습니다 (시작·종료 중이거나 멈춤).",
                pid.unwrap_or(0),
                s.port
            ),
        )
        .fix(format!("{cli} restart")),
        (true, false, true) => Check::new(
            "server",
            Some(pool),
            Level::Warn,
            format!(
                "포트 {}는 열려 있지만 상태 파일의 pid {}를 확인할 수 없습니다 (옛 빌드·옛 서비스이거나 다른 프로그램).",
                s.port,
                pid.unwrap_or(0)
            ),
        )
        .fix(format!("{cli} stop 후 {cli} server --daemon")),
        (true, false, false) => Check::new(
            "server",
            Some(pool),
            Level::Warn,
            format!("낡은 상태 파일(.server.json, pid {})이 남아 있습니다 — 서버는 꺼져 있습니다.", pid.unwrap_or(0)),
        )
        .fix(format!("{cli} stop")),
        (false, false, true) => Check::new(
            "server",
            Some(pool),
            Level::Warn,
            format!("포트 {}가 열려 있지만 상태 파일(.server.json)이 없습니다 (옛 서비스이거나 다른 프로그램).", s.port),
        )
        .fix(format!("포트 {}를 쓰는 프로세스를 확인하세요", s.port)),
        (false, false, false) => Check::new(
            "server",
            Some(pool),
            Level::Info,
            format!("서버가 꺼져 있습니다 (포트 {}).", s.port),
        )
        .fix(format!("{cli} server --daemon")),
    }
}

/// (c) The OS service, and a legacy service registered next to it (they fight for the port).
/// A stopped legacy whose definition is still on disk fights too once the OS loads it again
/// (next login): reported as a warning next to the new service.
pub fn check_service(pool: PoolKind, f: &ServiceFacts) -> Check {
    let install = format!("teamproxy install --service --pools {}", pool.pool_key());
    let active_legacy: Vec<&str> = f
        .legacy
        .iter()
        .filter(|l| l.loaded || l.running)
        .map(|l| l.label.as_str())
        .collect();
    let dormant_legacy: Vec<String> = f
        .legacy
        .iter()
        .filter(|l| !(l.loaded || l.running))
        .filter_map(|l| l.path.as_ref().map(|p| format!("{} ({})", l.label, p.display())))
        .collect();
    let installed = f.status.as_ref().filter(|s| s.installed);
    // Only the registered service that runs this config: an orphan `.cmd` or another config's
    // service keeps the answers below.
    if let (Some(_), true, Some(problem)) = (installed, f.owns_config, &f.definition_problem) {
        return Check::new(
            "service",
            Some(pool),
            Level::Error,
            format!("OS 서비스 정의가 서버를 띄울 수 없습니다: {problem}"),
        )
        .fix(format!("{install} (서비스 정의를 다시 쓰기)"));
    }
    match (installed, active_legacy.is_empty()) {
        (Some(st), true) if f.owns_config && !dormant_legacy.is_empty() => Check::new(
            "service",
            Some(pool),
            Level::Warn,
            format!(
                "OS 서비스 {}와 함께 중지된 옛 서비스 정의 {}가 디스크에 남아 있어, 다음 로그인 때 다시 떠 같은 포트를 놓고 다툴 수 있습니다.",
                st.label,
                dormant_legacy.join(", ")
            ),
        )
        .fix(format!("{install} (옛 서비스를 정리하고 다시 등록)")),
        (Some(st), false) if f.owns_config => Check::new(
            "service",
            Some(pool),
            Level::Error,
            format!(
                "OS 서비스 {}와 옛 서비스 {}가 함께 등록되어 같은 포트를 놓고 다툽니다.",
                st.label,
                active_legacy.join(", ")
            ),
        )
        .fix(format!("{install} (옛 서비스를 정리하고 다시 등록)")),
        (None, false) => Check::new(
            "service",
            Some(pool),
            Level::Info,
            format!("옛 서비스 {}가 이 풀을 돌리고 있습니다.", active_legacy.join(", ")),
        )
        .fix(format!("{install} (새 서비스로 옮기기)")),
        (Some(st), _) if !f.owns_config => Check::new(
            "service",
            Some(pool),
            Level::Info,
            format!("OS 서비스 {}는 다른 설정 파일을 씁니다 (이 설정과 무관).", st.label),
        ),
        (Some(st), _) => Check::new(
            "service",
            Some(pool),
            if st.enabled { Level::Ok } else { Level::Warn },
            format!(
                "OS 서비스 {} 등록됨 ({}, {}).",
                st.label,
                if st.enabled { "자동 시작 켜짐" } else { "자동 시작 꺼짐" },
                if st.running { "실행 중" } else { "중지" }
            ),
        ),
        (None, true) => Check::new("service", Some(pool), Level::Info, "OS 서비스가 등록되어 있지 않습니다."),
    }
}

/// (d) Remote sharing that admits nobody: every remote request is answered 403.
pub fn check_remote(pool: PoolKind, cfg: &TeamProxyConfig) -> Option<Check> {
    let cli = pool.cli_name();
    if let Some(ref client) = cfg.client {
        return Some(Check::new(
            "remote",
            Some(pool),
            Level::Info,
            format!("원격 클라이언트 모드: {}", client.url),
        ));
    }
    let rem = cfg.remote.as_ref().filter(|r| r.enabled)?;
    Some(if rem.allow_logins.is_empty() {
        Check::new(
            "remote",
            Some(pool),
            Level::Error,
            "원격 접속이 켜져 있지만 허용 로그인이 비어 있어 모든 원격 요청이 403으로 막힙니다.",
        )
        .fix(format!("{cli} remote on --allow-login <Tailscale 로그인>"))
    } else {
        Check::new(
            "remote",
            Some(pool),
            Level::Ok,
            format!("원격 접속 켜짐 (허용 로그인: {}).", rem.allow_logins.join(", ")),
        )
    })
}

/// The command that recovers an account in `reason`.
pub fn recovery_command(pool: PoolKind, name: &str, reason: &str) -> String {
    let cli = pool.cli_name();
    let name = shell_arg(name);
    if describe_error_reason_ko(reason).needs_reauth {
        return format!("{cli} reauth {name}");
    }
    match reason.trim() {
        "subscription-disabled" => {
            format!("조직 접근을 되찾은 뒤 {cli} subscription {name} ok (안 쓰면 {cli} disable {name})")
        }
        "subscription-ended" => {
            format!("{cli} disable {name} (다시 구독했다면 {cli} subscription {name} clear)")
        }
        _ => format!("{cli} status"),
    }
}

/// (e) Accounts the pool cannot use until someone acts.
pub fn check_accounts(pool: PoolKind, accounts: &[AccountView], live_checked: bool) -> Vec<Check> {
    if accounts.is_empty() {
        return vec![Check::new("account", Some(pool), Level::Info, "등록된 계정이 없습니다.")
            .fix(format!("{} login", pool.cli_name()))];
    }
    let mut out: Vec<Check> = accounts
        .iter()
        .filter_map(|a| {
            let reason = a.error.as_deref().map(str::trim).filter(|r| !r.is_empty())?;
            let info = describe_error_reason_ko(reason);
            Some(
                Check::new(
                    "account",
                    Some(pool),
                    if info.needs_reauth { Level::Error } else { Level::Warn },
                    format!("계정 \"{}\": {}", a.name, info.display(reason)),
                )
                .fix(recovery_command(pool, &a.name, reason)),
            )
        })
        .collect();
    if out.is_empty() {
        if live_checked {
            out.push(Check::new(
                "account",
                Some(pool),
                Level::Ok,
                format!("계정 {}개, 조치가 필요한 계정 없음.", accounts.len()),
            ));
        } else {
            out.push(Check::new(
                "account",
                Some(pool),
                Level::Info,
                format!(
                    "계정 {}개 등록됨 (서버가 꺼져 있어 라이브 인증 상태는 확인하지 못했습니다).",
                    accounts.len()
                ),
            ));
        }
    }
    out
}

/// The shared BYOK file.
pub fn check_shared_byok(b: &ByokFacts) -> Vec<Check> {
    let path = b.path.display();
    let mut out = vec![match b.state {
        ByokState::Missing => Check::new(
            "byok",
            None,
            Level::Warn,
            format!("공용 BYOK 설정 파일이 없습니다 ({path})."),
        )
        .fix("teamproxy install (또는 아무 풀의 byok shared status)"),
        ByokState::Unreadable(ref e) => Check::new(
            "byok",
            None,
            Level::Error,
            format!("공용 BYOK 설정을 읽지 못했습니다 ({path}): {e}"),
        )
        .fix(format!("'{path}'의 JSON을 고치거나 teamproxy byok shared rotate로 다시 만드세요")),
        ByokState::Loaded { enabled, has_key, basic_auth } => {
            let auth = if basic_auth { ", Basic Auth 켜짐" } else { "" };
            match (enabled, has_key) {
                (false, _) => Check::new("byok", None, Level::Info, format!("공용 BYOK 꺼짐 ({path}).")),
                (true, true) => Check::new("byok", None, Level::Ok, format!("공용 BYOK 켜짐 ({path}{auth}).")),
                (true, false) => Check::new(
                    "byok",
                    None,
                    Level::Warn,
                    format!("공용 BYOK가 켜져 있지만 마스터 키가 비었거나 약합니다 ({path})."),
                )
                .fix("teamproxy byok shared rotate"),
            }
        }
    }];
    if !matches!(b.state, ByokState::Missing) {
        out.extend(private_check("byok", None, &b.path, b.private));
    }
    out
}

/// Where the shared BYOK file is: pools that disagree, a copy no server opens, and a
/// `TEAMPROXY_BYOK_CONFIG` that the OS services teamproxy registers do not carry.
pub fn check_shared_byok_location(b: &ByokFacts, l: &ByokLocationFacts) -> Vec<Check> {
    let mut out = Vec::new();
    if !l.split.is_empty() {
        let per_pool = l
            .split
            .iter()
            .map(|(pool, path)| format!("{} → {}", pool.cli_name(), path.display()))
            .collect::<Vec<_>>()
            .join(", ");
        out.push(
            Check::new(
                "byok",
                None,
                Level::Warn,
                format!("풀마다 공용 BYOK 파일이 다릅니다 ({per_pool}). 각 풀은 자기 파일의 키로만 인증합니다."),
            )
            .fix("모든 풀 설정의 sharedByokConfig를 같은 경로로 맞추세요 (또는 모두 지우세요)"),
        );
    }
    if let Some(ref copy) = l.unused_copy {
        out.push(
            Check::new(
                "byok",
                None,
                Level::Warn,
                format!(
                    "{}는 풀 서버가 쓰지 않는 옛 사본입니다 (서버는 {}를 씁니다). 이 사본의 키로는 인증되지 않습니다.",
                    copy.display(),
                    b.path.display()
                ),
            )
            .fix("클라이언트에는 서버 파일의 키를 쓰세요 (teamproxy byok shared status)"),
        );
    }
    for (pool, raw) in &l.relative {
        out.push(
            Check::new(
                "byok",
                Some(*pool),
                Level::Warn,
                format!(
                    "{}의 sharedByokConfig(\"{raw}\")가 상대 경로입니다. 서버는 자기 작업 폴더(launchd는 /, systemd는 홈) 기준으로, CLI는 셸의 현재 폴더 기준으로 열어 서로 다른 파일을 씁니다. CLI·install은 이 파일을 만들거나 바꾸지 않습니다.",
                    pool.cli_name()
                ),
            )
            .fix("sharedByokConfig를 절대 경로(또는 ~/…)로 고치세요"),
        );
    }
    if let Some(ref env) = l.env_override {
        let which = match l.service_file {
            Some(ref service) => format!(
                "실행 방식에 따라 풀 서버가 쓰는 파일이 다릅니다 (셸에서 띄운 서버: {}, 서비스로 뜬 서버: {}).",
                env.display(),
                service.display()
            ),
            None => "서비스로 뜬 풀 서버는 다른 파일을 쓸 수 있습니다.".to_string(),
        };
        out.push(
            Check::new(
                "byok",
                None,
                Level::Info,
                format!(
                    "이 셸에 TEAMPROXY_BYOK_CONFIG={}가 있습니다. teamproxy가 등록하는 OS 서비스에는 이 변수가 들어가지 않아, {which}",
                    env.display()
                ),
            )
            .fix("어느 실행 방식에서나 같은 파일을 쓰려면 풀 설정의 sharedByokConfig에 그 경로를 적으세요"),
        );
    }
    out
}

fn path_list(entries: &[&PathEntry]) -> String {
    entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>().join(", ")
}

/// (f) The multicall names on PATH and the external CLIs.
pub fn check_paths(multicall: &[PathEntry], externals: &[PathEntry]) -> Vec<Check> {
    let missing: Vec<&PathEntry> = multicall.iter().filter(|e| e.found.is_none()).collect();
    let foreign: Vec<&PathEntry> = multicall
        .iter()
        .filter(|e| e.found.is_some() && !e.is_this_binary)
        .collect();
    let mut out = Vec::new();
    if missing.is_empty() && foreign.is_empty() {
        out.push(Check::new(
            "path",
            None,
            Level::Ok,
            format!("PATH에 멀티콜 이름 {}개가 모두 이 실행 파일을 가리킵니다.", multicall.len()),
        ));
    }
    if !missing.is_empty() {
        out.push(
            Check::new("path", None, Level::Warn, format!("PATH에 없는 이름: {}", path_list(&missing)))
                .fix("teamproxy install (링크 폴더가 PATH에 있는지도 확인)"),
        );
    }
    if !foreign.is_empty() {
        let detail = foreign
            .iter()
            .map(|e| format!("{} → {}", e.name, e.found.as_deref().map(|p| p.display().to_string()).unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(", ");
        out.push(
            Check::new("path", None, Level::Warn, format!("다른 실행 파일을 가리키는 이름: {detail}"))
                .fix("teamproxy install (이 판으로 링크를 다시 만들기)"),
        );
    }
    let found: Vec<String> = externals
        .iter()
        .filter_map(|e| e.found.as_ref().map(|p| format!("{} ({})", e.name, p.display())))
        .collect();
    let absent: Vec<&PathEntry> =
        externals.iter().filter(|e| e.found.is_none() && e.unified_only.is_none()).collect();
    out.push(Check::new(
        "cli",
        None,
        Level::Info,
        format!(
            "외부 CLI — 찾음: {} / 없음: {}",
            if found.is_empty() { "-".to_string() } else { found.join(", ") },
            if absent.is_empty() { "-".to_string() } else { path_list(&absent) }
        ),
    ));
    // Taken over by the unified build: every call through this pool fails, unlike a CLI that is
    // simply not installed.
    for (entry, unified) in externals.iter().filter_map(|e| e.unified_only.as_ref().map(|u| (e, u))) {
        let mut check = Check::new("cli", entry.pool, Level::Error, unified.to_string());
        if let Some(spec) = entry.pool.and_then(external_cli_for_pool) {
            check = check.fix(spec.install_cli_command());
        }
        out.push(check);
    }
    // A missing pool CLI is normal for a pool nobody uses (info), but say how to get it.
    for spec in absent.iter().filter_map(|e| e.pool.and_then(external_cli_for_pool)) {
        let need = if spec.required_for_login() { "로그인에 필수" } else { "터미널 실행에 필요" };
        let install = spec.install_cli_command();
        out.push(
            Check::new(
                "cli",
                None,
                Level::Info,
                format!(
                    "{}가 설치되어 있지 않습니다 ({} {need}) — 설치: {install}",
                    spec.display_name,
                    spec.pool.cli_name()
                ),
            )
            .fix(install),
        );
    }
    out
}

/// Every check, in report order.
pub fn evaluate(f: &DoctorFacts) -> Vec<Check> {
    let mut out = Vec::new();
    for p in &f.pools {
        out.extend(check_config(p));
        out.push(check_server(p.pool, &p.server));
        out.push(check_service(p.pool, &p.service));
        if let ConfigState::Loaded(ref cfg) = p.config {
            out.extend(check_remote(p.pool, cfg));
            out.extend(check_accounts(p.pool, &p.accounts, p.live_checked));
        }
    }
    out.extend(check_shared_byok(&f.byok));
    for other in &f.byok_location.other_files {
        out.extend(check_shared_byok(other));
    }
    out.extend(check_shared_byok_location(&f.byok, &f.byok_location));
    out.extend(check_paths(&f.multicall, &f.externals));
    out
}

/// Worst level found (`Info` when there are no checks).
pub fn worst_level(checks: &[Check]) -> Level {
    checks.iter().map(|c| c.level).max().unwrap_or(Level::Info)
}

/// Exit code: 1 when any check is an error.
pub fn exit_code(checks: &[Check]) -> i32 {
    i32::from(worst_level(checks) == Level::Error)
}

pub fn report_json(checks: &[Check]) -> Value {
    let count = |l: Level| checks.iter().filter(|c| c.level == l).count();
    json!({
        "ok": exit_code(checks) == 0,
        "summary": {
            "error": count(Level::Error),
            "warn": count(Level::Warn),
            "ok": count(Level::Ok),
            "info": count(Level::Info),
        },
        "checks": checks.iter().map(Check::to_json).collect::<Vec<_>>(),
    })
}

pub fn report_lines(checks: &[Check]) -> Vec<String> {
    let mut out = Vec::new();
    let mut last_pool: Option<Option<PoolKind>> = None;
    for c in checks {
        if last_pool != Some(c.pool) {
            out.push(match c.pool {
                Some(p) => format!("== {} ({}) ==", p.display_title(), p.cli_name()),
                None => "== 공용 ==".to_string(),
            });
            last_pool = Some(c.pool);
        }
        out.push(format!("  {} {}", c.level.tag(), c.message));
        if let Some(ref fix) = c.fix {
            if c.level >= Level::Warn {
                out.push(format!("      → {fix}"));
            }
        }
    }
    let count = |l: Level| checks.iter().filter(|c| c.level == l).count();
    out.push(format!(
        "결과: 오류 {} · 주의 {} · 정상 {} · 정보 {}",
        count(Level::Error),
        count(Level::Warn),
        count(Level::Ok),
        count(Level::Info)
    ));
    out
}

// ── Gathering (read-only) ────────────────────────────────────────────────

async fn gather_pool(pool: PoolKind, cfg_dir: &Path) -> PoolFacts {
    let config_path = pool_config_path(cfg_dir, pool);
    let config = match load_config_readonly(&config_path) {
        Ok(Some(cfg)) => ConfigState::Loaded(Box::new(cfg)),
        Ok(None) => ConfigState::Missing,
        Err(e) => ConfigState::Unreadable(format!("{e:#}")),
    };
    let config_private = match config {
        ConfigState::Missing => None,
        _ => teamproxy_platform::file_is_private(&config_path),
    };
    let cfg = match config {
        ConfigState::Loaded(ref c) => (**c).clone(),
        _ => TeamProxyConfig::create_default(pool),
    };

    let port = local_server_port(&config_path, &cfg).await;
    let probe = probe_local_server(&config_path, port).await;
    let server = ServerFacts {
        state: read_server_state(&config_path),
        verified: probe.verified_state.is_some(),
        port,
        port_open: probe.port_open,
        configured_port: cfg.effective_port(),
    };

    let service = {
        let path = config_path.clone();
        tokio::task::spawn_blocking(move || {
            let label = ServiceConfig::default_label(pool.pool_key());
            let default_config = pool_config_path(&teamproxy_platform::default_config_dir(), pool);
            let owns = |label: &str| {
                service_owns_config(&teamproxy_platform::service_definition(label), pool, &default_config, &path)
            };
            let owns_config = owns(&label);
            ServiceFacts {
                status: teamproxy_platform::service_status(&label).ok(),
                owns_config,
                legacy: if owns_config {
                    owned_legacy(teamproxy_platform::detect_legacy_services(pool.pool_key()), owns)
                } else {
                    Vec::new()
                },
                definition_problem: teamproxy_platform::service_definition_problem(&label),
            }
        })
        .await
        .unwrap_or_default()
    };

    // The live view only from a local pool server we verified (a relay would forward the
    // status call to the remote pool).
    let live = if server.verified && server.port_open && cfg.client.is_none() {
        probe_running_server(&config_path, &cfg).await.map(|(_, _, v)| v)
    } else {
        None
    };
    let live_checked = live.is_some();
    let accounts = account_views(&cfg.accounts, live.as_ref());

    PoolFacts { pool, config_path, config, config_private, server, service, accounts, live_checked }
}

/// The shared BYOK file the pool servers of `cfg_dir` open (their own rule; the first pool's
/// when they disagree) and the rest doctor reports about where it is. Reads only.
fn gather_byok_location(cfg_dir: &Path) -> (PathBuf, ByokLocationFacts) {
    let (path, split) = match shared_byok_path_for_dir(cfg_dir) {
        SharedByokLocation::One(path) => (path, Vec::new()),
        SharedByokLocation::Split(per_pool) => {
            (per_pool.first().map(|(_, p)| p.clone()).unwrap_or_default(), per_pool)
        }
    };
    let env_override = std::env::var(SHARED_BYOK_ENV_VAR)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|v| teamproxy_platform::expand_tilde(&v));
    // The OS services teamproxy registers carry no `TEAMPROXY_BYOK_CONFIG`, so a pool whose
    // config names no `sharedByokConfig` opens the rule's last step there: the default config
    // dir's file. Doctor never assumes the shell's variable reaches the server.
    let configs: Vec<(PoolKind, TeamProxyConfig)> = PoolKind::ALL
        .iter()
        .filter_map(|&pool| {
            load_config_readonly(&pool_config_path(cfg_dir, pool)).ok().flatten().map(|c| (pool, c))
        })
        .collect();
    let relative = configs
        .iter()
        .filter_map(|(pool, c)| relative_shared_byok_config(c).map(|raw| (*pool, raw.to_string())))
        .collect();
    let service_file = env_override.as_ref().and_then(|_| {
        let follows_env = configs.is_empty()
            || configs
                .iter()
                .any(|(_, c)| c.shared_byok_config.as_deref().is_none_or(|s| s.trim().is_empty()));
        follows_env
            .then(default_shared_byok_path)
            .filter(|f| *f != path)
    });
    let copy = cfg_dir.join(SHARED_BYOK_FILENAME);
    let opens_copy = |p: &Path| p == copy || same_file(p, &copy);
    let used = opens_copy(&path)
        || split.iter().any(|(_, p)| opens_copy(p))
        || service_file.as_deref().is_some_and(opens_copy);
    let unused_copy = (copy.is_file() && !used).then_some(copy);
    let mut other_paths: Vec<&PathBuf> = Vec::new();
    for (_, p) in &split {
        if *p != path && !other_paths.contains(&p) {
            other_paths.push(p);
        }
    }
    let other_files = other_paths.into_iter().map(|p| gather_byok(p)).collect();
    (path, ByokLocationFacts { split, unused_copy, env_override, service_file, other_files, relative })
}

fn gather_byok(path: &Path) -> ByokFacts {
    let path = path.to_path_buf();
    let state = match load_shared_byok_config(&path) {
        Ok(None) => ByokState::Missing,
        Ok(Some(c)) => ByokState::Loaded {
            enabled: c.enabled,
            has_key: c.has_valid_key(),
            basic_auth: c.enabled && c.has_basic_auth(),
        },
        Err(e) => ByokState::Unreadable(format!("{e:#}")),
    };
    let private = teamproxy_platform::file_is_private(&path);
    ByokFacts { path, state, private }
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

/// The multicall names install creates (`teamproxy` + one alias per pool; the legacy
/// `teamcursor` alias is optional and not required on PATH).
pub fn expected_multicall_names() -> Vec<&'static str> {
    let mut names = vec![SELF_LINK_NAME];
    names.extend(PoolKind::ALL.iter().map(|p| p.cli_name()));
    names.retain(|n| MULTICALL_BIN_NAMES.iter().any(|(m, _)| m == n));
    names
}

fn gather_paths() -> (Vec<PathEntry>, Vec<PathEntry>) {
    let exe = canonical_current_exe().ok();
    let multicall = expected_multicall_names()
        .into_iter()
        .map(|name| {
            let found = teamproxy_platform::resolve_binary_in_path(name);
            let is_this_binary = match (&found, &exe) {
                (Some(f), Some(e)) => same_file(f, e) || shim_targets(f, e),
                _ => false,
            };
            PathEntry { name: name.to_string(), found, is_this_binary, pool: None, unified_only: None }
        })
        .collect();
    let externals = EXTERNAL_CLIS
        .iter()
        .map(|&name| match ALL_EXTERNAL_CLIS.iter().find(|s| s.id == name) {
            // Pool CLIs: the shared catalog rule, so `~/.grok/bin` etc. count even off PATH.
            Some(spec) => {
                let status = detect_external_cli_fast(spec.pool);
                PathEntry {
                    name: name.to_string(),
                    unified_only: status.as_ref().and_then(ExternalCliStatus::unified_only),
                    found: status.filter(|s| s.installed).and_then(|s| s.bin_path),
                    is_this_binary: false,
                    pool: Some(spec.pool),
                }
            }
            None => {
                let found = teamproxy_platform::resolve_binary_in_path(name).or_else(|| {
                    (name == "tailscale")
                        .then(teamproxy_platform::default_tailscale_bin)
                        .filter(|p| p.is_absolute() && p.is_file())
                });
                PathEntry { name: name.to_string(), found, is_this_binary: false, pool: None, unified_only: None }
            }
        })
        .collect();
    (multicall, externals)
}

/// A launcher shim (Windows `.cmd`) points at `exe` when it names that path, accounting for
/// Windows `%`→`%%` batch escaping, `\\?\` verbatim prefixes, slash direction, and ASCII case.
pub fn shim_text_targets_exe(text: &str, exe: &Path) -> bool {
    let clean = teamproxy_platform::strip_windows_verbatim(exe);
    let raw = clean.to_string_lossy();
    let escaped = raw.replace('%', "%%");
    let normalize = |s: &str| {
        s.replace(r#"\\?\UNC\"#, r#"\\"#)
            .replace(r#"\\?\"#, "")
            .replace('/', "\\")
            .to_ascii_lowercase()
    };
    let hay = normalize(text);
    let raw_n = normalize(&raw);
    let esc_n = normalize(&escaped);
    (!raw_n.is_empty() && hay.contains(&raw_n)) || (!esc_n.is_empty() && hay.contains(&esc_n))
}

fn shim_targets(shim: &Path, exe: &Path) -> bool {
    let is_shim = shim
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd"));
    is_shim
        && std::fs::read_to_string(shim)
            .map(|text| shim_text_targets_exe(&text, exe))
            .unwrap_or(false)
}

/// Read every fact `doctor` reports on. Writes nothing.
pub async fn gather(cfg_dir: &Path) -> DoctorFacts {
    let mut pools = Vec::new();
    for pool in PoolKind::ALL {
        pools.push(gather_pool(pool, cfg_dir).await);
    }
    let (byok_path, byok_location) = gather_byok_location(cfg_dir);
    let byok = gather_byok(&byok_path);
    let (multicall, externals) = gather_paths();
    DoctorFacts { pools, byok, byok_location, multicall, externals }
}

/// `teamproxy doctor [--json] [--config-dir <dir>]`.
pub async fn cmd_doctor(args: &[String]) -> i32 {
    let as_json = has_flag_before_double_dash(args, "--json");
    let facts = gather(&config_dir_arg(args)).await;
    let checks = evaluate(&facts);
    if as_json {
        println!("{}", report_json(&checks));
    } else {
        for line in report_lines(&checks) {
            println!("{line}");
        }
    }
    exit_code(&checks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use teamproxy_core::config::{AccountConfig, RemoteClientConfig, RemoteConfig};

    fn state(pid: u32, port: u16) -> ServerStateFile {
        ServerStateFile {
            pid,
            port,
            provider: "anthropic".into(),
            started_at: String::new(),
            start_token: None,
            start_token_utc: None,
            lifecycle_id: None,
            config_path: None,
            supervision: None,
            identity_proof: None,
        }
    }

    fn server(state_: Option<ServerStateFile>, verified: bool, port_open: bool) -> ServerFacts {
        ServerFacts { state: state_, verified, port: 4000, port_open, configured_port: 4000 }
    }

    #[test]
    fn server_pid_and_port_consistency() {
        let p = PoolKind::Anthropic;
        let ok = check_server(p, &server(Some(state(7, 4000)), true, true));
        assert_eq!(ok.level, Level::Ok);
        assert!(ok.message.contains("pid 7"));
        let mut moved = server(Some(state(7, 4100)), true, true);
        moved.port = 4100;
        assert!(check_server(p, &moved).message.contains("--port"));
        assert_eq!(check_server(p, &server(Some(state(7, 4000)), true, false)).level, Level::Warn);
        let stale = check_server(p, &server(Some(state(7, 4000)), false, false));
        assert_eq!(stale.level, Level::Warn);
        assert_eq!(stale.fix.as_deref(), Some("teamclaude stop"));
        let foreign = check_server(p, &server(Some(state(7, 4000)), false, true));
        assert_eq!(foreign.level, Level::Warn);
        assert!(foreign.message.contains("확인할 수 없습니다"));
        assert_eq!(check_server(p, &server(None, false, true)).level, Level::Warn);
        let off = check_server(p, &server(None, false, false));
        assert_eq!(off.level, Level::Info);
        assert_eq!(off.fix.as_deref(), Some("teamclaude server --daemon"));
    }

    fn status(installed: bool, enabled: bool, running: bool) -> ServiceStatus {
        ServiceStatus {
            label: "teamproxy.claude".into(),
            installed,
            enabled,
            running,
            pid: None,
            detail: None,
            legacy: Vec::new(),
        }
    }

    fn legacy(loaded: bool) -> LegacyService {
        LegacyService { label: "com.hyeongsu.teamclaude".into(), path: None, loaded, running: false, pid: None }
    }

    #[test]
    fn legacy_next_to_new_service_is_an_error_only_for_the_owned_config() {
        let p = PoolKind::Anthropic;
        let dual = ServiceFacts { status: Some(status(true, true, true)), owns_config: true, legacy: vec![legacy(true)], ..Default::default() };
        let c = check_service(p, &dual);
        assert_eq!(c.level, Level::Error);
        assert!(c.message.contains("com.hyeongsu.teamclaude"));
        assert!(c.fix.unwrap().contains("install --service --pools claude"));
        // A legacy that is neither loaded nor defined on disk any more does not fight for the port.
        let idle = ServiceFacts { legacy: vec![legacy(false)], ..dual.clone() };
        assert_eq!(check_service(p, &idle).level, Level::Ok);
        // Stopped, but its plist is still on disk next to the new service: it comes back at the
        // next login — a warning naming the file, with the install fix.
        let mut dormant = legacy(false);
        dormant.path = Some(std::path::PathBuf::from("/x/com.hyeongsu.teamclaude.plist"));
        let on_disk = ServiceFacts { legacy: vec![dormant.clone()], ..dual.clone() };
        let c = check_service(p, &on_disk);
        assert_eq!(c.level, Level::Warn, "{}", c.message);
        assert!(c.message.contains("com.hyeongsu.teamclaude.plist"), "{}", c.message);
        assert!(c.fix.unwrap().contains("install --service --pools claude"));
        // Only next to the service that runs this config.
        let foreign_on_disk = ServiceFacts { owns_config: false, legacy: vec![dormant], ..dual.clone() };
        assert_eq!(check_service(p, &foreign_on_disk).level, Level::Info);
        let only_legacy = ServiceFacts { status: Some(status(false, false, false)), owns_config: true, legacy: vec![legacy(true)], ..Default::default() };
        assert_eq!(check_service(p, &only_legacy).level, Level::Info);
        let foreign = ServiceFacts { status: Some(status(true, true, true)), owns_config: false, legacy: Vec::new(), ..Default::default() };
        assert!(check_service(p, &foreign).message.contains("다른 설정"));
        let disabled = ServiceFacts { status: Some(status(true, false, false)), owns_config: true, legacy: Vec::new(), ..Default::default() };
        assert_eq!(check_service(p, &disabled).level, Level::Warn);
        assert_eq!(check_service(p, &ServiceFacts::default()).level, Level::Info);
    }

    #[test]
    fn a_service_definition_that_cannot_start_the_server_is_an_error_with_the_install_fix() {
        let p = PoolKind::Codex;
        let problem = r"C:\Users\u\AppData\Local\teamproxy\teamcodex-server.cmd runs '%LOCALAPPDATA%\Programs\TeamProxy\teamproxy.exe', which is not a file";
        let broken = ServiceFacts {
            status: Some(status(true, true, true)),
            owns_config: true,
            definition_problem: Some(problem.to_string()),
            ..Default::default()
        };
        let c = check_service(p, &broken);
        assert_eq!(c.level, Level::Error);
        assert!(c.message.contains(problem), "{}", c.message);
        assert_eq!(c.fix.as_deref(), Some("teamproxy install --service --pools codex (서비스 정의를 다시 쓰기)"));
        // An orphan `.cmd` with no registered task is not an error.
        let orphan = ServiceFacts { status: Some(status(false, false, false)), ..broken.clone() };
        let c = check_service(p, &orphan);
        assert_eq!(c.level, Level::Info, "{}", c.message);
        assert!(c.message.contains("등록되어 있지 않습니다"), "{}", c.message);
        // Another config's service (`doctor --config-dir …`) is not this config's error.
        let foreign = ServiceFacts { owns_config: false, ..broken };
        let c = check_service(p, &foreign);
        assert_eq!(c.level, Level::Info, "{}", c.message);
        assert!(c.message.contains("다른 설정"), "{}", c.message);
    }

    #[test]
    fn remote_on_without_allowed_logins_is_a_403_lockout() {
        let p = PoolKind::Codex;
        let mut cfg = TeamProxyConfig::create_default(p);
        assert!(check_remote(p, &cfg).is_none());
        cfg.remote = Some(RemoteConfig { enabled: true, ..Default::default() });
        let c = check_remote(p, &cfg).unwrap();
        assert_eq!(c.level, Level::Error);
        assert!(c.message.contains("403"));
        assert_eq!(c.fix.as_deref(), Some("teamcodex remote on --allow-login <Tailscale 로그인>"));
        cfg.remote = Some(RemoteConfig { enabled: true, allow_logins: vec!["me@x".into()], ..Default::default() });
        assert_eq!(check_remote(p, &cfg).unwrap().level, Level::Ok);
        cfg.remote = Some(RemoteConfig { enabled: false, ..Default::default() });
        assert!(check_remote(p, &cfg).is_none());
        cfg.client = Some(RemoteClientConfig { url: "https://h".into(), token: "t".into(), extra: Default::default() });
        assert_eq!(check_remote(p, &cfg).unwrap().level, Level::Info);
    }

    #[test]
    fn account_errors_get_korean_text_and_recovery_commands() {
        let p = PoolKind::Anthropic;
        let cfg_accounts = vec![
            AccountConfig { name: "a".into(), ..Default::default() },
            AccountConfig { name: "b".into(), ..Default::default() },
            AccountConfig { name: "c".into(), subscription_disabled: Some(true), ..Default::default() },
            AccountConfig { name: "d".into(), ..Default::default() },
        ];
        let live = json!({ "accounts": [
            { "name": "a", "errorReason": "auth-revoked" },
            { "name": "b", "errorReason": "refresh-failed" },
            { "name": "d", "errorReason": "subscription-ended" }
        ]});
        let views = account_views(&cfg_accounts, Some(&live));
        let checks = check_accounts(p, &views, true);
        assert_eq!(checks.len(), 4, "{checks:?}");
        assert_eq!(checks[0].level, Level::Error);
        assert!(checks[0].message.contains("인증이 취소되었습니다"), "{}", checks[0].message);
        assert_eq!(checks[0].fix.as_deref(), Some("teamclaude reauth a"));
        assert_eq!(checks[1].fix.as_deref(), Some("teamclaude reauth b"));
        assert_eq!(checks[2].level, Level::Warn);
        assert!(checks[2].fix.as_deref().unwrap().contains("subscription c ok"));
        assert!(checks[3].fix.as_deref().unwrap().starts_with("teamclaude disable d"));

        let fine = account_views(&cfg_accounts[..2], None);
        assert_eq!(check_accounts(p, &fine, true)[0].level, Level::Ok);
        assert_eq!(check_accounts(p, &fine, false)[0].level, Level::Info);
        assert_eq!(check_accounts(p, &[], false)[0].fix.as_deref(), Some("teamclaude login"));
    }

    /// The recovery command is meant to be copied: a name that is not one plain shell word is
    /// quoted, every other name stays as it is.
    #[test]
    fn recovery_commands_quote_names_a_shell_would_split() {
        let p = PoolKind::Codex;
        let quoted = |name: &str| {
            if teamproxy_platform::platform_name() == "windows" { format!("\"{name}\"") } else { format!("'{name}'") }
        };
        for name in ["me (work)", "a b", "x;y", "$HOME", "a&b", "#1"] {
            let q = quoted(name);
            assert_eq!(recovery_command(p, name, "auth-revoked"), format!("teamcodex reauth {q}"));
            let disabled = recovery_command(p, name, "subscription-disabled");
            assert!(disabled.contains(&format!("subscription {q} ok")), "{disabled}");
            assert!(disabled.contains(&format!("disable {q})")), "{disabled}");
            let ended = recovery_command(p, name, "subscription-ended");
            assert!(ended.starts_with(&format!("teamcodex disable {q} ")), "{ended}");
            assert!(ended.contains(&format!("subscription {q} clear")), "{ended}");
        }
        for name in ["lt-1", "me@x.com", "codex_2", "회사-1"] {
            assert_eq!(recovery_command(p, name, "auth-revoked"), format!("teamcodex reauth {name}"));
        }
    }

    #[test]
    fn config_and_byok_files_are_checked_for_json_and_privacy() {
        let p = PoolKind::Grok;
        let mut facts = PoolFacts {
            pool: p,
            config_path: PathBuf::from("/c/teamgrok.json"),
            config: ConfigState::Loaded(Box::new(TeamProxyConfig::create_default(p))),
            config_private: Some(false),
            server: ServerFacts::default(),
            service: ServiceFacts::default(),
            accounts: Vec::new(),
            live_checked: false,
        };
        let c = check_config(&facts);
        assert_eq!(c[0].level, Level::Ok);
        assert_eq!(c[1].level, Level::Warn);
        assert_eq!(c[1].fix.as_deref(), Some("chmod 600 '/c/teamgrok.json'"));
        facts.config_private = Some(true);
        assert_eq!(check_config(&facts).len(), 1);
        facts.config_private = None;
        assert_eq!(check_config(&facts)[1].level, Level::Info);
        facts.config = ConfigState::Unreadable("expected value".into());
        assert_eq!(check_config(&facts)[0].level, Level::Error);
        facts.config = ConfigState::Missing;
        assert_eq!(check_config(&facts)[0].level, Level::Info);

        let b = |state| ByokFacts { path: PathBuf::from("/c/teamproxy-byok.json"), state, private: Some(true) };
        assert_eq!(check_shared_byok(&b(ByokState::Missing))[0].level, Level::Warn);
        assert_eq!(check_shared_byok(&b(ByokState::Unreadable("bad".into())))[0].level, Level::Error);
        let on = check_shared_byok(&b(ByokState::Loaded { enabled: true, has_key: true, basic_auth: true }));
        assert_eq!(on[0].level, Level::Ok);
        assert!(on[0].message.contains("Basic Auth"));
        assert_eq!(
            check_shared_byok(&b(ByokState::Loaded { enabled: true, has_key: false, basic_auth: false }))[0].level,
            Level::Warn
        );
    }

    #[test]
    fn path_check_reports_missing_and_foreign_multicall_names() {
        let e = |name: &str, found: Option<&str>, this: bool| PathEntry {
            name: name.into(),
            found: found.map(PathBuf::from),
            is_this_binary: this,
            pool: None,
            unified_only: None,
        };
        let good = [e("teamproxy", Some("/b/teamproxy"), true), e("teamclaude", Some("/b/teamclaude"), true)];
        let ext = [e("claude", Some("/u/claude"), false), e("tailscale", None, false)];
        let checks = check_paths(&good, &ext);
        assert_eq!(checks[0].level, Level::Ok);
        assert!(checks[1].message.contains("claude (/u/claude)") && checks[1].message.contains("없음: tailscale"));
        let bad = [e("teamproxy", None, false), e("teamcodex", Some("/old/teamcodex"), false)];
        let checks = check_paths(&bad, &[]);
        assert!(checks.iter().any(|c| c.level == Level::Warn && c.message.contains("PATH에 없는 이름: teamproxy")));
        assert!(checks.iter().any(|c| c.message.contains("teamcodex → /old/teamcodex")));
        // Every pool alias plus `teamproxy` is expected; the legacy `teamcursor` is not.
        let names = expected_multicall_names();
        assert_eq!(names.len(), PoolKind::ALL.len() + 1);
        assert!(names.contains(&"teamproxy") && names.contains(&"teambuild") && !names.contains(&"teamcursor"));
    }

    #[test]
    fn missing_pool_clis_get_their_cli_install_fix_and_tailscale_does_not() {
        let e = |name: &str, found: Option<&str>, pool: Option<PoolKind>| PathEntry {
            name: name.into(),
            found: found.map(PathBuf::from),
            is_this_binary: false,
            pool,
            unified_only: None,
        };
        let ext = [
            e("claude", Some("/h/.local/bin/claude"), Some(PoolKind::Anthropic)),
            e("agy", None, Some(PoolKind::Agy)),
            e("grok", None, Some(PoolKind::Grok)),
            e("tailscale", None, None),
        ];
        let checks = check_paths(&[], &ext);
        let cli: Vec<&Check> = checks.iter().filter(|c| c.area == "cli").collect();
        // The summary line first (unchanged), then one info line per missing pool CLI.
        assert!(cli[0].message.contains("claude (/h/.local/bin/claude)"), "{}", cli[0].message);
        assert!(cli[0].message.contains("없음: agy, grok, tailscale"), "{}", cli[0].message);
        assert_eq!(cli.len(), 3, "{cli:?}");
        assert_eq!(cli[1].fix.as_deref(), Some("teamproxy cli install agy"));
        assert!(cli[1].message.contains("로그인에 필수") && cli[1].message.contains("teamproxy cli install agy"));
        assert_eq!(cli[2].fix.as_deref(), Some("teamproxy cli install grok"));
        assert!(cli.iter().all(|c| c.level == Level::Info));
        // Text mode carries the command in the message itself (info fixes are not printed).
        assert!(report_lines(&checks).iter().any(|l| l.contains("teamproxy cli install grok")));
    }

    #[test]
    fn a_unified_only_cursor_is_an_error_and_not_a_missing_cli() {
        let unified = UnifiedCliOnly { path: PathBuf::from("/h/.local/bin/cursor-agent") };
        let ext = [PathEntry {
            name: "cursor-agent".into(),
            found: None,
            is_this_binary: false,
            pool: Some(PoolKind::Cursor),
            unified_only: Some(unified.clone()),
        }];
        let checks = check_paths(&[], &ext);
        let cli: Vec<&Check> = checks.iter().filter(|c| c.area == "cli").collect();
        assert_eq!(cli.len(), 2, "{cli:?}");
        assert!(cli[0].message.contains("없음: -"), "{}", cli[0].message);
        assert_eq!((cli[1].level, cli[1].pool), (Level::Error, Some(PoolKind::Cursor)));
        assert_eq!(cli[1].message, unified.to_string());
        assert_eq!(cli[1].fix.as_deref(), Some("teamproxy cli install cursor"));
        assert_eq!(exit_code(&checks), 1);
    }

    #[test]
    fn external_cli_names_are_the_catalog_ids_plus_tailscale() {
        let ids: Vec<&str> = ALL_EXTERNAL_CLIS.iter().map(|s| s.id).collect();
        assert_eq!(&EXTERNAL_CLIS[..ids.len()], ids.as_slice());
        assert_eq!(&EXTERNAL_CLIS[ids.len()..], &["tailscale"]);
    }

    #[test]
    fn report_counts_levels_and_errors_fail_the_exit_code() {
        let checks = vec![
            Check::new("server", Some(PoolKind::Anthropic), Level::Ok, "a"),
            Check::new("remote", Some(PoolKind::Anthropic), Level::Error, "b").fix("do x"),
            Check::new("path", None, Level::Warn, "c").fix("do y"),
        ];
        let j = report_json(&checks);
        assert_eq!(j["ok"], false);
        assert_eq!(j["summary"]["error"], 1);
        assert_eq!(j["checks"][1]["pool"], "claude");
        assert_eq!(j["checks"][1]["fix"], "do x");
        assert_eq!(exit_code(&checks), 1);
        assert_eq!(exit_code(&checks[..1]), 0);
        let lines = report_lines(&checks);
        assert!(lines.iter().any(|l| l.contains("[오류] b")));
        assert!(lines.iter().any(|l| l.contains("→ do x")));
        assert!(lines.last().unwrap().contains("오류 1 · 주의 1"));
    }

    #[tokio::test]
    async fn gather_reports_json_line_and_column_on_broken_config_and_byok() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path();
        std::fs::write(cfg_dir.join("teamclaude.json"), "{\n  \"accounts\": [\n").unwrap();
        std::fs::write(cfg_dir.join("teamproxy-byok.json"), "{\n  \"enabled\": tru\n}").unwrap();

        let pf = gather_pool(PoolKind::Anthropic, cfg_dir).await;
        match pf.config {
            ConfigState::Unreadable(ref msg) => {
                assert!(
                    msg.contains("line ") && msg.contains("column "),
                    "broken pool JSON error must include serde_json line/column (#54): {msg}"
                );
            }
            other => panic!("expected Unreadable config, got {other:?}"),
        }

        let bf = gather_byok(&cfg_dir.join("teamproxy-byok.json"));
        match bf.state {
            ByokState::Unreadable(ref msg) => {
                assert!(
                    msg.contains("line ") && msg.contains("column "),
                    "broken BYOK JSON error must include serde_json line/column (#54): {msg}"
                );
            }
            other => panic!("expected Unreadable BYOK, got {other:?}"),
        }
    }

    #[test]
    fn shim_text_targets_exe_normalizes_percent_verbatim_and_ascii_case() {
        let shim = "@echo off\r\n\"C:\\Users\\100%%Team\\App\\teamproxy.exe\" %*\r\n";
        assert!(
            shim_text_targets_exe(shim, Path::new(r"\\?\c:\users\100%team\app\teamproxy.exe")),
            "shim match must normalize %->%%, verbatim prefix, and ASCII case (#56)"
        );
        assert!(
            !shim_text_targets_exe(shim, Path::new(r"C:\Other\teamproxy.exe")),
            "unrelated exe must not match"
        );
    }

    #[tokio::test]
    async fn doctor_marks_accounts_live_unchecked_when_server_is_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path();
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.proxy.port = teamproxy_testkit::closed_port();
        cfg.accounts.push(AccountConfig {
            name: "alpha".to_string(),
            account_type: "oauth".to_string(),
            ..Default::default()
        });
        teamproxy_core::config::save_config_atomic(&cfg_dir.join("teamclaude.json"), &cfg).unwrap();

        let pf = gather_pool(PoolKind::Anthropic, cfg_dir).await;
        let checks = evaluate(&DoctorFacts {
            pools: vec![pf],
            byok: ByokFacts {
                path: cfg_dir.join("teamproxy-byok.json"),
                state: ByokState::Missing,
                private: None,
            },
            byok_location: ByokLocationFacts::default(),
            multicall: Vec::new(),
            externals: Vec::new(),
        });
        let acct_check = checks
            .iter()
            .find(|c| c.area == "account" && c.pool == Some(PoolKind::Anthropic))
            .expect("account check present");
        assert_eq!(acct_check.level, Level::Info, "offline accounts should be Info (#55): {acct_check:?}");
        assert!(
            !acct_check.message.contains("조치가 필요한 계정 없음"),
            "offline check must not claim no action needed without live check (#55): {}",
            acct_check.message
        );
        assert!(
            acct_check.message.contains("라이브 인증 상태") || acct_check.message.contains("확인하지 못"),
            "offline check must explain live auth status was not checked (#55): {}",
            acct_check.message
        );
    }
}
