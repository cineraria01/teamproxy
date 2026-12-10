//! Shared server-lifecycle rules for the CLI and the GUI — the one place that decides
//! which process is a teamproxy server, whether a fresh login is the account being
//! re-authenticated, and how a pool server is restarted or told about a config change.
//!
//! Pure logic only (no OS calls, no sockets): `teamproxy_server::lifecycle` feeds it the facts
//! it gathers from the OS (`teamproxy-platform`) and acts on the decision.

use crate::config::{AccountConfig, OAuthImportInput, PoolKind};
use std::path::Path;
use teamproxy_platform::{LegacyService, ProcessIdentity, ServiceStatus};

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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoginIdentity<'a> {
    pub account_uuid: Option<&'a str>,
    pub email: Option<&'a str>,
}

impl<'a> From<&'a OAuthImportInput> for LoginIdentity<'a> {
    fn from(input: &'a OAuthImportInput) -> Self {
        Self {
            account_uuid: input.account_uuid.as_deref(),
            email: input.email.as_deref(),
        }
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
/// Blank values on either side count as absent.
pub fn check_reauth_identity(target: &AccountConfig, incoming: LoginIdentity<'_>) -> ReauthIdentity {
    if let Some(want) = non_empty(target.account_uuid.as_deref()) {
        return match non_empty(incoming.account_uuid) {
            Some(got) if got == want => ReauthIdentity::Matches,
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

/// `true` only when [`check_reauth_identity`] proves the login is the target account.
pub fn reauth_identity_matches(target: &AccountConfig, incoming: LoginIdentity<'_>) -> bool {
    check_reauth_identity(target, incoming) == ReauthIdentity::Matches
}

// ── Service ownership ────────────────────────────────────────────────────

/// Whether two paths name the same file (canonical paths when both resolve, else literally).
pub fn same_config_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Whether the installed OS service runs `config_path`: the config its definition names
/// (`TEAMCLAUDE_CONFIG`) when known, otherwise the default pool config it is installed with.
pub fn service_owns_config(
    service_config: Option<&Path>,
    default_config: &Path,
    config_path: &Path,
) -> bool {
    same_config_path(service_config.unwrap_or(default_config), config_path)
}

/// Whether the OS service manager owns the running server (so it must be stopped through the
/// service manager — signalling the pid would just get it respawned): the service is installed
/// and running, and its pid is the server's pid; where the OS reports no service pid, when the
/// service runs this config (`owns_config`).
pub fn service_owns_server(service: &ServiceStatus, server_pid: Option<u32>, owns_config: bool) -> bool {
    if !(service.installed && service.running) {
        return false;
    }
    match (service.pid, server_pid) {
        (Some(svc), Some(srv)) => svc == srv,
        (Some(_), None) => false,
        (None, _) => owns_config,
    }
}

/// Whether a legacy service (e.g. `com.hyeongsu.teamclaude`) serves this pool's config.
/// Legacy services run the default pool config, so a foreign config never touches them. A
/// running legacy service owns the server unless a verified server with another pid is
/// recorded; an idle one (loaded, or only defined on disk) owns the pool while no other server
/// is recorded.
pub fn legacy_owns_server(owns_config: bool, legacy: &[LegacyService], server_pid: Option<u32>) -> bool {
    owns_config
        && legacy.iter().any(|l| match (l.running, l.pid, server_pid) {
            (true, Some(lp), Some(sp)) => lp == sp,
            (true, _, _) => true,
            (false, _, None) => l.loaded || l.path.is_some(),
            (false, _, Some(_)) => false,
        })
}

/// `stop` brings loaded legacy services down for this session only (never retires them — that
/// is install's job), and only for the config they serve.
pub fn plan_stop_legacy(owns_config: bool, legacy: &[LegacyService]) -> bool {
    owns_config && legacy.iter().any(|l| l.loaded || l.running)
}

// ── Restart & sync ───────────────────────────────────────────────────────

/// How `restart` brings a pool server back — the same rule for the CLI and the GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartPlan {
    /// The installed and enabled OS service runs this config: restart it through the service
    /// manager (never spawn a stray daemon that would fight it for the port).
    Service(String),
    /// A legacy service owns the pool server: kickstart it (its definition stays).
    Legacy,
    /// Nothing owns it: stop whatever runs, then start a background daemon.
    Daemon,
}

/// Decide [`RestartPlan`]. `owns_config`: the OS service runs this config
/// ([`service_owns_config`]); `service`: the OS service status, if it could be read;
/// `server_pid`: the verified `.server.json` process, if any.
pub fn plan_restart(
    owns_config: bool,
    service: Option<&ServiceStatus>,
    legacy: &[LegacyService],
    server_pid: Option<u32>,
) -> RestartPlan {
    match service {
        Some(st) if owns_config && st.installed && st.enabled => RestartPlan::Service(st.label.clone()),
        _ if legacy_owns_server(owns_config, legacy, server_pid) => RestartPlan::Legacy,
        _ => RestartPlan::Daemon,
    }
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
        LoginIdentity { account_uuid: uuid, email }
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
    fn service_ownership_follows_config_and_pid() {
        let dir = tempfile::tempdir().unwrap();
        let default_cfg = dir.path().join("teamclaude.json");
        let other_cfg = dir.path().join("other.json");
        std::fs::write(&default_cfg, "{}").unwrap();
        std::fs::write(&other_cfg, "{}").unwrap();
        assert!(service_owns_config(None, &default_cfg, &default_cfg));
        assert!(!service_owns_config(None, &default_cfg, &other_cfg));
        assert!(service_owns_config(Some(&other_cfg), &default_cfg, &other_cfg));
        // Same file through another spelling.
        let dotted = dir.path().join(".").join("teamclaude.json");
        assert!(service_owns_config(None, &default_cfg, &dotted));

        assert!(service_owns_server(&service(true, true, true, Some(7)), Some(7), false));
        assert!(!service_owns_server(&service(true, true, true, Some(7)), Some(8), true));
        assert!(!service_owns_server(&service(true, true, true, Some(7)), None, true));
        assert!(service_owns_server(&service(true, true, true, None), Some(8), true));
        assert!(!service_owns_server(&service(true, true, true, None), Some(8), false));
        assert!(!service_owns_server(&service(true, true, false, Some(7)), Some(7), true));
        assert!(!service_owns_server(&service(false, false, true, Some(7)), Some(7), true));
    }

    #[test]
    fn stop_takes_legacy_down_for_the_session_and_never_for_foreign_configs() {
        assert!(plan_stop_legacy(true, &[legacy(true, true, true, Some(1))]));
        assert!(plan_stop_legacy(true, &[legacy(true, true, false, None)]));
        assert!(!plan_stop_legacy(true, &[legacy(true, false, false, None)]));
        assert!(!plan_stop_legacy(false, &[legacy(true, true, true, Some(1))]));
        assert!(!plan_stop_legacy(true, &[]));
    }

    #[test]
    fn restart_plan_prefers_enabled_service_then_legacy_owner_then_daemon() {
        let svc = service(true, true, true, Some(5));
        let running_legacy = [legacy(true, true, true, Some(77))];
        assert_eq!(
            plan_restart(true, Some(&svc), &running_legacy, Some(77)),
            RestartPlan::Service("teamproxy.claude".into())
        );
        // A disabled service (e.g. a Windows task in the Disabled state) cannot be restarted.
        let disabled = service(true, false, false, None);
        assert_eq!(plan_restart(true, Some(&disabled), &[], None), RestartPlan::Daemon);
        assert_eq!(plan_restart(true, None, &running_legacy, Some(77)), RestartPlan::Legacy);
        assert_eq!(plan_restart(true, None, &running_legacy, None), RestartPlan::Legacy);
        // A running legacy service whose pid is not the verified server's does not own it.
        assert_eq!(plan_restart(true, None, &running_legacy, Some(78)), RestartPlan::Daemon);
        // A loaded or only-defined legacy service is kickstarted while no other server runs…
        assert_eq!(plan_restart(true, None, &[legacy(true, true, false, None)], None), RestartPlan::Legacy);
        assert_eq!(plan_restart(true, None, &[legacy(true, false, false, None)], None), RestartPlan::Legacy);
        // …but never replaces a verified server it does not run.
        assert_eq!(plan_restart(true, None, &[legacy(true, true, false, None)], Some(9)), RestartPlan::Daemon);
        assert_eq!(plan_restart(true, None, &[], None), RestartPlan::Daemon);
        // Foreign config: neither the service nor the legacy owns it.
        assert_eq!(plan_restart(false, Some(&svc), &running_legacy, Some(77)), RestartPlan::Daemon);
    }

    #[test]
    fn port_override_runs_a_daemon_on_start_and_is_refused_for_a_service_restart() {
        let svc = RestartPlan::Service("teamproxy.claude".into());
        // No override: the owner plan, whatever the intent or running state.
        for intent in [LaunchIntent::Start, LaunchIntent::Restart] {
            for running in [false, true] {
                assert_eq!(plan_launch(svc.clone(), false, intent, running), Ok(svc.clone()));
                assert_eq!(plan_launch(RestartPlan::Legacy, false, intent, running), Ok(RestartPlan::Legacy));
                assert_eq!(plan_launch(RestartPlan::Daemon, true, intent, running), Ok(RestartPlan::Daemon));
            }
        }
        // Start + override while the owning service/legacy is stopped: run a daemon beside it.
        assert_eq!(plan_launch(svc.clone(), true, LaunchIntent::Start, false), Ok(RestartPlan::Daemon));
        assert_eq!(plan_launch(RestartPlan::Legacy, true, LaunchIntent::Start, false), Ok(RestartPlan::Daemon));
        // Start + override while the owning service/legacy is already running: refused (never stop it).
        assert_eq!(plan_launch(svc.clone(), true, LaunchIntent::Start, true), Err(svc.clone()));
        assert_eq!(plan_launch(RestartPlan::Legacy, true, LaunchIntent::Start, true), Err(RestartPlan::Legacy));
        // Restart + override of a service/legacy-owned server: refused, naming the owner.
        for running in [false, true] {
            assert_eq!(plan_launch(svc.clone(), true, LaunchIntent::Restart, running), Err(svc.clone()));
            assert_eq!(plan_launch(RestartPlan::Legacy, true, LaunchIntent::Restart, running), Err(RestartPlan::Legacy));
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
}
