//! Shared server-lifecycle rules for the CLI and the GUI — the one place that decides
//! which process is a teamproxy server, whether a fresh login is the account being
//! re-authenticated, and how a pool server is restarted or told about a config change.
//!
//! Pure logic only (no OS calls, no sockets): `teamproxy_server::lifecycle` feeds it the facts
//! it gathers from the OS (`teamproxy-platform`) and acts on the decision.

use crate::config::{pool_config_path, AccountConfig, OAuthImportInput, PoolKind, ServerSupervision};
use crate::providers::codex::codex_token_user_id;
use crate::providers::decode_jwt_payload;
use std::path::Path;
use teamproxy_platform::{LegacyService, ProcessIdentity, ServiceDefinition, ServiceStatus};

/// Every name the multicall binary answers to, with the pool an alias pins (`None`: the
/// pool comes from `argv[1]` / `TEAMCLAUDE_PROVIDER`).
pub const MULTICALL_BIN_NAMES: &[(&str, Option<PoolKind>)] = &[
    ("teamproxy", None),
    ("teamclaude", Some(PoolKind::Anthropic)),
    ("teamcodex", Some(PoolKind::Codex)),
    ("teamagy", Some(PoolKind::Agy)),
    ("teamgrok", Some(PoolKind::Grok)),
    ("teambuild", Some(PoolKind::Cursor)),
    ("teamcursor", Some(PoolKind::Cursor)),
    ("teamgateway", Some(PoolKind::Gateway)),
];

/// Text a `pool` server's command line always contains, whichever multicall name started it
/// (`teamclaude server`, `teamproxy claude server`, a service running the real `teamproxy`
/// binary, …): the common prefix of the names that can run that pool.
pub fn multicall_command_needle(pool: PoolKind) -> String {
    let mut names = MULTICALL_BIN_NAMES
        .iter()
        .filter(|(_, p)| p.is_none_or(|p| p == pool))
        .map(|(n, _)| *n);
    let first = names.next().unwrap_or_default();
    let common = names.fold(first.len(), |len, n| {
        first
            .bytes()
            .zip(n.bytes())
            .take(len)
            .take_while(|(a, b)| a == b)
            .count()
    });
    first[..common].to_string()
}

/// The identity a recorded (`.server.json`) server pid must prove before it is signalled
/// (stop, SIGHUP): its recorded start token when there is one (blank tokens are ignored, so an
/// old record is accepted on the command-line check alone), and always the multicall command
/// line. `None` for pid 0, which never names a real server.
pub fn server_process_identity(
    pool: PoolKind,
    pid: u32,
    start_token: Option<&str>,
) -> Option<ProcessIdentity> {
    (pid > 0).then(|| ProcessIdentity {
        pid,
        start_token: start_token
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        command_contains: Some(multicall_command_needle(pool)),
    })
}

// ── Re-authentication identity ──────────────────────────────────────────

/// Who a fresh login says it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginIdentity<'a> {
    /// The provider's account id — for Codex the ChatGPT workspace, shared by all its members.
    pub account_uuid: Option<&'a str>,
    pub email: Option<&'a str>,
    /// Set for a Codex login: `account_uuid` alone does not tell who it is.
    pub codex: bool,
    /// The user the login's own tokens name ([`token_user_id`]).
    pub token_user: Option<String>,
}

impl<'a> From<&'a OAuthImportInput> for LoginIdentity<'a> {
    fn from(input: &'a OAuthImportInput) -> Self {
        Self {
            account_uuid: input.account_uuid.as_deref(),
            email: input.email.as_deref(),
            codex: input.provider == PoolKind::Codex,
            token_user: token_user_id(input.provider, input.id_token.as_deref(), &input.access_token),
        }
    }
}

/// The user id a login's own tokens carry, where it adds to `accountUuid`: Codex's
/// `chatgpt_user_id` (the member of the workspace), and the JWT subject Cursor and Grok entries
/// were saved under when the provider could not be asked (builds up to 2.0.45). It is always read
/// from the tokens, never stored, so old config files need no new field.
pub fn token_user_id(pool: PoolKind, id_token: Option<&str>, access_token: &str) -> Option<String> {
    match pool {
        PoolKind::Codex => codex_token_user_id(id_token, access_token),
        PoolKind::Cursor | PoolKind::Grok => decode_jwt_payload(access_token)
            .get("sub")
            .and_then(|v| non_empty(v.as_str()))
            .map(str::to_string),
        PoolKind::Anthropic | PoolKind::Agy | PoolKind::Gateway => None,
    }
}

/// Outcome of comparing a fresh login with the account being re-authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReauthIdentity {
    /// Same account: the new credential may replace the target's.
    Matches,
    /// A different account logged in.
    Mismatch,
    /// The login did not say who it is (no UUID / e-mail where one is needed).
    Unverifiable,
}

fn non_empty(v: Option<&str>) -> Option<&str> {
    v.map(str::trim).filter(|s| !s.is_empty())
}

/// The one re-auth identity rule: a target with an account UUID is matched by UUID only (an
/// e-mail never stands in for it); otherwise by e-mail, case-insensitively, against the
/// target's stored e-mail or — when that is blank — its name (accounts named by e-mail).
/// Blank values on either side count as absent. Codex has its own rule
/// ([`check_codex_identity`]).
pub fn check_reauth_identity(target: &AccountConfig, incoming: LoginIdentity<'_>) -> ReauthIdentity {
    if incoming.codex {
        return check_codex_identity(target, &incoming);
    }
    if let Some(want) = non_empty(target.account_uuid.as_deref()) {
        return match non_empty(incoming.account_uuid) {
            Some(got) if got == want || incoming.token_user.as_deref() == Some(want) => {
                ReauthIdentity::Matches
            }
            Some(_) => ReauthIdentity::Mismatch,
            None => ReauthIdentity::Unverifiable,
        };
    }
    let want = non_empty(target.email.as_deref()).unwrap_or_else(|| target.name.trim());
    match non_empty(incoming.email) {
        Some(got) if !want.is_empty() && got.eq_ignore_ascii_case(want) => ReauthIdentity::Matches,
        Some(_) => ReauthIdentity::Mismatch,
        None => ReauthIdentity::Unverifiable,
    }
}

/// A Codex account is one user in one ChatGPT workspace. Both sides' workspaces must agree, then
/// the users their tokens name; a side whose tokens name none is compared by e-mail, and without
/// one it cannot be told (a name is no proof: the workspace has other members).
fn check_codex_identity(target: &AccountConfig, incoming: &LoginIdentity<'_>) -> ReauthIdentity {
    let same = |matches: bool| if matches { ReauthIdentity::Matches } else { ReauthIdentity::Mismatch };
    let workspace = non_empty(target.account_uuid.as_deref()).or(non_empty(target.account_id.as_deref()));
    match (workspace, non_empty(incoming.account_uuid)) {
        (Some(want), Some(got)) if want != got => return ReauthIdentity::Mismatch,
        (Some(_), None) => return ReauthIdentity::Unverifiable,
        _ => {}
    }
    let stored_user = codex_token_user_id(
        target.id_token.as_deref(),
        target.access_token.as_deref().unwrap_or(""),
    );
    if let (Some(want), Some(got)) = (stored_user, incoming.token_user.as_deref()) {
        return same(want == got);
    }
    match (non_empty(target.email.as_deref()), non_empty(incoming.email)) {
        (Some(want), Some(got)) => same(want.eq_ignore_ascii_case(got)),
        _ => ReauthIdentity::Unverifiable,
    }
}

/// `true` only when [`check_reauth_identity`] proves the login is the target account.
pub fn reauth_identity_matches(target: &AccountConfig, incoming: LoginIdentity<'_>) -> bool {
    check_reauth_identity(target, incoming) == ReauthIdentity::Matches
}

/// The gate every re-authentication (CLI and GUI) passes before it replaces a credential: a
/// different account and a login that cannot be told are refused with their own message.
pub fn ensure_reauth_identity(target: &AccountConfig, input: &OAuthImportInput) -> anyhow::Result<()> {
    let name = &target.name;
    match check_reauth_identity(target, LoginIdentity::from(input)) {
        ReauthIdentity::Matches => Ok(()),
        ReauthIdentity::Mismatch => Err(anyhow::anyhow!(
            "로그인한 계정이 재인증 대상 \"{name}\"과 일치하지 않아 저장하지 않았습니다."
        )),
        ReauthIdentity::Unverifiable => Err(anyhow::anyhow!(
            "로그인한 계정이 재인증 대상 \"{name}\"과 같은 계정인지 확인할 수 없어 저장하지 않았습니다. 새 계정으로 추가하려면 로그인으로 진행하세요."
        )),
    }
}

// ── Service ownership ────────────────────────────────────────────────────

/// Whether two paths name the same file (canonical paths when both resolve, else literally).
pub fn same_config_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Whether the OS service with this definition is `config_path`'s to manage — the one rule for
/// install, uninstall, stop, restart and doctor. A definition that cannot be told is nobody's
/// (the label is per OS user, so it may be the real pool server of another `HOME`); with no
/// definition at all the label belongs to the default pool config it is installed for.
pub fn service_owns_config(
    definition: &ServiceDefinition,
    pool: PoolKind,
    default_config: &Path,
    config_path: &Path,
) -> bool {
    match definition {
        ServiceDefinition::Config(named) => same_config_path(named, config_path),
        ServiceDefinition::DefaultsIn(dir) => same_config_path(&pool_config_path(dir, pool), config_path),
        ServiceDefinition::Absent => same_config_path(default_config, config_path),
        ServiceDefinition::Unknown => false,
    }
}

/// The legacy services a config may act on: they are stopped and restarted as a group, so one it
/// does not own (another `HOME`'s) keeps all of them out.
pub fn owned_legacy(legacy: Vec<LegacyService>, owns: impl Fn(&str) -> bool) -> Vec<LegacyService> {
    if legacy.iter().all(|l| owns(&l.label)) {
        legacy
    } else {
        Vec::new()
    }
}

/// Why registering `label` for `config_path` must be refused: that service, or a legacy one the
/// install would retire for its port, runs another config (or cannot be told to run this one).
pub fn service_install_conflict<'a>(
    label: &'a str,
    legacy: impl IntoIterator<Item = &'a str>,
    pool: PoolKind,
    config_path: &Path,
    definition: impl Fn(&str) -> ServiceDefinition,
) -> Option<String> {
    std::iter::once(label).chain(legacy).find_map(|label| {
        let runs = match definition(label) {
            ServiceDefinition::Absent => return None,
            def if service_owns_config(&def, pool, config_path, config_path) => return None,
            ServiceDefinition::Config(named) => format!("다른 설정({})을 실행합니다", named.display()),
            ServiceDefinition::DefaultsIn(dir) => {
                format!("다른 설정({})을 실행합니다", pool_config_path(&dir, pool).display())
            }
            ServiceDefinition::Unknown => "어떤 설정을 실행하는지 확인할 수 없습니다".to_string(),
        };
        Some(format!(
            "이미 등록된 OS 서비스 {label}이(가) {runs}. 그 서비스를 건드리지 않았습니다 — 바꾸려면 먼저 그 설정에서 제거하세요."
        ))
    })
}

/// Measured facts about who owns a pool's local server. Install, [`plan_restart`],
/// [`plan_stop_service`] and [`plan_stop_legacy`] all derive their answers from this single input
/// via [`service_owns_server`] and [`legacy_owns_server`], so they can never disagree.
#[derive(Debug, Clone, Copy, Default)]
pub struct OwnershipFacts<'a> {
    /// The installed OS service / default legacy service serves this config path.
    pub owns_config: bool,
    /// Status of the managed OS service (`com.teamproxy.<pool>` / systemd / schtasks).
    pub service: Option<&'a ServiceStatus>,
    /// Legacy services (`com.hyeongsu.team*`) detected for this pool.
    pub legacy: &'a [LegacyService],
    /// Verified `.server.json` process PID, when a verified server is running.
    pub server_pid: Option<u32>,
    /// Measured supervision of the running verified server (`.server.json` or live env fallback).
    pub server_supervision: Option<ServerSupervision>,
    /// Whether `server_pid` runs in the OS service's process tree: it is the running service's PID
    /// or a descendant of it (a hand-written unit that starts the server through a shell wrapper),
    /// or it runs under the scripts of a Windows task, which reports no PID. `None` when the OS
    /// cannot tell.
    pub server_descends_from_service: Option<bool>,
    /// `true` when `server_pid` is a descendant of a running legacy service's PID
    /// (e.g. a shell wrapper launched by launchd).
    pub server_descends_from_legacy: bool,
}

/// Whether the OS service started the server that runs now — being registered is not enough: a
/// daemon may hold the port while the service keeps failing on it. The server runs in the service's
/// process tree, even when the service itself reads "not running" (an ended Windows task leaves
/// its script loop up); or the running service's pid is the server's. Where the OS tells neither,
/// when the running service runs this config (`owns_config`) and the server was not recorded as a
/// daemon of our own.
pub fn service_owns_server(facts: &OwnershipFacts<'_>) -> bool {
    let Some(service) = facts.service.filter(|s| s.installed) else {
        return false;
    };
    match (facts.server_descends_from_service, service.pid) {
        (Some(true), _) => true,
        _ if !service.running => false,
        (_, Some(svc)) => facts.server_pid == Some(svc),
        (Some(false), None) => false,
        (None, None) => facts.owns_config && facts.server_supervision != Some(ServerSupervision::DaemonChild),
    }
}

/// Whether `stop` goes through the service manager too: the service owns the server, or it runs
/// this config and would bring the pool back — it is running, or it has no process right now
/// while another server holds its port (it may be waiting for its next retry).
pub fn plan_stop_service(facts: &OwnershipFacts<'_>) -> bool {
    service_owns_server(facts)
        || (facts.owns_config
            && facts.service.is_some_and(|s| s.installed && (s.running || facts.server_pid.is_some())))
}

/// `true` when a running legacy service's own PID is directly the verified server's PID
/// (an unwrapped launchd job running `team<pool> server` directly).
fn legacy_direct_pid_match(facts: &OwnershipFacts<'_>) -> bool {
    facts.owns_config
        && facts.legacy.iter().any(|l| {
            l.running && matches!((l.pid, facts.server_pid), (Some(lp), Some(sp)) if lp == sp)
        })
}

/// Whether a legacy service (e.g. `com.hyeongsu.teamclaude`) owns this pool's server.
/// Legacy services run the default pool config, so a foreign config never touches them.
/// A running legacy service owns the server when:
/// - no verified server PID is recorded (or launchd did not report a PID),
/// - its PID equals `server_pid` (direct launchd job),
/// - `server_pid` descends from the legacy wrapper PID, or
/// - the running server proves external supervision (`ServerSupervision::Supervisor`, e.g.
///   `teamproxy-hc-server` launching `team<pool> server` inside an `hc` terminal with
///   `TEAMPROXY_SUPERVISED=1`, where the launchd wrapper PID differs from the server PID).
///
/// A loaded/on-disk but non-running legacy service owns the pool only while no verified server
/// runs; it never owns a running daemon or OS service.
pub fn legacy_owns_server(facts: &OwnershipFacts<'_>) -> bool {
    if !facts.owns_config {
        return false;
    }
    facts.legacy.iter().any(|l| match (l.running, l.pid, facts.server_pid) {
        (true, Some(lp), Some(sp)) => {
            lp == sp
                || facts.server_descends_from_legacy
                || facts.server_supervision == Some(ServerSupervision::Supervisor)
        }
        (true, _, _) => true,
        (false, _, None) => l.loaded || l.path.is_some(),
        (false, _, Some(_)) => false,
    })
}

/// Whether `stop` should bring loaded/running legacy services down for this session only (never
/// retiring them — that is install's job). Uses the exact same [`legacy_owns_server`] predicate
/// as [`plan_restart`], eliminating the asymmetry where a non-owning legacy service could be
/// booted out during a daemon restart.
pub fn plan_stop_legacy(facts: &OwnershipFacts<'_>) -> bool {
    legacy_owns_server(facts) && facts.legacy.iter().any(|l| l.loaded || l.running)
}

// ── Restart & sync ───────────────────────────────────────────────────────

/// How `restart` brings a pool server back — the same rule for the CLI and the GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartPlan {
    /// The installed and enabled OS service runs this config: restart it through the service
    /// manager (never spawn a stray daemon that would fight it for the port). A server it did not
    /// start ([`service_owns_server`]) is stopped first.
    Service(String),
    /// A direct legacy service owns the pool server (or owns an idle pool): kickstart it
    /// (its definition stays).
    Legacy,
    /// An external supervisor (e.g. `teamproxy-hc-server` under launchd where wrapper PID !=
    /// server PID, or a standalone `hc`/supervisord wrapper) supervises the running server:
    /// terminate the server so the supervisor brings a fresh one back — never boot out launchd
    /// and never replace it with an unsupervised daemon.
    Supervisor,
    /// Nothing owns it: stop whatever runs, then start a background daemon.
    Daemon,
}

/// Decide [`RestartPlan`] from the single [`OwnershipFacts`] snapshot.
pub fn plan_restart(facts: &OwnershipFacts<'_>) -> RestartPlan {
    let service = facts.service.filter(|s| s.installed && s.enabled);
    let service_owns = service_owns_server(facts);
    if let Some(st) = service.filter(|_| service_owns) {
        return RestartPlan::Service(st.label.clone());
    }
    // Before a service that does not run this server: its supervisor would bring it right back
    // onto the port the service needs.
    if facts.server_pid.is_some()
        && !service_owns
        && !legacy_direct_pid_match(facts)
        && (facts.server_supervision == Some(ServerSupervision::Supervisor)
            || facts.server_descends_from_legacy)
    {
        return RestartPlan::Supervisor;
    }
    if let Some(st) = service.filter(|_| facts.owns_config) {
        return RestartPlan::Service(st.label.clone());
    }
    if legacy_owns_server(facts) {
        return RestartPlan::Legacy;
    }
    RestartPlan::Daemon
}

/// Whether an external supervisor that teamproxy cannot stop runs the server: stopping the server
/// (to purge the pool, or to give its port to an OS service) would only bring it back. A legacy
/// service is not one — `stop` and install take it down themselves.
pub fn external_supervisor_owns_server(facts: &OwnershipFacts<'_>) -> bool {
    plan_restart(facts) == RestartPlan::Supervisor && !plan_stop_legacy(facts)
}

/// Why a pool server is being brought up — a `--port` / `--host` override is honoured differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchIntent {
    /// Nothing runs yet (`server --daemon`).
    Start,
    /// A server may run and is replaced (`restart`, a mode switch).
    Restart,
}

/// The one `--port` / `--host` override rule. An OS service or legacy service always binds the
/// address in its own definition, so only a background daemon can honour an override:
/// - no override: the owner plan as it is;
/// - starting with an override while no owning service/legacy is running: a [`RestartPlan::Daemon`]
///   (never a service that would come up on the configured port while the caller waits for the
///   override port, and never stopping an already-running service);
/// - starting with an override while an owning service/legacy IS already running, or restarting
///   a service/legacy-owned server with an override: refused (`Err(owner plan)`) — never stop a
///   running service or spawn a conflicting daemon on the same config.
pub fn plan_launch(
    plan: RestartPlan,
    has_override: bool,
    intent: LaunchIntent,
    owner_running: bool,
) -> Result<RestartPlan, RestartPlan> {
    match (plan, has_override, intent, owner_running) {
        (plan, false, _, _) => Ok(plan),
        (RestartPlan::Daemon, true, _, _) => Ok(RestartPlan::Daemon),
        (_, true, LaunchIntent::Start, false) => Ok(RestartPlan::Daemon),
        (owner, true, _, _) => Err(owner),
    }
}

/// Whether the server holding a pool's port is provably this config's, so it may be restarted:
/// its `.server.json` process passed the identity check (`verified_pid`), or the OS service that
/// runs this config (`owns_config`) is installed and running. Anything else holding the port is
/// never restarted (nor signalled) on its behalf.
pub fn owned_server_running(verified_pid: Option<u32>, service: Option<&ServiceStatus>, owns_config: bool) -> bool {
    verified_pid.is_some() || service.is_some_and(|s| owns_config && s.installed && s.running)
}

/// argv (after the binary) an OS service runs a pool server with. Shared by the CLI and GUI
/// installers so both stay covered by `real_lifecycle_invocations_are_never_refused`.
pub fn service_program_args(pool: PoolKind, cfg_path: &Path) -> Vec<String> {
    vec![
        pool.as_provider_str().to_string(),
        "server".to_string(),
        "--config".to_string(),
        cfg_path.to_string_lossy().to_string(),
    ]
}

/// What telling a running server about a config change achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    /// No local server is running: the change waits in the config file.
    NotRunning,
    /// The running server re-read the config (HTTP sync or SIGHUP).
    LiveReloaded,
    /// A server is running but could not be told (or only reads the change at startup).
    RestartRequired,
}

impl SyncOutcome {
    /// The `applied` value commands report (`config_only` | `live` | `restart_required`).
    pub fn applied_label(self) -> &'static str {
        match self {
            SyncOutcome::NotRunning => "config_only",
            SyncOutcome::LiveReloaded => "live",
            SyncOutcome::RestartRequired => "restart_required",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn legacy(path: bool, loaded: bool, running: bool, pid: Option<u32>) -> LegacyService {
        LegacyService {
            label: "com.hyeongsu.teamclaude".into(),
            path: path.then(|| PathBuf::from("/x/com.hyeongsu.teamclaude.plist")),
            loaded,
            running,
            pid,
        }
    }

    fn service(installed: bool, enabled: bool, running: bool, pid: Option<u32>) -> ServiceStatus {
        ServiceStatus {
            label: "teamproxy.claude".into(),
            installed,
            enabled,
            running,
            pid,
            detail: None,
            legacy: Vec::new(),
        }
    }

    #[test]
    fn multicall_needle_is_team_for_every_pool_and_matches_its_aliases() {
        for pool in PoolKind::ALL {
            let needle = multicall_command_needle(pool);
            assert_eq!(needle, "team", "{pool:?}");
            for (name, p) in MULTICALL_BIN_NAMES {
                if p.is_none_or(|p| p == pool) {
                    assert!(name.contains(&needle), "{name}");
                }
            }
        }
    }

    #[test]
    fn server_identity_trims_token_and_rejects_pid_zero() {
        let id = server_process_identity(PoolKind::Codex, 42, Some("  tok-1 ")).unwrap();
        assert_eq!(id.pid, 42);
        assert_eq!(id.start_token.as_deref(), Some("tok-1"));
        assert_eq!(id.command_contains.as_deref(), Some("team"));
        // An old record without a usable token is checked on the command line alone.
        assert_eq!(server_process_identity(PoolKind::Codex, 42, Some("   ")).unwrap().start_token, None);
        assert_eq!(server_process_identity(PoolKind::Codex, 42, None).unwrap().start_token, None);
        assert!(server_process_identity(PoolKind::Codex, 0, Some("tok")).is_none());
    }

    fn login<'a>(uuid: Option<&'a str>, email: Option<&'a str>) -> LoginIdentity<'a> {
        LoginIdentity { account_uuid: uuid, email, ..Default::default() }
    }

    #[test]
    fn reauth_identity_uses_uuid_then_stored_email_then_name() {
        let with_uuid = AccountConfig {
            name: "main".into(),
            account_uuid: Some("u-1".into()),
            email: Some("a@x.com".into()),
            ..Default::default()
        };
        assert!(reauth_identity_matches(&with_uuid, login(Some("u-1"), Some("other@x.com"))));
        assert!(reauth_identity_matches(&with_uuid, login(Some(" u-1 "), None)));
        assert_eq!(check_reauth_identity(&with_uuid, login(Some("u-2"), Some("a@x.com"))), ReauthIdentity::Mismatch);
        // A UUID target never falls back to e-mail.
        assert_eq!(check_reauth_identity(&with_uuid, login(None, Some("a@x.com"))), ReauthIdentity::Unverifiable);
        assert_eq!(check_reauth_identity(&with_uuid, login(Some(""), Some("a@x.com"))), ReauthIdentity::Unverifiable);

        let email_only = AccountConfig {
            name: "work".into(),
            email: Some("Bob@X.com".into()),
            ..Default::default()
        };
        assert!(reauth_identity_matches(&email_only, login(None, Some(" bob@x.com "))));
        assert!(!reauth_identity_matches(&email_only, login(None, Some("work"))));

        let named_by_email = AccountConfig { name: "c@x.com".into(), ..Default::default() };
        assert!(reauth_identity_matches(&named_by_email, login(Some("u-9"), Some("C@x.com"))));
        assert_eq!(check_reauth_identity(&named_by_email, login(None, None)), ReauthIdentity::Unverifiable);
        assert_eq!(check_reauth_identity(&named_by_email, login(None, Some("  "))), ReauthIdentity::Unverifiable);
    }

    #[test]
    fn reauth_blank_stored_email_falls_back_to_name_and_blank_uuid_is_absent() {
        let blank = AccountConfig {
            name: " d@x.com ".into(),
            account_uuid: Some("  ".into()),
            email: Some("   ".into()),
            ..Default::default()
        };
        assert!(reauth_identity_matches(&blank, login(None, Some("D@X.com"))));
        assert_eq!(check_reauth_identity(&blank, login(None, Some("e@x.com"))), ReauthIdentity::Mismatch);
        let nameless = AccountConfig { name: "  ".into(), ..Default::default() };
        assert!(!reauth_identity_matches(&nameless, login(None, Some("x@y.com"))));
    }

    #[test]
    fn reauth_identity_reads_oauth_import_input() {
        let target = AccountConfig { name: "n".into(), account_uuid: Some("u".into()), ..Default::default() };
        let input = OAuthImportInput {
            preferred_name: None,
            provider: PoolKind::Anthropic,
            source: "reauth".into(),
            account_uuid: Some("u".into()),
            account_id: None,
            email: None,
            team_id: None,
            plan_type: None,
            tier_id: None,
            project_id: None,
            access_token: "at".into(),
            refresh_token: None,
            id_token: None,
            expires_at: None,
        };
        assert!(reauth_identity_matches(&target, LoginIdentity::from(&input)));
    }

    #[test]
    fn chatgpt_reauth_needs_the_same_user_not_just_the_same_workspace() {
        let token = |user: &str| {
            crate::providers::test_support::fake_jwt(&serde_json::json!({
                "https://api.openai.com/auth": { "chatgpt_account_id": "ws-1", "chatgpt_user_id": user }
            }))
        };
        let target = AccountConfig {
            name: "alice".into(),
            account_uuid: Some("ws-1".into()),
            email: Some("a@x.com".into()),
            access_token: Some(token("user-a")),
            ..Default::default()
        };
        let login_of = |access_token: String, email: Option<&str>| OAuthImportInput {
            preferred_name: None,
            provider: PoolKind::Codex,
            source: "login".into(),
            account_uuid: Some("ws-1".into()),
            account_id: Some("ws-1".into()),
            email: email.map(str::to_string),
            team_id: None,
            plan_type: None,
            tier_id: None,
            project_id: None,
            access_token,
            refresh_token: None,
            id_token: None,
            expires_at: None,
        };
        let check = |target: &AccountConfig, input: &OAuthImportInput| check_reauth_identity(target, LoginIdentity::from(input));
        assert_eq!(check(&target, &login_of(token("user-b"), Some("b@x.com"))), ReauthIdentity::Mismatch);
        assert_eq!(check(&target, &login_of(token("user-a"), Some("a@new.com"))), ReauthIdentity::Matches);
        // A side whose tokens name no user is compared by e-mail …
        let old = AccountConfig { access_token: Some("opaque".into()), ..target.clone() };
        assert_eq!(check(&old, &login_of(token("user-a"), Some("A@x.com"))), ReauthIdentity::Matches);
        assert_eq!(check(&old, &login_of(token("user-b"), Some("b@x.com"))), ReauthIdentity::Mismatch);
        // … and without one there is no telling (its name is no proof).
        let bare = AccountConfig { name: "b@x.com".into(), email: None, ..old };
        assert_eq!(check(&bare, &login_of(token("user-b"), Some("b@x.com"))), ReauthIdentity::Unverifiable);
    }

    #[test]
    fn service_ownership_follows_config_and_pid() {
        let dir = tempfile::tempdir().unwrap();
        let default_cfg = dir.path().join("teamclaude.json");
        let other_cfg = dir.path().join("other.json");
        std::fs::write(&default_cfg, "{}").unwrap();
        std::fs::write(&other_cfg, "{}").unwrap();
        let owns = |def: &ServiceDefinition, cfg: &Path| service_owns_config(def, PoolKind::Anthropic, &default_cfg, cfg);
        assert!(owns(&ServiceDefinition::Absent, &default_cfg));
        assert!(!owns(&ServiceDefinition::Absent, &other_cfg));
        assert!(owns(&ServiceDefinition::Config(other_cfg.clone()), &other_cfg));
        // Same file through another spelling.
        let dotted = dir.path().join(".").join("teamclaude.json");
        assert!(owns(&ServiceDefinition::Absent, &dotted));
        // Another home's service is not this home's, though this config is this home's default.
        let real_home = ServiceDefinition::DefaultsIn(dir.path().join("real/.config"));
        assert!(!owns(&real_home, &default_cfg));
        assert!(!owns(&ServiceDefinition::Config(other_cfg.clone()), &default_cfg));
        assert!(owns(&ServiceDefinition::DefaultsIn(dir.path().to_path_buf()), &default_cfg));
        assert!(!owns(&ServiceDefinition::Unknown, &default_cfg));

        // Install refuses to take over (or retire a legacy) service it does not own.
        let conflict = |own: ServiceDefinition, legacy: ServiceDefinition| {
            service_install_conflict("own", ["old"], PoolKind::Anthropic, &default_cfg, |label| {
                if label == "own" { own.clone() } else { legacy.clone() }
            })
        };
        let ours = ServiceDefinition::Config(default_cfg.clone());
        assert_eq!(conflict(ServiceDefinition::Absent, ServiceDefinition::Absent), None);
        assert_eq!(conflict(ours.clone(), ServiceDefinition::DefaultsIn(dir.path().to_path_buf())), None);
        assert!(conflict(real_home.clone(), ours.clone()).unwrap().contains("own"));
        assert!(conflict(ours.clone(), real_home).unwrap().contains("old"));
        assert!(conflict(ServiceDefinition::Unknown, ours).unwrap().contains("확인할 수 없습니다"));

        let service_owns_server = |service: &ServiceStatus, server_pid: Option<u32>, owns_config: bool| {
            super::service_owns_server(&OwnershipFacts {
                owns_config,
                service: Some(service),
                server_pid,
                ..Default::default()
            })
        };
        assert!(service_owns_server(&service(true, true, true, Some(7)), Some(7), false));
        assert!(!service_owns_server(&service(true, true, true, Some(7)), Some(8), true));
        assert!(!service_owns_server(&service(true, true, true, Some(7)), None, true));
        assert!(service_owns_server(&service(true, true, true, None), Some(8), true));
        assert!(!service_owns_server(&service(true, true, true, None), Some(8), false));
        assert!(!service_owns_server(&service(true, true, false, Some(7)), Some(7), true));
        assert!(!service_owns_server(&service(false, false, true, Some(7)), Some(7), true));
    }

    #[test]
    fn stop_and_restart_share_one_legacy_ownership_rule() {
        let running = [legacy(true, true, true, Some(10))];
        let loaded_idle = [legacy(true, true, false, None)];
        let on_disk_only = [legacy(true, false, false, None)];

        // Direct PID match or idle loaded legacy: legacy owns it → stop brings it down.
        assert!(plan_stop_legacy(&OwnershipFacts {
            owns_config: true,
            legacy: &running,
            server_pid: Some(10),
            ..Default::default()
        }));
        assert!(plan_stop_legacy(&OwnershipFacts {
            owns_config: true,
            legacy: &loaded_idle,
            server_pid: None,
            ..Default::default()
        }));
        assert!(!plan_stop_legacy(&OwnershipFacts {
            owns_config: true,
            legacy: &on_disk_only,
            server_pid: None,
            ..Default::default()
        }));
        // Foreign config never touches legacy.
        assert!(!plan_stop_legacy(&OwnershipFacts {
            owns_config: false,
            legacy: &running,
            server_pid: Some(10),
            ..Default::default()
        }));
        assert!(!plan_stop_legacy(&OwnershipFacts {
            owns_config: true,
            legacy: &[],
            ..Default::default()
        }));

        // Symmetry check: when legacy does NOT own the running server (e.g. a daemon child or
        // an unrelated process while legacy is idle/different PID), BOTH legacy_owns_server and
        // plan_stop_legacy return false — stop never boots out a non-owning legacy service.
        let daemon_beside_loaded = OwnershipFacts {
            owns_config: true,
            legacy: &loaded_idle,
            server_pid: Some(99),
            server_supervision: Some(ServerSupervision::DaemonChild),
            ..Default::default()
        };
        assert!(!legacy_owns_server(&daemon_beside_loaded));
        assert!(!plan_stop_legacy(&daemon_beside_loaded));
        assert_eq!(plan_restart(&daemon_beside_loaded), RestartPlan::Daemon);

        let daemon_beside_other_pid = OwnershipFacts {
            owns_config: true,
            legacy: &running,
            server_pid: Some(99),
            server_supervision: Some(ServerSupervision::DaemonChild),
            ..Default::default()
        };
        assert!(!legacy_owns_server(&daemon_beside_other_pid));
        assert!(!plan_stop_legacy(&daemon_beside_other_pid));
        assert_eq!(plan_restart(&daemon_beside_other_pid), RestartPlan::Daemon);

        // Wrapper launchd (PID 10 != server PID 99) supervising via teamproxy-hc-server
        // (TEAMPROXY_SUPERVISED=1) or direct descendant: recognized as owned AND supervised.
        let wrapped_hc = OwnershipFacts {
            owns_config: true,
            legacy: &running,
            server_pid: Some(99),
            server_supervision: Some(ServerSupervision::Supervisor),
            ..Default::default()
        };
        assert!(legacy_owns_server(&wrapped_hc));
        assert!(plan_stop_legacy(&wrapped_hc));
        assert_eq!(plan_restart(&wrapped_hc), RestartPlan::Supervisor);

        let wrapped_descendant = OwnershipFacts {
            owns_config: true,
            legacy: &running,
            server_pid: Some(99),
            server_descends_from_legacy: true,
            ..Default::default()
        };
        assert!(legacy_owns_server(&wrapped_descendant));
        assert!(plan_stop_legacy(&wrapped_descendant));
        assert_eq!(plan_restart(&wrapped_descendant), RestartPlan::Supervisor);
    }

    #[test]
    fn restart_plan_prefers_enabled_service_then_supervisor_then_legacy_then_daemon() {
        let svc = service(true, true, true, Some(5));
        let running_legacy = [legacy(true, true, true, Some(77))];
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: true,
                service: Some(&svc),
                legacy: &running_legacy,
                server_pid: Some(77),
                ..Default::default()
            }),
            RestartPlan::Service("teamproxy.claude".into())
        );
        // A disabled service (e.g. a Windows task in the Disabled state) cannot be restarted.
        let disabled = service(true, false, false, None);
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: true,
                service: Some(&disabled),
                ..Default::default()
            }),
            RestartPlan::Daemon
        );
        // Direct launchd job (lp == sp): Legacy kickstart.
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: true,
                legacy: &running_legacy,
                server_pid: Some(77),
                server_supervision: Some(ServerSupervision::Supervisor),
                ..Default::default()
            }),
            RestartPlan::Legacy
        );
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: true,
                legacy: &running_legacy,
                server_pid: None,
                ..Default::default()
            }),
            RestartPlan::Legacy
        );
        // Standalone supervisor (e.g. hc terminal under a non-legacy label): Supervisor plan.
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: true,
                server_pid: Some(88),
                server_supervision: Some(ServerSupervision::Supervisor),
                ..Default::default()
            }),
            RestartPlan::Supervisor
        );
        // A running legacy service whose pid is not the verified server's (and server is not
        // supervised nor a descendant) does not own it.
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: true,
                legacy: &running_legacy,
                server_pid: Some(78),
                ..Default::default()
            }),
            RestartPlan::Daemon
        );
        // A loaded or only-defined legacy service is kickstarted while no other server runs…
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: true,
                legacy: &[legacy(true, true, false, None)],
                server_pid: None,
                ..Default::default()
            }),
            RestartPlan::Legacy
        );
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: true,
                legacy: &[legacy(true, false, false, None)],
                server_pid: None,
                ..Default::default()
            }),
            RestartPlan::Legacy
        );
        // …but never replaces a verified server it does not run.
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: true,
                legacy: &[legacy(true, true, false, None)],
                server_pid: Some(9),
                ..Default::default()
            }),
            RestartPlan::Daemon
        );
        assert_eq!(plan_restart(&OwnershipFacts { owns_config: true, ..Default::default() }), RestartPlan::Daemon);
        // Foreign config: neither the service nor the legacy owns it.
        assert_eq!(
            plan_restart(&OwnershipFacts {
                owns_config: false,
                service: Some(&svc),
                legacy: &running_legacy,
                server_pid: Some(77),
                ..Default::default()
            }),
            RestartPlan::Daemon
        );
    }

    /// Registered is not owning: only a server the service started is the service's.
    #[test]
    fn a_registered_service_owns_only_the_server_it_started() {
        let label = || RestartPlan::Service("teamproxy.claude".into());
        let stopped = service(true, true, false, None);
        let retrying = service(true, true, true, Some(5));
        let task = service(true, true, true, None);
        let beside = |service, supervision| OwnershipFacts {
            owns_config: true,
            service: Some(service),
            server_pid: Some(99),
            server_supervision: Some(supervision),
            ..Default::default()
        };
        // A daemon beside it: restart still ends at the service, stop takes the service down too.
        for svc in [&stopped, &retrying, &task] {
            let daemon = beside(svc, ServerSupervision::DaemonChild);
            assert!(!service_owns_server(&daemon), "{svc:?}");
            assert_eq!(plan_restart(&daemon), label(), "{svc:?}");
            assert!(plan_stop_service(&daemon), "{svc:?}");
            let theirs = OwnershipFacts { owns_config: false, ..daemon };
            assert_eq!(plan_restart(&theirs), RestartPlan::Daemon, "{svc:?}");
            assert!(!plan_stop_service(&theirs), "{svc:?}");
        }
        // An external supervisor's server beside it stays that supervisor's.
        for svc in [&stopped, &retrying] {
            let supervised = beside(svc, ServerSupervision::Supervisor);
            assert_eq!(plan_restart(&supervised), RestartPlan::Supervisor, "{svc:?}");
            assert!(external_supervisor_owns_server(&supervised), "{svc:?}");
        }
        // The service's own server, though its record says "supervised" as well: direct, behind a
        // wrapper, or of a task whose pid the OS does not tell.
        let own = service(true, true, true, Some(99));
        let wrapped =
            OwnershipFacts { server_descends_from_service: Some(true), ..beside(&retrying, ServerSupervision::Supervisor) };
        for owned in [beside(&own, ServerSupervision::Supervisor), wrapped, beside(&task, ServerSupervision::Supervisor)] {
            assert!(service_owns_server(&owned), "{owned:?}");
            assert_eq!(plan_restart(&owned), label(), "{owned:?}");
            assert!(plan_stop_service(&owned) && !external_supervisor_owns_server(&owned), "{owned:?}");
        }
        // A Windows task that was ended reads "not running" while its script loop keeps the server
        // up: still the service's.
        let ended = OwnershipFacts {
            server_descends_from_service: Some(true),
            ..beside(&stopped, ServerSupervision::Supervisor)
        };
        assert!(service_owns_server(&ended));
        assert_eq!(plan_restart(&ended), label());
        assert!(plan_stop_service(&ended) && !external_supervisor_owns_server(&ended));
        // A server outside a running task's process tree is not the task's, whatever it is.
        let from_a_terminal = OwnershipFacts {
            server_supervision: None,
            server_descends_from_service: Some(false),
            ..beside(&task, ServerSupervision::Supervisor)
        };
        assert!(!service_owns_server(&from_a_terminal));
        assert_eq!(plan_restart(&from_a_terminal), label());
        assert!(plan_stop_service(&from_a_terminal));
        let theirs =
            OwnershipFacts { server_supervision: Some(ServerSupervision::Supervisor), ..from_a_terminal };
        assert_eq!(plan_restart(&theirs), RestartPlan::Supervisor);
        assert!(external_supervisor_owns_server(&theirs));
        // Nothing runs: an idle service is left as it is.
        assert!(!plan_stop_service(&OwnershipFacts { owns_config: true, service: Some(&stopped), ..Default::default() }));
    }

    #[test]
    fn port_override_runs_a_daemon_on_start_and_is_refused_for_a_service_or_supervisor_restart() {
        let svc = RestartPlan::Service("teamproxy.claude".into());
        // No override: the owner plan, whatever the intent or running state.
        for intent in [LaunchIntent::Start, LaunchIntent::Restart] {
            for running in [false, true] {
                assert_eq!(plan_launch(svc.clone(), false, intent, running), Ok(svc.clone()));
                assert_eq!(plan_launch(RestartPlan::Legacy, false, intent, running), Ok(RestartPlan::Legacy));
                assert_eq!(plan_launch(RestartPlan::Supervisor, false, intent, running), Ok(RestartPlan::Supervisor));
                assert_eq!(plan_launch(RestartPlan::Daemon, true, intent, running), Ok(RestartPlan::Daemon));
            }
        }
        // Start + override while the owning service/legacy is stopped: run a daemon beside it.
        assert_eq!(plan_launch(svc.clone(), true, LaunchIntent::Start, false), Ok(RestartPlan::Daemon));
        assert_eq!(plan_launch(RestartPlan::Legacy, true, LaunchIntent::Start, false), Ok(RestartPlan::Daemon));
        // Start + override while the owning service/legacy/supervisor is already running: refused (never stop it).
        assert_eq!(plan_launch(svc.clone(), true, LaunchIntent::Start, true), Err(svc.clone()));
        assert_eq!(plan_launch(RestartPlan::Legacy, true, LaunchIntent::Start, true), Err(RestartPlan::Legacy));
        assert_eq!(plan_launch(RestartPlan::Supervisor, true, LaunchIntent::Start, true), Err(RestartPlan::Supervisor));
        // Restart + override of a service/legacy/supervisor-owned server: refused, naming the owner.
        for running in [false, true] {
            assert_eq!(plan_launch(svc.clone(), true, LaunchIntent::Restart, running), Err(svc.clone()));
            assert_eq!(plan_launch(RestartPlan::Legacy, true, LaunchIntent::Restart, running), Err(RestartPlan::Legacy));
            assert_eq!(
                plan_launch(RestartPlan::Supervisor, true, LaunchIntent::Restart, running),
                Err(RestartPlan::Supervisor)
            );
        }
    }

    #[test]
    fn only_a_verified_process_or_the_owning_running_service_may_be_restarted() {
        assert!(owned_server_running(Some(4), None, false));
        let up = service(true, true, true, None);
        assert!(owned_server_running(None, Some(&up), true));
        // The service runs another config, is stopped, or is not installed: not ours.
        assert!(!owned_server_running(None, Some(&up), false));
        assert!(!owned_server_running(None, Some(&service(true, true, false, None)), true));
        assert!(!owned_server_running(None, Some(&service(false, false, true, None)), true));
        assert!(!owned_server_running(None, None, true));
    }

    #[test]
    fn sync_outcome_labels_match_cli_contract() {
        assert_eq!(SyncOutcome::NotRunning.applied_label(), "config_only");
        assert_eq!(SyncOutcome::LiveReloaded.applied_label(), "live");
        assert_eq!(SyncOutcome::RestartRequired.applied_label(), "restart_required");
    }

    #[test]
    fn service_program_args_matches_every_pool_provider_and_config_flag() {
        let cfg = PathBuf::from("/tmp/pool.json");
        for pool in PoolKind::ALL {
            assert_eq!(
                service_program_args(pool, &cfg),
                vec![
                    pool.as_provider_str().to_string(),
                    "server".to_string(),
                    "--config".to_string(),
                    "/tmp/pool.json".to_string(),
                ]
            );
        }
    }
}
