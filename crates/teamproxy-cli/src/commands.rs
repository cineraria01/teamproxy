//! Multicall pool detection and full CLI command implementations for teamproxy.

use crate::statusline::{
    fetch_local_pool_status, fit_pool, probe_running_server, render_pool_table,
    run_mcp_statusline_server,
};
use anyhow::{anyhow, Result};
use http::Method;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use teamproxy_core::app_json::{
    account_views, format_login_auth_url, format_login_done_err, format_login_done_ok,
    format_login_waiting,
};
use teamproxy_core::byok::{
    clear_shared_byok_basic_auth, disable_byok, enable_byok, ensure_shared_byok_config,
    format_byok_base_url, get_shared_byok_path, normalize_byok_config_with_shared,
    rotate_byok_key, rotate_shared_byok_key, set_shared_byok_basic_auth, SHARED_BYOK_ENV_VAR,
    SHARED_BYOK_FILENAME,
};
use teamproxy_core::codex_session::is_codex_session_id;
use teamproxy_core::config::{
    atomic_config_update, clear_server_state, get_config_path, get_quota_cache_path,
    get_server_state_path, load_config, load_or_create_config, now_ms, plan_oauth_import,
    pool_config_mismatch, pool_config_path, read_server_state, AccountConfig, OAuthImportInput,
    PoolKind, RemoteClientConfig, RemoteConfig, TeamProxyConfig,
};
use teamproxy_core::providers::agy::{
    build_agy_run_env, login_agy_oauth, parse_agy_credentials, parse_agy_stored_login,
    read_agy_keychain_login, resolve_agy_bin, resolve_agy_oauth_client,
};
use teamproxy_core::providers::enrich::enrich_oauth_input as core_enrich_oauth_input;
use teamproxy_core::providers::anthropic::{
    fetch_profile, import_credentials as import_claude_credentials, login_anthropic_oauth,
};
use teamproxy_core::providers::codex::{
    assert_safe_codex_args, build_codex_proxy_args, import_codex_credentials,
    resolve_codex_cli_bin, revoke_codex_refresh_token, CodexCredentials,
};
use teamproxy_core::providers::cursor::{
    build_cursor_run_env, login_cursor_browser, read_cursor_local_login, resolve_cursor_bin,
};
use teamproxy_core::providers::gateway::{
    build_gateway_run_env, resolve_account_base_url, GatewayPreset,
};
use teamproxy_core::providers::grok::{
    build_grok_run_env, login_grok_device, read_grok_auth_file, resolve_grok_bin,
};
use teamproxy_core::subscription::{
    apply_subscription_cancellation, cancellation_ends_at, selector_matches,
};
use teamproxy_core::tls::build_http_client;
use teamproxy_platform::{
    create_multicall_link, default_bin_dir, default_config_dir, default_log_dir,
    default_tailscale_bin, detect_legacy_services, is_process_alive, open_browser,
    remove_multicall_link, resolve_binary_in_path, restart_legacy_services, retire_legacy_services,
    send_sighup, service_install, service_restart, service_status, service_stop,
    service_uninstall, stop_legacy_services,
    terminate_verified_process, write_atomic_file, LegacyService, ProcessIdentity, ServiceConfig,
};
use teamproxy_server::remote::{
    apply_account_action_to_config, new_remote_token, normalize_client_url, parse_priority,
    remote_call, start_remote_relay, start_remote_relay_on_port, tied_with, valid_remote_token,
};
use teamproxy_server::{start_proxy_server, TEAMPROXY_VERSION};

/// Multicall pool resolution from `argv[0]`, optional prefix in `argv[1]`, and `TEAMCLAUDE_PROVIDER`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedInvocation {
    pub pool: PoolKind,
    pub dedicated_mode: Option<PoolKind>,
    pub invoked_as_pool_alias: bool,
    pub args: Vec<String>,
}

/// Every `argv[0]` name the multicall binary answers to, with the pool a pool alias pins.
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

/// Text every multicall name shares (their common prefix), so a server's command line can be
/// verified whichever alias started it (`teamclaude server`, `teamproxy claude server`, …).
pub fn multicall_command_needle() -> String {
    let mut names = MULTICALL_BIN_NAMES.iter().map(|(n, _)| *n);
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

/// The pool an `argv[1]` pool prefix names: a pool name (`claude`, `anthropic`, `codex`, …,
/// including the `pool_key` / provider strings daemon and service children are started with)
/// or a multicall alias name (`teamclaude`, …).
fn pool_prefix(arg: &str) -> Option<PoolKind> {
    let lower = arg.to_ascii_lowercase();
    let named = match lower.as_str() {
        "claude" | "anthropic" => Some(PoolKind::Anthropic),
        "codex" => Some(PoolKind::Codex),
        "agy" => Some(PoolKind::Agy),
        "grok" => Some(PoolKind::Grok),
        "cursor" | "build" => Some(PoolKind::Cursor),
        "gateway" | "gw" => Some(PoolKind::Gateway),
        _ => None,
    };
    named.or_else(|| {
        MULTICALL_BIN_NAMES
            .iter()
            .find(|(name, _)| *name == lower)
            .and_then(|(_, pool)| *pool)
    })
}

/// Contract with the processes teamproxy starts itself: a daemon child
/// ([`ServerOverrides::daemon_child_args`]) and an OS service ([`service_program_args`]) run
/// `<current exe> <pool> server …`. Whatever name that exe has (`teamproxy`, or an alias such
/// as `teamclaude`), this resolves back to the same pool and the `server` command.
pub fn resolve_multicall(argv: &[String]) -> ResolvedInvocation {
    let bin_stem = argv
        .first()
        .and_then(|a| Path::new(a).file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("teamproxy")
        .to_ascii_lowercase();

    let from_bin = MULTICALL_BIN_NAMES
        .iter()
        .find(|(name, _)| *name == bin_stem)
        .and_then(|(_, pool)| *pool);

    let mut rest: Vec<String> = argv.iter().skip(1).cloned().collect();
    let mut from_prefix = None;
    if let Some(prefix_pool) = rest.first().and_then(|a| pool_prefix(a)) {
        match from_bin {
            // Generic `teamproxy <pool> …`: the prefix picks the pool.
            None => {
                from_prefix = Some(prefix_pool);
                rest.remove(0);
            }
            // `teamclaude claude …` / `teamclaude anthropic …`: a redundant prefix for the
            // alias's own pool is dropped. Daemon children and OS services are started as
            // `<exe> <pool> server …`, and on macOS `current_exe()` may still be the alias
            // symlink (older service definitions certainly are).
            Some(bin_pool) if bin_pool == prefix_pool => {
                rest.remove(0);
            }
            // Another pool's name after an alias is a command/argument, never a re-route.
            Some(_) => {}
        }
    }

    let from_env = std::env::var("TEAMCLAUDE_PROVIDER")
        .ok()
        .and_then(|v| PoolKind::from_str_loose(&v));

    let pool = from_prefix
        .or(from_bin)
        .or(from_env)
        .unwrap_or(PoolKind::Anthropic);
    let dedicated_mode = pool.is_dedicated().then_some(pool);

    ResolvedInvocation {
        pool,
        dedicated_mode,
        invoked_as_pool_alias: from_bin.is_some() || from_prefix.is_some(),
        args: rest,
    }
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    for (i, a) in args.iter().enumerate() {
        if a == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(val) = a.strip_prefix(&format!("{flag}=")) {
            return Some(val.to_string());
        }
    }
    None
}

/// Every value of a repeatable flag (`--header A --header B`, `--header=A`), before any `--`.
fn flag_values(args: &[String], flag: &str) -> Vec<String> {
    let head = match args.iter().position(|a| a == "--") {
        Some(idx) => &args[..idx],
        None => args,
    };
    let prefix = format!("{flag}=");
    let mut out = Vec::new();
    let mut i = 0;
    while i < head.len() {
        if head[i] == flag {
            if let Some(v) = head.get(i + 1) {
                out.push(v.clone());
            }
            i += 2;
            continue;
        }
        if let Some(v) = head[i].strip_prefix(&prefix) {
            out.push(v.to_string());
        }
        i += 1;
    }
    out
}

/// A negative number (`-1`, `-2.5`) is a value, not a flag.
fn is_negative_number(arg: &str) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|rest| !rest.is_empty() && rest.parse::<f64>().is_ok())
}

/// Positional arguments: flags (and the values of `value_flags`) are skipped only before `--`;
/// everything after `--` is positional, and negative numbers (`priority x -1`) are kept.
pub fn positional_args(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut after_sep = false;
    for a in args {
        if after_sep {
            out.push(a.clone());
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--" {
            after_sep = true;
            continue;
        }
        if value_flags.iter().any(|f| a == f) {
            skip_next = true;
            continue;
        }
        if a.starts_with('-') && !is_negative_number(a) {
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn emit_json_err(code: &str, message: &str) -> i32 {
    println!(
        "{}",
        json!({ "ok": false, "error": code, "message": message })
    );
    1
}

fn flag_value_before_sep(args: &[String], flag: &str) -> Option<String> {
    let head = match args.iter().position(|a| a == "--") {
        Some(idx) => &args[..idx],
        None => args,
    };
    flag_value(head, flag)
}

/// Top-level CLI execution returning process exit code.
pub async fn dispatch(argv: &[String]) -> i32 {
    let inv = resolve_multicall(argv);
    let (cmd, sub_args): (&str, &[String]) = match inv.args.first().map(String::as_str) {
        None => {
            if inv.invoked_as_pool_alias {
                ("run", &[][..])
            } else {
                ("server", &[][..])
            }
        }
        // Keep the `--` so `run` knows everything after it belongs to the pool CLI
        // (`teamclaude -- --config x` must not read `--config` as teamproxy's own flag).
        Some("--") => ("run", &inv.args[..]),
        Some(first)
            if first.starts_with('-')
                && !matches!(first, "-h" | "--help" | "-V" | "--version") =>
        {
            ("run", &inv.args[..])
        }
        Some(first) => (first, &inv.args[1..]),
    };

    if matches!(cmd, "-h" | "--help" | "help") {
        print_help(inv.pool);
        return 0;
    }
    if matches!(cmd, "-V" | "--version" | "version") {
        println!("teamproxy {TEAMPROXY_VERSION}");
        return 0;
    }

    // Subcommands that do not bind to a single pool config file.
    if cmd == "install" {
        return cmd_install(sub_args).await;
    }
    if cmd == "uninstall" {
        return cmd_uninstall(sub_args);
    }
    if cmd == "gui" {
        return cmd_gui(sub_args);
    }
    if cmd == "statusline" {
        return cmd_statusline(inv.pool, sub_args).await;
    }

    let config_path = flag_value_before_sep(sub_args, "--config")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(|| get_config_path(Some(inv.pool)));

    // Enforce dedicated pool vs config provider agreement before running any command.
    let on_disk = match load_config(&config_path) {
        Ok(c) => c,
        Err(e) => {
            if has_flag(sub_args, "--json") {
                return emit_json_err("config_error", &e.to_string());
            }
            eprintln!("설정을 읽지 못했습니다({}): {e}", config_path.display());
            return 1;
        }
    };
    if pool_config_mismatch(
        on_disk.as_ref().and_then(|c| c.provider.as_deref()),
        inv.dedicated_mode,
        on_disk.is_some(),
    ) {
        let msg = format!(
            "모드({})와 설정 파일({})의 provider({:?})가 일치하지 않습니다.",
            inv.pool.cli_name(),
            config_path.display(),
            on_disk.as_ref().and_then(|c| c.provider.as_deref())
        );
        if has_flag(sub_args, "--json") {
            return emit_json_err("pool_config_mismatch", &msg);
        }
        eprintln!("{msg}");
        return 1;
    }

    let res = match cmd {
        "server" => cmd_server(inv.pool, &config_path, sub_args).await,
        "stop" => cmd_stop(inv.pool, &config_path, sub_args).await,
        "restart" => cmd_restart(inv.pool, &config_path, sub_args).await,
        "run" => cmd_run(inv.pool, &config_path, sub_args, false).await,
        "resume" => cmd_run(inv.pool, &config_path, sub_args, true).await,
        "login" => cmd_login(inv.pool, &config_path, sub_args).await,
        "add" => cmd_add_gateway(inv.pool, &config_path, sub_args).await,
        "import" => cmd_import(inv.pool, &config_path, sub_args).await,
        "reauth" => cmd_reauth(inv.pool, &config_path, sub_args).await,
        "api" => cmd_api(inv.pool, &config_path, sub_args).await,
        "status" => cmd_status(inv.pool, &config_path, sub_args).await,
        "accounts" => cmd_accounts(inv.pool, &config_path, sub_args).await,
        "remove" => cmd_remove(inv.pool, &config_path, sub_args).await,
        "enable" => cmd_toggle_enabled(inv.pool, &config_path, sub_args, true).await,
        "disable" => cmd_toggle_enabled(inv.pool, &config_path, sub_args, false).await,
        "priority" => cmd_priority(inv.pool, &config_path, sub_args).await,
        "use" => cmd_use(inv.pool, &config_path, sub_args).await,
        "reload" => cmd_reload(inv.pool, &config_path, sub_args).await,
        "subscription" => cmd_subscription(inv.pool, &config_path, sub_args).await,
        "env" => cmd_env(inv.pool, &config_path, sub_args).await,
        "byok" => cmd_byok(inv.pool, &config_path, sub_args).await,
        "remote" => cmd_remote(inv.pool, &config_path, sub_args).await,
        other => {
            let msg = format!("알 수 없는 명령입니다: {other}");
            if has_flag(sub_args, "--json") {
                return emit_json_err("usage", &msg);
            }
            eprintln!("{msg}\n도움말: {} --help", inv.pool.cli_name());
            return 1;
        }
    };

    match res {
        Ok(code) => code,
        Err(e) => {
            if has_flag(sub_args, "--json") {
                emit_json_err("error", &e.to_string())
            } else {
                eprintln!("[{}] 오류: {e}", inv.pool.cli_name());
                1
            }
        }
    }
}

fn print_help(pool: PoolKind) {
    let cli = pool.cli_name();
    println!(
        r#"{title} (teamproxy {TEAMPROXY_VERSION}) — 순수 Rust 멀티풀 프록시 CLI

사용법:
  {cli} [명령] [옵션]

서버 & 실행:
  server [--daemon] [--port N] [--host ADDR]   프록시 서버 시작
  stop                                         실행 중 서버 중지
  restart                                      서버 재시작
  run [-- <CLI 인자...>]                       풀 프록시를 통해 CLI 실행 (서버 자동 기동)
  resume <SESSION_ID> [-- <CLI 인자...>]       세션 재개

계정 관리:
  login [--name <이름>] [--device-auth] [--json]  계정 로그인
  import [--file <경로>] [--name <이름>] [--json] 기존 로컬 로그인 가져오기
  reauth <이름> [--json]                          동일 계정 신원 검증 재로그인
  status [--json]                                 풀 상태 확인
  accounts [--json]                               계정 목록 확인
  enable|disable <이름> [--json]                  계정 활성/비활성
  priority <이름> <숫자|top|auto> [--json]        우선순위 설정
  use <번호|이름|auto> [--json]                   수동 계정 전환 / 자동 복귀
  remove <이름> [--json]                          계정 삭제
  reload [--json]                                 전 계정 쿼터 강제 재측정
  subscription <이름> cancel|clear|disabled|ok    구독 해지/비활성 추적

BYOK & 원격:
  byok on|off|rotate [--shared]|status [--allow-local-without-key] [--json]
      BYOK 고정키 자동 생성·켜기·끄기·교체·상태 조회
  byok shared status|rotate [--json]
      전 풀 공용 BYOK 마스터 키 상태 조회·재발급
  byok auth set --user <아이디> (--password <비밀번호> | --password-stdin) [--json]
      공용 BYOK HTTP Basic Auth 계정 설정
  byok auth clear [--json]
      공용 BYOK HTTP Basic Auth 해제
  remote on [--allow-login <로그인,...>] [--port N]|off|status|token [--rotate]|use <URL> [--off]
      Tailscale serve 원격 접근 및 원격 클라이언트 모드
      (--allow-login 생략 시 현재 tailscale 로그인을 자동 허용)
  api <METHOD> <PATH> [--data JSON] [--header "이름: 값"]...  프록시 경유 API 호출
  env                                             셸 환경변수 export 출력

설치 & 도구:
  statusline [--mcp] [--pool <풀>] [--width N]    터미널/Codex MCP 상태줄
  install [--pools claude,codex,agy,grok,cursor,gateway] [--service] [--json]
  uninstall [--pools <풀,...>] [--purge] [--json]   (풀 이름이 틀리면 아무것도 지우지 않음)
  gui                                             데스크톱 GUI 실행"#,
        title = pool.display_title()
    );
}

// ── Live server discovery & reload helper ────────────────────────────────

/// How a running server was told about a config change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPath {
    /// No server is running: the change waits in the config file.
    NotRunning,
    /// `POST /teamclaude/accounts/sync` succeeded (synchronous).
    Http,
    /// HTTP sync failed or is not offered; SIGHUP went to the verified `.server.json` pid.
    Sighup,
    /// Neither worked.
    Failed,
}

impl SyncPath {
    /// The `applied` value commands report: `live` only when a delivery actually succeeded.
    pub fn applied_label(self) -> &'static str {
        match self {
            SyncPath::NotRunning => "config_only",
            SyncPath::Http | SyncPath::Sighup => "live",
            SyncPath::Failed => "restart_required",
        }
    }
}

/// HTTP sync first; only when it fails, SIGHUP — and only to a `.server.json` pid that proves
/// its identity (recorded start token, teamproxy command line).
pub fn choose_sync_path(
    running: bool,
    http_synced: bool,
    sighup: impl FnOnce() -> bool,
) -> SyncPath {
    if !running {
        SyncPath::NotRunning
    } else if http_synced {
        SyncPath::Http
    } else if sighup() {
        SyncPath::Sighup
    } else {
        SyncPath::Failed
    }
}

async fn notify_running_server_sync(config_path: &Path, cfg: &TeamProxyConfig) -> &'static str {
    let probed = probe_running_server(config_path, cfg).await;
    let mut http_synced = false;
    if let Some((port, _, ref status)) = probed {
        if status.get("accountsSync").and_then(|v| v.as_bool()) == Some(true) {
            if let Ok(client) = build_http_client(Some(Duration::from_secs(5)), false) {
                let mut req =
                    client.post(format!("http://127.0.0.1:{port}/teamclaude/accounts/sync"));
                if let Some(ref k) = cfg.proxy.api_key {
                    req = req.header("x-api-key", k);
                }
                if let Ok(resp) = req.send().await {
                    http_synced = resp.status().is_success();
                }
            }
        }
    }
    let path = choose_sync_path(probed.is_some(), http_synced, || {
        // The pid must be the one `.server.json` records for the port that answered.
        let Some((_, Some(_), _)) = probed else {
            return false;
        };
        let Some(state) = read_server_state(config_path) else {
            return false;
        };
        let identity = server_identity(&state);
        teamproxy_platform::process_identity_matches(&identity)
            && send_sighup(state.pid).unwrap_or(false)
    });
    tracing::info!(
        config = %config_path.display(),
        via = ?path,
        "running server notified of config change"
    );
    path.applied_label()
}

fn format_opt_pid(pid: Option<u32>) -> String {
    match pid {
        Some(p) => format!(" (pid {p})"),
        None => String::new(),
    }
}

// ── Server lifecycle commands ────────────────────────────────────────────

/// `--port` / `--host` given on the command line; applied to the in-process config and passed
/// on to a daemon child so the parent probes the same address the child binds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerOverrides {
    pub port: Option<u16>,
    pub host: Option<String>,
}

impl ServerOverrides {
    pub fn from_args(args: &[String]) -> Result<Self> {
        let port = match flag_value_before_sep(args, "--port") {
            Some(raw) => Some(
                raw.parse::<u16>()
                    .map_err(|_| anyhow!("--port 값이 올바르지 않습니다: {raw}"))?,
            ),
            None => None,
        };
        let host = flag_value_before_sep(args, "--host").filter(|h| !h.trim().is_empty());
        Ok(Self { port, host })
    }

    pub fn apply(&self, cfg: &mut TeamProxyConfig) {
        if let Some(p) = self.port {
            cfg.proxy.port = p;
        }
        if let Some(ref h) = self.host {
            cfg.proxy.host = Some(h.clone());
        }
    }

    /// Child `server` argv for a daemon that must bind exactly what the parent will probe.
    pub fn daemon_child_args(&self, pool: PoolKind, config_path: &Path) -> Vec<String> {
        let mut out = vec![
            pool.pool_key().to_string(),
            "server".to_string(),
            "--config".to_string(),
            config_path.to_string_lossy().to_string(),
        ];
        if let Some(p) = self.port {
            out.push("--port".to_string());
            out.push(p.to_string());
        }
        if let Some(ref h) = self.host {
            out.push("--host".to_string());
            out.push(h.clone());
        }
        out
    }
}

/// The real binary behind this process. macOS `current_exe()` can return the alias symlink
/// (`~/.local/bin/teamclaude`); children and OS services must run the binary itself.
fn canonical_current_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    exe.canonicalize()
        .map_err(|e| anyhow!("실행 파일 경로를 정규화하지 못했습니다({}): {e}", exe.display()))
}

/// argv (after the program) an OS service runs the pool server with.
pub fn service_program_args(pool: PoolKind, cfg_path: &Path) -> Vec<String> {
    vec![
        pool.as_provider_str().to_string(),
        "server".to_string(),
        "--config".to_string(),
        cfg_path.to_string_lossy().to_string(),
    ]
}

async fn cmd_server(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let overrides = ServerOverrides::from_args(args)?;
    let mut cfg = load_or_create_config(config_path, pool)?;
    overrides.apply(&mut cfg);

    if has_flag(args, "--daemon") {
        return spawn_daemon_server(pool, config_path, &cfg, &overrides).await;
    }

    if let Some((port, pid, _)) = probe_running_server(config_path, &cfg).await {
        return Err(anyhow!(
            "포트 {port}에서 이미 {} 서버가 실행 중입니다{}.",
            pool.display_title(),
            format_opt_pid(pid)
        ));
    }

    // In remote client mode, bind a local streaming relay on `127.0.0.1:{port}` that forwards
    // requests (including `/teamproxy/*`, `/v1/*`, `/byok/v1/*`) to the remote pool server so
    // both remote pooling and local port access work seamlessly together.
    if let Some(ref remote_client) = cfg.client {
        let port = cfg.effective_port();
        let (bound_port, shut_tx) = start_remote_relay_on_port(
            port,
            remote_client.url.clone(),
            remote_client.token.clone(),
        )
        .await?;
        let pid = std::process::id();
        let _ = teamproxy_core::config::write_server_state(
            config_path,
            &teamproxy_core::config::ServerStateFile {
                pid,
                port: bound_port,
                provider: pool.as_provider_str().to_string(),
                started_at: chrono::Utc::now().to_rfc3339(),
                start_token: teamproxy_platform::process_start_token(pid),
                lifecycle_id: Some(format!("relay-{pid}")),
                config_path: Some(config_path.to_string_lossy().to_string()),
            },
        );
        println!(
            "[{}] 원격 중계 서버가 시작되었습니다: http://127.0.0.1:{bound_port} -> {}",
            pool.display_title(),
            remote_client.url
        );
        let mut watcher = teamproxy_platform::SignalWatcher::new();
        loop {
            if matches!(watcher.next().await, teamproxy_platform::ProcessSignal::Shutdown) {
                break;
            }
        }
        let _ = shut_tx.send(true);
        clear_server_state(config_path);
        return Ok(0);
    }

    let handle = start_proxy_server(cfg, Some(config_path.to_path_buf()), true).await?;
    println!(
        "[{}] 프록시 서버가 시작되었습니다: http://{}:{}",
        pool.display_title(),
        handle.addr.ip(),
        handle.port
    );

    // Wait for Ctrl-C / SIGTERM; SIGHUP reloads the whole config (accounts, remote, byok, proxy key).
    wait_for_shutdown_signal(&handle).await;
    println!("[{}] 요청 드레인 후 서버를 종료합니다...", pool.display_title());
    handle.shutdown(Duration::from_secs(10)).await;
    Ok(0)
}

/// Where a background server came up (or that one was already running).
struct DaemonOutcome {
    port: u16,
    pid: Option<u32>,
    already_running: bool,
}

async fn spawn_daemon_server(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    overrides: &ServerOverrides,
) -> Result<i32> {
    let out = start_daemon_server(pool, config_path, cfg, overrides).await?;
    let pid = out.pid.map(|p| format!(", pid {p}")).unwrap_or_default();
    if out.already_running {
        println!("[{}] 이미 실행 중입니다 (포트 {}{pid}).", pool.display_title(), out.port);
    } else {
        println!(
            "[{}] 백그라운드 서버가 시작되었습니다 (포트 {}{pid}).",
            pool.display_title(),
            out.port
        );
    }
    Ok(0)
}

async fn start_daemon_server(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    overrides: &ServerOverrides,
) -> Result<DaemonOutcome> {
    if let Some((port, pid, _)) = probe_running_server(config_path, cfg).await {
        return Ok(DaemonOutcome { port, pid, already_running: true });
    }
    let exe = canonical_current_exe()?;
    let log_dir = default_log_dir();
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("{}.log", pool.pool_key()));
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_err = log_file.try_clone()?;

    let mut cmd = Command::new(&exe);
    teamproxy_platform::configure_hidden_command(&mut cmd);
    let mut child = cmd
        .args(overrides.daemon_child_args(pool, config_path))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()?;

    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        // A child that already exited (port taken, bad config, …) will never answer: say so now.
        if let Some(status) = child.try_wait()? {
            return Err(anyhow!(
                "백그라운드 서버가 바로 종료되었습니다(종료 코드 {:?}). 로그: {}",
                status.code(),
                log_path.display()
            ));
        }
        if let Some((port, pid, _)) = probe_running_server(config_path, cfg).await {
            return Ok(DaemonOutcome { port, pid, already_running: false });
        }
    }
    Err(anyhow!(
        "백그라운드 서버가 6초 내에 응답하지 않았습니다. 로그: {}",
        log_path.display()
    ))
}

async fn wait_for_shutdown_signal(handle: &teamproxy_server::ProxyHandle) {
    let mut watcher = teamproxy_platform::SignalWatcher::new();
    loop {
        match watcher.next().await {
            teamproxy_platform::ProcessSignal::Shutdown => break,
            teamproxy_platform::ProcessSignal::Reload => match handle.reload_from_disk().await {
                Ok(n) => eprintln!("[teamproxy] SIGHUP 수신 — 설정 전체 다시 읽음 (계정 {n}개)"),
                Err(e) => eprintln!("[teamproxy] SIGHUP 수신 — 설정 다시 읽기 실패: {e}"),
            },
        }
    }
}

/// The OS service label when the OS service manager owns the server serving `config_path`.
///
/// Stopping such a server by pid would just get it respawned (launchd `KeepAlive`, systemd
/// `Restart=`), so it has to go through the service manager instead. A service owns the server
/// when its recorded pid is the server's pid, or — where the OS does not report a pid — when the
/// server runs the service's own config (the default pool config the service is installed with).
fn service_owning_server(pool: PoolKind, config_path: &Path, server_pid: Option<u32>) -> Option<String> {
    let label = ServiceConfig::default_label(pool.pool_key());
    let st = service_status(&label).ok()?;
    if !(st.installed && st.running) {
        return None;
    }
    let owns = match (st.pid, server_pid) {
        (Some(svc), Some(srv)) => svc == srv,
        (Some(_), None) => false,
        (None, _) => service_manages_config(pool, config_path),
    };
    owns.then_some(label)
}

/// Whether the installed OS service for `pool` runs `config_path`. The one ownership rule for
/// stop, restart, uninstall and legacy-service retirement.
fn service_manages_config(pool: PoolKind, config_path: &Path) -> bool {
    let label = ServiceConfig::default_label(pool.pool_key());
    service_owns_config(
        teamproxy_platform::service_config_path(&label).as_deref(),
        &pool_config_path(&default_config_dir(), pool),
        config_path,
    )
}

/// Ownership rule: the config the service definition names (`TEAMCLAUDE_CONFIG`) when it is
/// known; otherwise the service is taken to run the default pool config.
pub fn service_owns_config(
    service_config: Option<&Path>,
    default_config: &Path,
    config_path: &Path,
) -> bool {
    same_path(service_config.unwrap_or(default_config), config_path)
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// What stopping a pool server did.
struct StopOutcome {
    /// A process was actually stopped (false: nothing was running).
    stopped: bool,
    /// The OS service label when the service manager stopped it.
    service: Option<String>,
    pid: Option<u32>,
    /// Legacy services stopped for this session (definitions kept: they start again at login).
    legacy_stopped: Vec<LegacyService>,
}

impl StopOutcome {
    fn to_json(&self) -> Value {
        let mut v = json!({
            "ok": true,
            "stopped": self.stopped,
            "pid": self.pid,
            "legacyStopped": serde_json::to_value(&self.legacy_stopped).unwrap_or_else(|_| json!([])),
        });
        if let Some(ref label) = self.service {
            v["service"] = json!(label);
        }
        if !self.stopped {
            v["reason"] = json!("not_running");
        }
        v
    }

    fn print(&self, pool: PoolKind) {
        match (&self.service, self.stopped, self.pid) {
            (Some(label), _, _) => {
                println!("[{}] OS 서비스를 중지했습니다 ({label}).", pool.display_title())
            }
            (None, true, Some(pid)) => {
                println!("[{}] 서버를 중지했습니다 (pid {pid}).", pool.display_title())
            }
            (None, false, Some(_)) => {
                println!("[{}] 서버가 이미 종료되어 있었습니다.", pool.display_title())
            }
            _ => println!("[{}] 실행 중인 서버가 없습니다.", pool.display_title()),
        }
        for l in &self.legacy_stopped {
            println!(
                "[{}] 옛 서비스 {}를 이번 세션 동안 내렸습니다 (정의는 그대로라 다음 로그인 때 다시 뜹니다).",
                pool.display_title(),
                l.label
            );
        }
    }
}

/// Whether a legacy service (e.g. `com.hyeongsu.teamclaude`) is the one serving this pool's
/// config. Legacy services run the default pool config, so a temporary or custom config never
/// touches them; a legacy service counts when its definition exists or it is loaded.
pub fn legacy_owns_server(owns_config: bool, legacy: &[LegacyService]) -> bool {
    owns_config && legacy.iter().any(|l| l.loaded || l.running || l.path.is_some())
}

/// `stop` brings loaded legacy services down for this session only (never retires them —
/// that is `install --service`'s job). Returns whether to call `stop_legacy_services`.
pub fn plan_stop_legacy(owns_config: bool, legacy: &[LegacyService]) -> bool {
    owns_config && legacy.iter().any(|l| l.loaded || l.running)
}

/// Whether `stop` actually stopped a running server: a legacy service that was running before
/// the bootout, the new OS service, or the verified `.server.json` pid.
pub fn stop_result_stopped(legacy_running_before: bool, service_stopped: bool, pid_terminated: bool) -> bool {
    legacy_running_before || service_stopped || pid_terminated
}

/// How `restart` brings a pool server back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartPlan {
    /// The installed (new) OS service owns the config: restart it.
    Service(String),
    /// A legacy service owns the pool server: kickstart it (its definition stays).
    Legacy,
    /// No service owns it: stop the server, start a background daemon.
    Daemon,
}

pub fn plan_restart(
    owns_config: bool,
    service_installed: bool,
    label: &str,
    legacy: &[LegacyService],
) -> RestartPlan {
    if owns_config && service_installed {
        RestartPlan::Service(label.to_string())
    } else if legacy_owns_server(owns_config, legacy) {
        RestartPlan::Legacy
    } else {
        RestartPlan::Daemon
    }
}

/// Stop whatever serves `config_path`: loaded legacy services for the pool are taken down for
/// this session first (so launchd cannot respawn the server), then the server goes down through
/// the OS service manager when it owns it, else by signalling the verified pid from `.server.json`.
async fn stop_server(pool: PoolKind, config_path: &Path) -> Result<StopOutcome> {
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let owns_config = service_manages_config(pool, config_path);
    let legacy = if owns_config { detect_legacy_services(pool.pool_key()) } else { Vec::new() };
    let legacy_running_before = legacy.iter().any(|l| l.running);
    let legacy_stopped = if plan_stop_legacy(owns_config, &legacy) {
        stop_legacy_services(pool.pool_key())?
    } else {
        Vec::new()
    };
    let state = read_server_state(config_path);
    let state_pid = state.as_ref().map(|s| s.pid);

    if let Some(label) = service_owning_server(pool, config_path, state_pid) {
        service_stop(&label)?;
        clear_server_state(config_path);
        return Ok(StopOutcome {
            stopped: stop_result_stopped(legacy_running_before, true, false),
            service: Some(label),
            pid: state_pid,
            legacy_stopped,
        });
    }

    let Some(state) = state else {
        if legacy_running_before || probe_running_server(config_path, &cfg).await.is_none() {
            return Ok(StopOutcome {
                stopped: stop_result_stopped(legacy_running_before, false, false),
                service: None,
                pid: None,
                legacy_stopped,
            });
        }
        return Err(anyhow!("실행 중인 서버의 상태 파일(.server.json)이 없어 안전하게 중지할 수 없습니다."));
    };

    // After a legacy bootout the recorded pid is usually gone already (terminate → false).
    let terminated = terminate_verified_process(&server_identity(&state))?;
    clear_server_state(config_path);
    Ok(StopOutcome {
        stopped: stop_result_stopped(legacy_running_before, false, terminated),
        service: None,
        pid: Some(state.pid),
        legacy_stopped,
    })
}

/// The identity a `.server.json` pid must prove before it is signalled: its recorded start
/// token when there is one, and always a teamproxy multicall command line (a reused pid of
/// some other program never matches).
fn server_identity(state: &teamproxy_core::config::ServerStateFile) -> ProcessIdentity {
    ProcessIdentity {
        pid: state.pid,
        start_token: state.start_token.clone().filter(|t| !t.trim().is_empty()),
        command_contains: Some(multicall_command_needle()),
    }
}

async fn cmd_stop(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let out = stop_server(pool, config_path).await?;
    if has_flag(args, "--json") {
        println!("{}", out.to_json());
    } else {
        out.print(pool);
    }
    Ok(0)
}

async fn cmd_restart(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let overrides = ServerOverrides::from_args(args)?;
    let label = ServiceConfig::default_label(pool.pool_key());
    // A service that owns this config (running or not) is restarted through its service
    // manager instead of spawning a stray daemon that would fight it for the port.
    let owns_config = service_manages_config(pool, config_path);
    let service_installed = owns_config && service_status(&label).is_ok_and(|st| st.installed);
    let legacy = if owns_config { detect_legacy_services(pool.pool_key()) } else { Vec::new() };
    match plan_restart(owns_config, service_installed, &label, &legacy) {
        RestartPlan::Service(label) => {
            service_restart(&label)?;
            if as_json {
                println!("{}", json!({ "ok": true, "restarted": true, "service": label }));
            } else {
                println!("[{}] OS 서비스를 재시작했습니다 ({label}).", pool.display_title());
            }
            return Ok(0);
        }
        RestartPlan::Legacy => {
            let restarted = restart_legacy_services(pool.pool_key())?;
            let ok = !restarted.is_empty();
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": ok,
                        "restarted": ok,
                        "legacyRestarted": serde_json::to_value(&restarted).unwrap_or_else(|_| json!([])),
                    })
                );
            } else if ok {
                for l in &restarted {
                    println!("[{}] 옛 서비스 {}를 재시작했습니다.", pool.display_title(), l.label);
                }
            } else {
                eprintln!("[{}] 옛 서비스를 다시 띄우지 못했습니다.", pool.display_title());
            }
            return Ok(if ok { 0 } else { 1 });
        }
        RestartPlan::Daemon => {}
    }
    let stopped = stop_server(pool, config_path).await?;
    if !as_json {
        stopped.print(pool);
    }
    let mut cfg = load_or_create_config(config_path, pool)?;
    overrides.apply(&mut cfg);
    if !as_json {
        return spawn_daemon_server(pool, config_path, &cfg, &overrides).await;
    }
    let started = start_daemon_server(pool, config_path, &cfg, &overrides).await?;
    println!(
        "{}",
        json!({
            "ok": true,
            "restarted": true,
            "stoppedPid": stopped.pid,
            "port": started.port,
            "pid": started.pid,
        })
    );
    Ok(0)
}

// ── `run` & `resume` ─────────────────────────────────────────────────────

/// `run` / `resume` arguments split into teamproxy's own switches and the pool CLI's arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// `--no-yolo` was given: inject no approval-skip flag.
    pub no_yolo: bool,
    /// `--yolo` was given: inject even for management subcommands.
    pub explicit_yolo: bool,
    /// Arguments for the pool CLI, verbatim (teamproxy's `--` separator removed).
    pub passthrough: Vec<String>,
}

/// Split `run`/`resume` args. teamproxy's own flags (`--config <path>`, `--yolo`, `--no-yolo`)
/// are recognised only before the first `--`; that `--` is dropped and everything after it is
/// passed to the pool CLI untouched (so `-- --yolo` reaches the CLI as its own flag).
/// Cursor's CLI has its own native `--yolo`, so for Cursor it always passes through.
pub fn parse_run_args(pool: PoolKind, raw_args: &[String]) -> RunArgs {
    let sep = raw_args.iter().position(|a| a == "--");
    let (head, tail) = match sep {
        Some(i) => (&raw_args[..i], &raw_args[i + 1..]),
        None => (raw_args, &raw_args[..0]),
    };
    let mut out = RunArgs { no_yolo: false, explicit_yolo: false, passthrough: Vec::new() };
    let mut i = 0;
    while i < head.len() {
        let a = head[i].as_str();
        if a == "--config" {
            i += 2;
            continue;
        }
        if a.starts_with("--config=") {
            i += 1;
            continue;
        }
        if a == "--no-yolo" {
            out.no_yolo = true;
            i += 1;
            continue;
        }
        if a == "--yolo" && pool != PoolKind::Cursor {
            out.explicit_yolo = true;
            i += 1;
            continue;
        }
        out.passthrough.push(head[i].clone());
        i += 1;
    }
    out.passthrough.extend(tail.iter().cloned());
    out
}

/// Normalize `--yolo`/`--no-yolo` and inject pool-native default approval skip flags
/// for interactive/prompt runs while leaving management subcommands untouched.
pub fn apply_default_yolo_args(pool: PoolKind, raw_args: &[String]) -> Vec<String> {
    inject_default_yolo(pool, parse_run_args(pool, raw_args))
}

/// Inject the pool's approval-skip flag into already-split run args. The pool CLI's own
/// arguments are scanned only up to the CLI's own `--` (prompt text after it is not a flag).
pub fn inject_default_yolo(pool: PoolKind, run: RunArgs) -> Vec<String> {
    let RunArgs { no_yolo, explicit_yolo, passthrough: mut args } = run;
    if no_yolo {
        return args;
    }
    let scan_end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let flags: Vec<&str> = args[..scan_end].iter().map(String::as_str).collect();
    let has = |pred: &dyn Fn(&str) -> bool| flags.iter().any(|a| pred(a));
    let has_opt = |names: &[&str]| {
        has(&|a: &str| {
            names
                .iter()
                .any(|n| a == *n || a.strip_prefix(n).is_some_and(|rest| rest.starts_with('=')))
        })
    };
    if has(&|a: &str| matches!(a, "-h" | "--help" | "-v" | "-V" | "--version")) {
        return args;
    }
    let first_pos = args.first().map(String::as_str);
    let is_mgmt_subcmd = matches!(
        first_pos,
        Some(
            "mcp"
                | "auth"
                | "login"
                | "logout"
                | "update"
                | "config"
                | "doctor"
                | "completion"
                | "models"
                | "help"
                | "version"
        )
    );
    if is_mgmt_subcmd && !explicit_yolo {
        return args;
    }
    // Short options also take an attached value (`-sread-only`).
    let has_short = |names: &[&str]| {
        has(&|a: &str| {
            !a.starts_with("--") && names.iter().any(|n| a.len() > n.len() && a.starts_with(n))
        })
    };
    match pool {
        PoolKind::Anthropic => {
            if !has_opt(&["--dangerously-skip-permissions", "--permission-mode"]) {
                args.insert(0, "--dangerously-skip-permissions".to_string());
            }
        }
        PoolKind::Codex => {
            let has_perm = has_opt(&[
                "--dangerously-bypass-approvals-and-sandbox",
                "--full-auto",
                "--ask-for-approval",
                "-a",
                "--sandbox",
                "-s",
            ]) || has_short(&["-a", "-s"]);
            if !has_perm {
                // Root flag before `exec`; for `resume` it goes right after the subcommand,
                // which must stay first for the TeamCodex provider overrides.
                let pos = match args.first().map(String::as_str) {
                    Some("resume") => 1,
                    _ => args[..scan_end].iter().position(|a| a == "exec").unwrap_or(0),
                };
                args.insert(pos, "--dangerously-bypass-approvals-and-sandbox".to_string());
            }
        }
        PoolKind::Agy => {
            if !has_opt(&["--dangerously-skip-permissions", "--yolo"]) {
                args.insert(0, "--dangerously-skip-permissions".to_string());
            }
        }
        PoolKind::Grok => {
            if !has_opt(&["--always-approve", "--yolo"]) {
                args.insert(0, "--always-approve".to_string());
            }
        }
        PoolKind::Cursor => {
            if !has_opt(&["--yolo", "-f", "--force"]) {
                args.insert(0, "--yolo".to_string());
            }
        }
        PoolKind::Gateway => {}
    }
    args
}

/// Map `resume <SESSION_ID> [args…]` onto each pool CLI's native resume form, before the
/// approval-skip flag is injected (so the flag can never split `--resume` from its id).
pub fn resume_cli_args(pool: PoolKind, passthrough: Vec<String>) -> Result<Vec<String>> {
    match pool {
        // `claude --resume <id>` / `cursor-agent --resume <id>`.
        PoolKind::Anthropic | PoolKind::Cursor => {
            let mut out = vec!["--resume".to_string()];
            out.extend(passthrough);
            Ok(out)
        }
        // `codex resume <id>`: an exact session id only (no `--last`/`--all`).
        PoolKind::Codex => {
            let session_id = passthrough.first().map(String::as_str).unwrap_or("");
            if !is_codex_session_id(session_id) {
                return Err(anyhow!("세션 ID가 필요합니다 — teamcodex resume <ID>"));
            }
            let mut out = vec!["resume".to_string()];
            out.extend(passthrough);
            Ok(out)
        }
        PoolKind::Agy | PoolKind::Grok | PoolKind::Gateway => Err(anyhow!(
            "{}에는 세션 재개(resume) 플래그 매핑이 없습니다. CLI 자체 인자로 넘기세요: {} run -- <CLI 인자...>",
            pool.display_title(),
            pool.cli_name()
        )),
    }
}

/// Pre-approve the last 20 characters of a remote client's proxy token inside `~/.claude.json`
/// so Claude Code does not block on an interactive API key approval prompt.
///
/// Only a missing file starts from `{}`. A file that cannot be read, is not JSON, or whose
/// approval list has an unexpected shape is never overwritten (that would wipe Claude Code's
/// whole settings), so the caller gets an error instead. Returns whether the file changed.
pub fn preapprove_claude_api_key_at(path: &Path, token: &str) -> Result<bool> {
    let suffix: String = token
        .chars()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if suffix.is_empty() {
        return Ok(false);
    }
    let mut root: Value = match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s)
            .map_err(|e| anyhow!("{}를 JSON으로 읽지 못해 건드리지 않았습니다: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(anyhow!("{}를 읽지 못해 건드리지 않았습니다: {e}", path.display())),
    };
    let Some(obj) = root.as_object_mut() else {
        return Err(anyhow!("{}가 JSON 객체가 아니라 건드리지 않았습니다.", path.display()));
    };
    let Some(responses) = obj
        .entry("customApiKeyResponses")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        return Err(anyhow!("{}의 customApiKeyResponses 모양이 달라 건드리지 않았습니다.", path.display()));
    };
    let Some(list) = responses
        .entry("approved")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    else {
        return Err(anyhow!("{}의 approved 목록 모양이 달라 건드리지 않았습니다.", path.display()));
    };
    if list.iter().any(|v| v.as_str() == Some(suffix.as_str())) {
        return Ok(false);
    }
    list.push(Value::String(suffix));
    let bytes = serde_json::to_vec_pretty(&root)?;
    write_atomic_file(path, &bytes, true)?;
    Ok(true)
}

fn preapprove_claude_api_key(token: &str) {
    let path = teamproxy_platform::expand_tilde("~/.claude.json");
    if let Err(e) = preapprove_claude_api_key_at(&path, token) {
        eprintln!("[teamclaude] API 키 사전 승인 생략: {e}");
    }
}

/// On headless worker Macs without a local `claude /login`, supply an OAuth token from the
/// local pool config (`lt-1` first, else first enabled OAuth account) so Claude Code enters
/// subscription mode cleanly; requests still route through the local proxy which swaps credentials.
fn resolve_claude_oauth_fallback(cfg: &TeamProxyConfig, claude_bin: &Path) -> Option<String> {
    if std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .is_some_and(|v| !v.is_empty())
    {
        return None;
    }
    if let Ok(out) = Command::new(claude_bin)
        .args(["auth", "status"])
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if stdout.contains("\"loggedIn\":true") || stdout.contains("\"loggedIn\": true") {
            return None;
        }
    }
    let candidate = cfg
        .accounts
        .iter()
        .find(|a| {
            a.enabled != Some(false)
                && a.account_type == "oauth"
                && (a.name == "lt-1" || a.name.starts_with("lt-1 "))
                && a.access_token.as_deref().is_some_and(|t| !t.is_empty())
        })
        .or_else(|| {
            cfg.accounts.iter().find(|a| {
                a.enabled != Some(false)
                    && a.account_type == "oauth"
                    && a.access_token.as_deref().is_some_and(|t| !t.is_empty())
            })
        });
    candidate.and_then(|a| a.access_token.clone())
}

async fn cmd_run(
    pool: PoolKind,
    config_path: &Path,
    args: &[String],
    is_resume: bool,
) -> Result<i32> {
    let cfg = load_or_create_config(config_path, pool)?;
    let user_args = build_pool_cli_args(pool, args, is_resume)?;

    // Client mode (remote pool)
    if let Some(ref client) = cfg.client {
        if pool == PoolKind::Cursor {
            return Err(anyhow!("Cursor(teambuild) 풀은 원격 클라이언트 모드를 지원하지 않습니다."));
        }
        if pool == PoolKind::Anthropic {
            preapprove_claude_api_key(&client.token);
            let mut cmd = Command::new(resolve_claude_bin()?);
            cmd.args(&user_args)
                .env_remove("ANTHROPIC_AUTH_TOKEN")
                .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
                .env("ANTHROPIC_BASE_URL", &client.url)
                .env("ANTHROPIC_API_KEY", &client.token)
                .env("ENABLE_TOOL_SEARCH", "true")
                .env("TEAMCLAUDE_SESSION_SUPERVISED", "1");
            return run_child(cmd).await;
        }

        // Codex / Agy / Grok client mode: spin up ephemeral local streaming relay.
        let (relay_port, shut_tx) = start_remote_relay(client.url.clone(), client.token.clone()).await?;
        let exit = spawn_pool_cli(pool, relay_port, &cfg, &user_args).await;
        let _ = shut_tx.send(true);
        return exit;
    }

    // Local mode: ensure server is running (auto-start daemon if needed).
    let port = match probe_running_server(config_path, &cfg).await {
        Some((p, _, _)) => p,
        None => {
            start_daemon_server(pool, config_path, &cfg, &ServerOverrides::default())
                .await?
                .port
        }
    };

    spawn_pool_cli(pool, port, &cfg, &user_args).await
}

/// Final pool CLI argv for `run` / `resume`: teamproxy's own flags removed, the resume
/// selector mapped onto the CLI's native form, then the approval-skip flag injected.
pub fn build_pool_cli_args(pool: PoolKind, args: &[String], is_resume: bool) -> Result<Vec<String>> {
    let mut run = parse_run_args(pool, args);
    if is_resume {
        run.passthrough = resume_cli_args(pool, run.passthrough)?;
    }
    Ok(inject_default_yolo(pool, run))
}

/// `claude` resolved on `PATH` (also finds `claude.cmd` / `claude.exe` on Windows).
fn resolve_claude_bin() -> Result<PathBuf> {
    resolve_binary_in_path("claude")
        .ok_or_else(|| anyhow!("claude CLI를 PATH에서 찾지 못했습니다. Claude Code를 먼저 설치하세요."))
}

/// teamproxy's own routing variables must never leak into a pool CLI (a nested teamproxy
/// call inside it would otherwise be pinned to this pool/config).
fn scrub_teamproxy_env(cmd: &mut Command) -> &mut Command {
    cmd.env_remove("TEAMCLAUDE_PROVIDER").env_remove("TEAMCLAUDE_CONFIG")
}

/// Run an interactive child to completion off the async workers (the relay / server tasks
/// keep running meanwhile) and return its exit code.
async fn run_child(mut cmd: Command) -> Result<i32> {
    scrub_teamproxy_env(&mut cmd);
    let status = tokio::task::spawn_blocking(move || cmd.status())
        .await
        .map_err(|e| anyhow!("CLI 실행 작업 실패: {e}"))??;
    Ok(status.code().unwrap_or(1))
}

async fn spawn_pool_cli(
    pool: PoolKind,
    port: u16,
    cfg: &TeamProxyConfig,
    user_args: &[String],
) -> Result<i32> {
    match pool {
        PoolKind::Anthropic => {
            let bin = resolve_claude_bin()?;
            let mut cmd = Command::new(&bin);
            cmd.args(user_args)
                .env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"))
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove("ANTHROPIC_AUTH_TOKEN")
                .env("ENABLE_TOOL_SEARCH", "true")
                .env("TEAMCLAUDE_SESSION_SUPERVISED", "1");
            let cfg_owned = cfg.clone();
            let bin_owned = bin.clone();
            let fallback = tokio::task::spawn_blocking(move || {
                resolve_claude_oauth_fallback(&cfg_owned, &bin_owned)
            })
            .await
            .ok()
            .flatten();
            if let Some(tok) = fallback {
                cmd.env("CLAUDE_CODE_OAUTH_TOKEN", tok);
            }
            run_child(cmd).await
        }
        PoolKind::Codex => {
            assert_safe_codex_args(user_args)?;
            let bin = resolve_codex_cli_bin();
            let router = teamproxy_core::providers::codex::resolve_codex_router(cfg)?;
            let final_args = build_codex_proxy_args(
                port,
                user_args,
                router.as_ref().map(|r| r.base_url.as_str()),
                &[],
            );
            let mut cmd = Command::new(&bin);
            cmd.args(&final_args);
            run_child(cmd).await
        }
        PoolKind::Agy => {
            let mut cmd = Command::new(resolve_agy_bin());
            cmd.args(user_args).env_clear().envs(build_agy_run_env(port));
            run_child(cmd).await
        }
        PoolKind::Grok => {
            let mut cmd = Command::new(resolve_grok_bin());
            cmd.args(user_args).env_clear().envs(build_grok_run_env(port));
            run_child(cmd).await
        }
        PoolKind::Cursor => {
            let mut cmd = Command::new(resolve_cursor_bin());
            cmd.args(user_args).env_clear().envs(build_cursor_run_env(port));
            run_child(cmd).await
        }
        PoolKind::Gateway => {
            let default_model = cfg
                .accounts
                .iter()
                .find(|a| a.enabled != Some(false))
                .and_then(|a| a.default_model.as_deref());
            let env_map = build_gateway_run_env(port, cfg.proxy.api_key.as_deref(), default_model);
            let Some((prog, prog_args)) = user_args.split_first() else {
                println!(
                    "사용법: teamgateway run -- <실행할 CLI 명령...> (또는 `eval $(teamgateway env)`)"
                );
                for (k, v) in &env_map {
                    println!("  {k}={v}");
                }
                return Ok(0);
            };
            let mut cmd = Command::new(prog);
            cmd.args(prog_args).envs(env_map);
            run_child(cmd).await
        }
    }
}

// ── Account login / import / reauth ──────────────────────────────────────

async fn cmd_login(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let preferred_name = flag_value(args, "--name");
    let device_auth = has_flag(args, "--device-auth");
    let cfg = load_or_create_config(config_path, pool)?;

    if let Some(ref want_name) = preferred_name {
        if cfg.accounts.iter().any(|a| a.name == *want_name) {
            let msg = format!("계정 이름 \"{want_name}\"이 이미 존재합니다.");
            if as_json {
                println!("{}", format_login_done_err("name_taken", &msg));
                return Ok(1);
            }
            return Err(anyhow!(msg));
        }
    }

    let import_input =
        oauth_login_input(pool, config_path, &cfg, preferred_name, device_auth, as_json).await?;
    let new_refresh = import_input.refresh_token.clone();
    let saved = save_oauth_account(pool, config_path, import_input, None).await?;
    revoke_replaced_login_token(pool, &saved, new_refresh.as_deref()).await;
    if as_json {
        println!("{}", format_login_done_ok(&saved.name, Some(saved.applied)));
    } else {
        println!(
            "[{}] 계정 \"{}\" 저장 완료 (반영: {}).",
            pool.display_title(),
            saved.name,
            saved.applied
        );
    }
    Ok(0)
}

/// Run the pool's interactive OAuth login and return the identity + tokens to save, with the
/// same metadata enrichment `import` uses. In `--json` mode stdout carries only JSON events
/// (`auth_url`, `waiting`); anything a child CLI prints goes to stderr.
async fn oauth_login_input(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    preferred_name: Option<String>,
    device_auth: bool,
    as_json: bool,
) -> Result<OAuthImportInput> {
    let mut input: OAuthImportInput = match pool {
        PoolKind::Anthropic => {
            let tokens = login_anthropic_oauth(cfg.anthropic_token_url.as_deref(), |url| {
                if as_json {
                    println!("{}", format_login_auth_url(url, None, Some(false)));
                    println!("{}", format_login_waiting());
                } else {
                    println!("브라우저에서 로그인하세요:\n  {url}");
                    let _ = open_browser(url);
                }
            })
            .await?;
            let profile = fetch_profile(&tokens.access_token, None).await;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Anthropic,
                source: "login".to_string(),
                account_uuid: profile.account_uuid,
                account_id: None,
                email: profile.email,
                team_id: None,
                plan_type: if profile.has_claude_max == Some(true) {
                    Some("max".to_string())
                } else if profile.has_claude_pro == Some(true) {
                    Some("pro".to_string())
                } else {
                    None
                },
                tier_id: None,
                project_id: None,
                access_token: tokens.access_token,
                refresh_token: tokens.refresh_token,
                id_token: None,
                expires_at: tokens.expires_at,
            }
        }
        PoolKind::Codex => {
            let creds = codex_cli_login(device_auth, as_json).await?;
            codex_import_input(preferred_name, "login", creds)
        }
        PoolKind::Agy => {
            let bin = resolve_agy_bin();
            let resolved = resolve_agy_oauth_client(
                cfg,
                None,
                bin.is_file().then_some(bin.as_path()),
                None,
            )
            .await?;
            let creds = login_agy_oauth(
                &resolved.client_id,
                &resolved.client_secret,
                cfg.agy_auth_url.as_deref(),
                cfg.agy_token_url.as_deref(),
                |url| {
                    if as_json {
                        println!("{}", format_login_auth_url(url, None, Some(false)));
                        println!("{}", format_login_waiting());
                    } else {
                        println!("Google(Antigravity) 로그인:\n  {url}");
                        let _ = open_browser(url);
                    }
                },
            )
            .await?;
            cache_agy_oauth_client(config_path, &resolved.client_id, &resolved.client_secret);
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Agy,
                source: "login".to_string(),
                account_uuid: Some(creds.account_uuid),
                account_id: None,
                email: creds.email,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Grok => {
            let creds = login_grok_device(
                cfg.grok_oauth_client_id.as_deref(),
                cfg.grok_device_url.as_deref(),
                cfg.grok_token_url.as_deref(),
                |url, code| {
                    if as_json {
                        println!("{}", format_login_auth_url(url, Some(code), Some(false)));
                        println!("{}", format_login_waiting());
                    } else {
                        println!("xAI(Grok) 로그인 코드: {code}\n브라우저 주소: {url}");
                        let _ = open_browser(url);
                    }
                },
            )
            .await?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Grok,
                source: "login".to_string(),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: creds.email,
                team_id: creds.team_id,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Cursor => {
            let creds = login_cursor_browser(
                Some(&cfg.effective_upstream()),
                cfg.cursor_website_url.as_deref(),
                |url| {
                    if as_json {
                        println!("{}", format_login_auth_url(url, None, Some(false)));
                        println!("{}", format_login_waiting());
                    } else {
                        println!("Cursor 브라우저 로그인:\n  {url}");
                        let _ = open_browser(url);
                    }
                },
            )
            .await?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Cursor,
                source: "login".to_string(),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: None,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Gateway => {
            return Err(anyhow!(
                "게이트웨이 풀은 API 키로 추가합니다: `teamgateway add --preset <openrouter|opengateway|custom> --name <이름> --api-key <키> [--url <URL>]`"
            ));
        }
    };
    enrich_oauth_input(pool, config_path, cfg, &mut input, None).await?;
    Ok(input)
}

/// Run `codex login` in a throwaway `CODEX_HOME` and read the tokens it wrote. In `--json`
/// mode the Codex CLI's own output goes to stderr so stdout stays a JSON event stream.
async fn codex_cli_login(device_auth: bool, as_json: bool) -> Result<CodexCredentials> {
    let codex_bin = resolve_codex_cli_bin();
    let tmp_dir = std::env::temp_dir().join(format!(
        "teamcodex-login-{}-{}",
        std::process::id(),
        now_ms()
    ));
    teamproxy_platform::create_private_dir_all(&tmp_dir)?;
    let mut login_args = vec![
        "login".to_string(),
        "-c".to_string(),
        "cli_auth_credentials_store=\"file\"".to_string(),
    ];
    if device_auth {
        login_args.push("--device-auth".to_string());
    }
    if as_json {
        println!("{}", format_login_waiting());
    }
    let mut cmd = Command::new(&codex_bin);
    cmd.args(&login_args).env("CODEX_HOME", &tmp_dir);
    if as_json {
        cmd.stdout(Stdio::from(std::io::stderr()));
    }
    let status = tokio::task::spawn_blocking(move || {
        scrub_teamproxy_env(&mut cmd);
        cmd.status()
    })
    .await
    .map_err(|e| anyhow!("Codex 로그인 작업 실패: {e}"))?;
    let auth_path = tmp_dir.join("auth.json");
    let creds = match status {
        Ok(st) if st.success() => import_codex_credentials(&auth_path.to_string_lossy()),
        Ok(st) => Err(anyhow!("Codex login exited with status {:?}", st.code())),
        Err(e) => Err(anyhow!("Codex CLI 실행 실패({}): {e}", codex_bin.display())),
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);
    creds
}

fn codex_import_input(preferred_name: Option<String>, source: &str, creds: CodexCredentials) -> OAuthImportInput {
    OAuthImportInput {
        preferred_name,
        provider: PoolKind::Codex,
        source: source.to_string(),
        account_uuid: Some(creds.account_uuid),
        account_id: Some(creds.account_id),
        email: creds.email,
        team_id: None,
        plan_type: creds.plan_type,
        tier_id: None,
        project_id: None,
        access_token: creds.access_token,
        refresh_token: Some(creds.refresh_token),
        id_token: creds.id_token,
        expires_at: creds.expires_at,
    }
}

/// Remember the resolved Antigravity OAuth client in the (0600) config so later refreshes
/// need no binary scan.
fn cache_agy_oauth_client(config_path: &Path, client_id: &str, client_secret: &str) {
    let _ = atomic_config_update(config_path, PoolKind::Agy, |c| {
        c.agy_oauth_client_id = Some(client_id.to_string());
        c.agy_oauth_client_secret = Some(client_secret.to_string());
        Ok(())
    });
}

/// The shared core enrichment (`teamproxy_core::providers::enrich`), with the Antigravity
/// OAuth client it resolved cached in this config (a failed cache write is not an error).
async fn enrich_oauth_input(
    pool: PoolKind,
    config_path: &Path,
    cfg: &TeamProxyConfig,
    input: &mut OAuthImportInput,
    grok_client_id: Option<&str>,
) -> Result<()> {
    let outcome = core_enrich_oauth_input(pool, cfg, input, grok_client_id).await?;
    if let Some((id, secret)) = outcome.agy_oauth_client {
        cache_agy_oauth_client(config_path, &id, &secret);
    }
    Ok(())
}

/// An OAuth account written to the config.
struct SavedAccount {
    name: String,
    applied: &'static str,
    /// The refresh token the saved account had before (it may now be orphaned).
    previous_refresh_token: Option<String>,
    /// Config as written (revoke endpoint overrides etc.).
    config: TeamProxyConfig,
}

/// The Codex refresh token a new *login* (login / reauth) replaces and should revoke: the
/// previous one, when it differs from the new one. Import never revokes — it copies tokens the
/// local Codex CLI still uses, and revoking the older one could log both out.
pub fn codex_refresh_to_revoke(
    pool: PoolKind,
    previous: Option<&str>,
    new: Option<&str>,
) -> Option<String> {
    if pool != PoolKind::Codex {
        return None;
    }
    let prev = previous.filter(|p| !p.is_empty())?;
    (Some(prev) != new).then(|| prev.to_string())
}

/// After a fresh login replaced an account's tokens, revoke the Codex refresh token it orphaned.
async fn revoke_replaced_login_token(pool: PoolKind, saved: &SavedAccount, new_refresh: Option<&str>) {
    if let Some(rt) = codex_refresh_to_revoke(pool, saved.previous_refresh_token.as_deref(), new_refresh) {
        let _ = revoke_codex_refresh_token(&rt, saved.config.codex_revoke_url.as_deref()).await;
    }
}

/// Save a logged-in / imported OAuth account through `plan_oauth_import` (metadata merge,
/// `subscriptionDisabled` reset) and tell a running server. Revoking a replaced token is the
/// caller's decision (login / reauth do, import does not). With `must_replace = Some(name)`
/// the plan has to land on that existing account (reauth) or nothing is written.
async fn save_oauth_account(
    pool: PoolKind,
    config_path: &Path,
    input: OAuthImportInput,
    must_replace: Option<&str>,
) -> Result<SavedAccount> {
    let mut saved_name = String::new();
    let mut old_refresh: Option<String> = None;
    let updated_cfg = atomic_config_update(config_path, pool, |c| {
        let planned = plan_oauth_import(&c.accounts, input.clone());
        if let Some(want) = must_replace {
            let target_idx = c.accounts.iter().position(|a| a.name == want);
            if planned.index.is_none() || planned.index != target_idx {
                return Err(anyhow!("로그인한 계정이 \"{want}\"과 일치하지 않아 중단했습니다."));
            }
        }
        saved_name = planned.account.name.clone();
        old_refresh = planned.previous_refresh_token;
        match planned.index {
            Some(i) => c.accounts[i] = planned.account,
            None => c.accounts.push(planned.account),
        }
        Ok(())
    })?;

    let applied = notify_running_server_sync(config_path, &updated_cfg).await;
    Ok(SavedAccount {
        name: saved_name,
        applied,
        previous_refresh_token: old_refresh,
        config: updated_cfg,
    })
}

async fn cmd_import(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let file = flag_value(args, "--file");
    let preferred_name = flag_value(args, "--name");
    let cfg = load_or_create_config(config_path, pool)?;

    let mut grok_client_id: Option<String> = None;
    let mut input = match pool {
        PoolKind::Anthropic => {
            let src = file.as_deref().unwrap_or("~/.claude/.credentials.json");
            let creds = import_claude_credentials(src)?;
            let profile = fetch_profile(&creds.access_token, None).await;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Anthropic,
                source: "import".to_string(),
                account_uuid: profile.account_uuid,
                account_id: None,
                email: profile.email,
                team_id: None,
                plan_type: creds.subscription_type,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: creds.refresh_token,
                id_token: None,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Codex => {
            let src = file.as_deref().unwrap_or("~/.codex/auth.json");
            codex_import_input(preferred_name, "import", import_codex_credentials(src)?)
        }
        PoolKind::Agy => {
            let creds = if let Some(ref f) = file {
                let raw = std::fs::read_to_string(teamproxy_platform::expand_tilde(f))?;
                let stored = parse_agy_stored_login(&raw)?;
                parse_agy_credentials(&stored)?
            } else {
                read_agy_keychain_login()?
            };
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Agy,
                source: "import".to_string(),
                account_uuid: Some(creds.account_uuid),
                account_id: None,
                email: creds.email,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Grok => {
            let path = file.as_deref().map(teamproxy_platform::expand_tilde);
            let creds = read_grok_auth_file(path.as_deref(), cfg.grok_oauth_client_id.as_deref())?;
            grok_client_id = creds.client_id.clone();
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Grok,
                source: "import".to_string(),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: creds.email,
                team_id: creds.team_id,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: creds.id_token,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Cursor => {
            let path = file.as_deref().map(teamproxy_platform::expand_tilde);
            let creds = read_cursor_local_login(path.as_deref())?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Cursor,
                source: "import".to_string(),
                account_uuid: creds.account_uuid,
                account_id: None,
                email: None,
                team_id: None,
                plan_type: None,
                tier_id: None,
                project_id: None,
                access_token: creds.access_token,
                refresh_token: Some(creds.refresh_token),
                id_token: None,
                expires_at: creds.expires_at,
            }
        }
        PoolKind::Gateway => {
            return Err(anyhow!(
                "게이트웨이 풀은 `teamgateway add --preset <openrouter|opengateway|custom> --name <이름> --api-key <키>`로 추가하세요."
            ));
        }
    };
    enrich_oauth_input(pool, config_path, &cfg, &mut input, grok_client_id.as_deref()).await?;

    let saved = save_oauth_account(pool, config_path, input, None).await?;
    if as_json {
        println!(
            "{}",
            json!({ "ok": true, "account": saved.name, "applied": saved.applied })
        );
    } else {
        println!(
            "[{}] 계정 \"{}\" 가져오기 완료 (반영: {}).",
            pool.display_title(),
            saved.name,
            saved.applied
        );
    }
    Ok(0)
}

async fn cmd_add_gateway(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    if pool != PoolKind::Gateway {
        return Err(anyhow!(
            "`add` 명령은 게이트웨이 풀(teamgateway) 전용입니다. 다른 풀은 `login` 또는 `import`를 사용하세요."
        ));
    }
    let as_json = has_flag(args, "--json");
    let preset_raw = flag_value(args, "--preset").unwrap_or_else(|| "openrouter".to_string());
    let preset = GatewayPreset::from_str_loose(&preset_raw).ok_or_else(|| {
        anyhow!("지원하지 않는 프리셋입니다({preset_raw}). openrouter | opengateway | custom 중 하나를 선택하세요.")
    })?;
    let api_key = flag_value(args, "--api-key")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("--api-key <키> 옵션이 필요합니다."))?;
    let raw_url = flag_value(args, "--url")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if preset == GatewayPreset::Custom && raw_url.is_none() {
        return Err(anyhow!("custom 프리셋은 --url <Base URL> 옵션이 필수입니다."));
    }
    let resolved_url = resolve_account_base_url(
        raw_url.as_deref(),
        Some(preset.id()),
        pool.default_upstream(),
    );
    // Validate URL syntax eagerly.
    teamproxy_core::providers::gateway::join_gateway_upstream_url(&resolved_url, "/v1/models")?;

    let default_model = flag_value(args, "--model")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let http_referer = flag_value(args, "--referer")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let x_title = flag_value(args, "--title")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut saved_name = flag_value(args, "--name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();

    let updated = atomic_config_update(config_path, pool, |c| {
        if saved_name.is_empty() {
            for i in 1..=999 {
                let cand = format!("{}-{i}", preset.id());
                if !c.accounts.iter().any(|a| a.name == cand) {
                    saved_name = cand;
                    break;
                }
            }
        }
        if c.accounts.iter().any(|a| a.name == saved_name) {
            return Err(anyhow!("계정 이름 \"{saved_name}\"이 이미 존재합니다."));
        }
        c.provider = Some(pool.as_provider_str().to_string());
        c.accounts.push(AccountConfig {
            name: saved_name.clone(),
            account_type: "apikey".to_string(),
            provider: Some(pool.as_provider_str().to_string()),
            source: Some("gateway".to_string()),
            plan_type: Some(preset.short_badge().to_string()),
            api_key: Some(api_key.clone()),
            enabled: Some(true),
            gateway_preset: Some(preset.id().to_string()),
            base_url: Some(resolved_url.clone()),
            default_model: default_model.clone(),
            http_referer: http_referer.clone(),
            x_title: x_title.clone(),
            ..Default::default()
        });
        Ok(())
    })?;

    let applied = notify_running_server_sync(config_path, &updated).await;
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "pool": pool.pool_key(),
                "account": saved_name,
                "preset": preset.id(),
                "baseUrl": resolved_url,
                "defaultModel": default_model,
                "applied": applied,
            })
        );
    } else {
        println!(
            "[TeamGateway] {} 계정 \"{saved_name}\" 추가 완료 ({resolved_url}, 반영: {applied}).",
            preset.display_name()
        );
    }
    Ok(0)
}

/// Whether a fresh login is the same account as `target`: the account UUID when the target
/// has one, else the e-mail (the target's stored e-mail, or its name when it was named by e-mail).
pub fn reauth_identity_matches(
    target: &AccountConfig,
    login_uuid: Option<&str>,
    login_email: Option<&str>,
) -> bool {
    match target.account_uuid.as_deref().filter(|u| !u.is_empty()) {
        Some(uuid) => login_uuid == Some(uuid),
        None => {
            let want = target.email.as_deref().unwrap_or(&target.name);
            login_email.is_some_and(|e| e.eq_ignore_ascii_case(want))
        }
    }
}

async fn cmd_reauth(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    if pool == PoolKind::Gateway {
        return Err(anyhow!("게이트웨이 풀은 API 키 계정이라 재인증이 없습니다."));
    }
    let pos = positional_args(args, &["--config"]);
    let name = pos
        .first()
        .ok_or_else(|| anyhow!("재인증할 계정 이름을 지정하세요: {} reauth <이름>", pool.cli_name()))?;
    let cfg = load_or_create_config(config_path, pool)?;
    let target = cfg
        .accounts
        .iter()
        .find(|a| a.name == *name)
        .ok_or_else(|| anyhow!("계정 \"{name}\"을 찾을 수 없습니다."))?
        .clone();
    if target.account_type != "oauth" {
        return Err(anyhow!("계정 \"{name}\"은 OAuth 계정이 아닙니다."));
    }
    if target.enabled == Some(false) {
        return Err(anyhow!("계정 \"{name}\"이 비활성 상태입니다."));
    }

    // Re-login with the same flow as `login` (JSON events in --json mode), then verify the
    // identity before anything is overwritten.
    let mut input = oauth_login_input(
        pool,
        config_path,
        &cfg,
        Some(target.name.clone()),
        has_flag(args, "--device-auth"),
        as_json,
    )
    .await?;
    if !reauth_identity_matches(&target, input.account_uuid.as_deref(), input.email.as_deref()) {
        return Err(anyhow!("로그인한 계정이 \"{name}\"과 일치하지 않아 중단했습니다."));
    }
    input.source = "reauth".to_string();
    let new_refresh = input.refresh_token.clone();
    let saved = save_oauth_account(pool, config_path, input, Some(&target.name)).await?;
    revoke_replaced_login_token(pool, &saved, new_refresh.as_deref()).await;
    if as_json {
        println!("{}", format_login_done_ok(&saved.name, Some(saved.applied)));
    } else {
        println!(
            "[{}] 계정 \"{}\" 재인증 완료 (반영: {}).",
            pool.display_title(),
            saved.name,
            saved.applied
        );
    }
    Ok(0)
}

/// `--header "Name: value"` → `(Name, value)`; the name must be a valid HTTP token.
pub fn parse_header_arg(raw: &str) -> Result<(String, String)> {
    let (name, value) = raw
        .split_once(':')
        .ok_or_else(|| anyhow!("--header는 \"이름: 값\" 꼴이어야 합니다: {raw}"))?;
    let name = name.trim();
    let value = value.trim();
    http::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| anyhow!("헤더 이름이 올바르지 않습니다: {name}"))?;
    http::header::HeaderValue::from_str(value)
        .map_err(|_| anyhow!("헤더 값이 올바르지 않습니다: {name}"))?;
    Ok((name.to_string(), value.to_string()))
}

async fn cmd_api(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let cfg = load_or_create_config(config_path, pool)?;
    let pos = positional_args(args, &["--config", "--data", "--header"]);
    if pos.len() < 2 {
        return Err(anyhow!("사용법: {} api <METHOD> <PATH> [--data JSON]", pool.cli_name()));
    }
    let method: Method = pos[0].to_uppercase().parse()?;
    let path = &pos[1];
    if !teamproxy_server::is_origin_form_target(path) {
        return Err(anyhow!("PATH는 `/`로 시작하는 origin-form이어야 합니다."));
    }
    let headers = flag_values(args, "--header")
        .iter()
        .map(|h| parse_header_arg(h))
        .collect::<Result<Vec<_>>>()?;
    // Remote client mode talks to the remote pool with its token; local mode to the live port.
    let (base_url, api_key) = match cfg.client {
        Some(ref client) => (client.url.trim_end_matches('/').to_string(), Some(client.token.clone())),
        None => {
            let port = probe_running_server(config_path, &cfg)
                .await
                .map(|(p, _, _)| p)
                .unwrap_or_else(|| cfg.effective_port());
            (format!("http://127.0.0.1:{port}"), cfg.proxy.api_key.clone())
        }
    };
    let client = build_http_client(Some(Duration::from_secs(60)), false)?;
    let mut req = client.request(method, format!("{base_url}{path}"));
    if let Some(ref key) = api_key {
        req = req.header("x-api-key", key);
    }
    let has_content_type = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
    for (k, v) in &headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(data) = flag_value(args, "--data") {
        if !has_content_type {
            req = req.header("content-type", "application/json");
        }
        req = req.body(data);
    }
    let resp = req.send().await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    println!("{text}");
    Ok(if status.is_success() { 0 } else { 1 })
}

// ── Status, accounts, and account management commands ────────────────────

/// Enrich a remote `/teamproxy/status` JSON payload with local-mode `--json` parity fields
/// (`currentAccount`, `usableCount`, `totalCount`, `fiveHour`, `sevenDay`, `plan`, `type`,
/// `provider`, `quotaStale`, `rateLimitedUntil`, `error`) while preserving all remote fields.
fn enrich_remote_status_json(pool: PoolKind, data: &mut Value) {
    let Some(obj) = data.as_object_mut() else {
        return;
    };
    let mut current_account: Option<String> = None;
    let mut usable_count: usize = 0;
    let mut total_count: usize = 0;

    if let Some(arr) = obj.get_mut("accounts").and_then(|v| v.as_array_mut()) {
        total_count = arr.len();
        for acct in arr.iter_mut() {
            let Some(a) = acct.as_object_mut() else {
                continue;
            };
            let enabled = a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
            let usable = a.get("usable").and_then(|v| v.as_bool()).unwrap_or(false);
            if enabled && usable {
                usable_count += 1;
            }
            if current_account.is_none()
                && a.get("active").and_then(|v| v.as_bool()) == Some(true)
            {
                current_account = a
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
            if !a.contains_key("type") {
                a.insert("type".to_string(), json!("oauth"));
            }
            if !a.contains_key("provider") {
                a.insert("provider".to_string(), json!(pool.as_provider_str()));
            }
            if !a.contains_key("plan") {
                let plan = a.get("tag").cloned().unwrap_or(Value::Null);
                a.insert("plan".to_string(), plan);
            }
            if !a.contains_key("quotaStale") {
                let stale = a.get("stale").cloned().unwrap_or(json!(false));
                a.insert("quotaStale".to_string(), stale);
            }
            if !a.contains_key("fiveHour") {
                let fh = a
                    .get("session")
                    .and_then(|s| s.as_object())
                    .map(|s| {
                        json!({
                            "usedPct": s.get("pct").cloned().unwrap_or(Value::Null),
                            "resetsAt": s.get("resetsAt").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .unwrap_or(Value::Null);
                a.insert("fiveHour".to_string(), fh);
            }
            if !a.contains_key("sevenDay") {
                let sd = a
                    .get("weekly")
                    .and_then(|w| w.as_object())
                    .map(|w| {
                        json!({
                            "usedPct": w.get("pct").cloned().unwrap_or(Value::Null),
                            "resetsAt": w.get("resetsAt").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .unwrap_or(Value::Null);
                a.insert("sevenDay".to_string(), sd);
            }
            if !a.contains_key("rateLimitedUntil") {
                a.insert("rateLimitedUntil".to_string(), Value::Null);
            }
            if !a.contains_key("error") {
                // Same value local mode reports: the cause (`auth-revoked`, …) when known.
                let err_val = if a.get("state").and_then(|v| v.as_str()) == Some("error") {
                    a.get("errorReason")
                        .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                        .cloned()
                        .unwrap_or_else(|| json!("error"))
                } else {
                    Value::Null
                };
                a.insert("error".to_string(), err_val);
            }
        }
    }

    obj.insert("ok".to_string(), json!(true));
    obj.insert("running".to_string(), json!(true));
    obj.insert("remote".to_string(), json!(true));
    obj.insert(
        "currentAccount".to_string(),
        current_account.map(Value::String).unwrap_or(Value::Null),
    );
    obj.insert("usableCount".to_string(), json!(usable_count));
    obj.insert("totalCount".to_string(), json!(total_count));
}

async fn cmd_status(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));

    if let Some(ref client) = cfg.client {
        let mut data = remote_call(client, Method::GET, "/teamproxy/status", None).await?;
        if as_json {
            enrich_remote_status_json(pool, &mut data);
            println!("{data}");
        } else {
            println!("{} (원격: {})", pool.display_title(), client.url);
            for line in render_pool_table(&data, pool, 100, false, now_ms()) {
                println!("{line}");
            }
        }
        return Ok(0);
    }

    let live = probe_running_server(config_path, &cfg).await;
    let running = live.is_some();
    let (port, pid, live_status) = match live {
        Some((p, pid, val)) => (p, pid, Some(val)),
        None => (cfg.effective_port(), None, None),
    };
    let views = account_views(&cfg.accounts, live_status.as_ref());
    let usable_count = live_status
        .as_ref()
        .and_then(|s| s.get("usableCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let current_account = live_status
        .as_ref()
        .and_then(|s| s.get("currentAccount"))
        .cloned()
        .unwrap_or(Value::Null);
    let manual_account = live_status
        .as_ref()
        .and_then(|s| s.get("manualAccount"))
        .cloned()
        .unwrap_or(Value::Null);
    let byok = live_status
        .as_ref()
        .and_then(|s| s.get("byok"))
        .cloned()
        .unwrap_or(Value::Null);

    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "running": running,
                "pool": pool.pool_key(),
                "port": port,
                "pid": pid,
                "currentAccount": current_account,
                "manualAccount": manual_account,
                "usableCount": usable_count,
                "totalCount": cfg.accounts.len(),
                "switchThreshold": cfg.effective_switch_threshold(),
                "byok": byok,
                "accounts": views,
            })
        );
    } else if let Some(ref ls) = live_status {
        println!(
            "{} | 실행 중 (포트 {port}, pid {:?})",
            pool.display_title(),
            pid
        );
        for line in render_pool_table(ls, pool, 100, false, now_ms()) {
            println!("{line}");
        }
    } else {
        println!(
            "{} | 중지됨 (설정 계정 {}개, 포트 {port})",
            pool.display_title(),
            cfg.accounts.len()
        );
        for v in &views {
            println!(
                "  {}. {} [{}] enabled={}",
                v.n, v.name, v.account_type, v.enabled
            );
        }
    }
    Ok(0)
}

async fn cmd_accounts(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));

    if let Some(ref client) = cfg.client {
        let mut data = remote_call(client, Method::GET, "/teamproxy/status", None).await?;
        if as_json {
            enrich_remote_status_json(pool, &mut data);
            let accounts = data.get("accounts").cloned().unwrap_or_else(|| json!([]));
            println!(
                "{}",
                json!({
                    "ok": true,
                    "running": true,
                    "remote": true,
                    "pool": pool.pool_key(),
                    "currentAccount": data.get("currentAccount").cloned().unwrap_or(Value::Null),
                    "usableCount": data.get("usableCount").cloned().unwrap_or(json!(0)),
                    "totalCount": data.get("totalCount").cloned().unwrap_or(json!(0)),
                    "accounts": accounts,
                })
            );
        } else {
            for line in render_pool_table(&data, pool, 100, false, now_ms()) {
                println!("{line}");
            }
        }
        return Ok(0);
    }

    let live = probe_running_server(config_path, &cfg).await;
    let running = live.is_some();
    let views = account_views(&cfg.accounts, live.as_ref().map(|(_, _, v)| v));
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "running": running,
                "pool": pool.pool_key(),
                "accounts": views,
            })
        );
    } else if views.is_empty() {
        println!("등록된 계정이 없습니다. `{} login`으로 추가하세요.", pool.cli_name());
    } else {
        for v in &views {
            println!(
                "{}. {} ({}) enabled={} priority={:?} usable={:?}",
                v.n, v.name, v.account_type, v.enabled, v.priority, v.usable
            );
        }
    }
    Ok(0)
}

/// The remote pool's current account number for `name` (the `n` its account routes take).
async fn remote_account_n(client: &RemoteClientConfig, name: &str) -> Result<Option<u64>> {
    let st = remote_call(client, Method::GET, "/teamproxy/status", None).await?;
    Ok(st
        .get("accounts")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|a| a.get("name").and_then(|v| v.as_str()) == Some(name))
        })
        .and_then(|a| a.get("n").and_then(|v| v.as_u64())))
}

fn remote_account_not_found(name: &str, as_json: bool) -> Result<i32> {
    if as_json {
        return Ok(emit_json_err(
            "account_not_found",
            &format!("원격 계정 \"{name}\"을 찾을 수 없습니다."),
        ));
    }
    Err(anyhow!("원격 계정 \"{name}\"을 찾을 수 없습니다."))
}

fn mark_remote_applied(res: &mut Value) {
    if let Some(obj) = res.as_object_mut() {
        obj.entry("ok".to_string()).or_insert(json!(true));
        obj.entry("applied".to_string()).or_insert(json!("remote"));
    }
}

async fn cmd_remove(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let pos = positional_args(args, &["--config"]);
    let target = pos
        .first()
        .ok_or_else(|| anyhow!("사용법: {} remove <계정 이름>", pool.cli_name()))?;
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    if let Some(ref client) = cfg.client {
        let Some(n) = remote_account_n(client, target).await? else {
            return remote_account_not_found(target, as_json);
        };
        let mut res = remote_call(
            client,
            Method::POST,
            &format!("/teamproxy/accounts/{n}/remove"),
            Some(&json!({ "name": target })),
        )
        .await?;
        if as_json {
            mark_remote_applied(&mut res);
            println!("{res}");
        } else {
            println!("[{}] 원격 계정 \"{target}\" 삭제 완료.", pool.display_title());
        }
        return Ok(0);
    }
    let mut found = false;
    let updated = atomic_config_update(config_path, pool, |c| {
        if let Some(idx) = c.accounts.iter().position(|a| a.name == *target) {
            c.accounts.remove(idx);
            found = true;
        }
        Ok(())
    })?;
    if !found {
        if as_json {
            return Ok(emit_json_err(
                "account_not_found",
                &format!("Account \"{target}\" not found"),
            ));
        }
        return Err(anyhow!("계정 \"{target}\"을 찾을 수 없습니다."));
    }
    let applied = notify_running_server_sync(config_path, &updated).await;
    if as_json {
        println!("{}", json!({ "ok": true, "account": target, "applied": applied }));
    } else {
        println!("[{}] 계정 \"{target}\" 삭제 완료 (반영: {applied}).", pool.display_title());
    }
    Ok(0)
}

async fn cmd_toggle_enabled(
    pool: PoolKind,
    config_path: &Path,
    args: &[String],
    enable: bool,
) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let pos = positional_args(args, &["--config"]);
    let target = pos.first().ok_or_else(|| {
        anyhow!(
            "사용법: {} {} <계정 이름>",
            pool.cli_name(),
            if enable { "enable" } else { "disable" }
        )
    })?;
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    if let Some(ref client) = cfg.client {
        let Some(n) = remote_account_n(client, target).await? else {
            return remote_account_not_found(target, as_json);
        };
        let action = if enable { "enable" } else { "disable" };
        let mut res = remote_call(
            client,
            Method::POST,
            &format!("/teamproxy/accounts/{n}/{action}"),
            Some(&json!({ "name": target })),
        )
        .await?;
        if as_json {
            mark_remote_applied(&mut res);
            println!("{res}");
        } else {
            println!("[{}] 원격 계정 \"{target}\" {} 완료.", pool.display_title(), if enable { "활성화" } else { "비활성화" });
        }
        return Ok(0);
    }

    let mut found = false;
    let updated = atomic_config_update(config_path, pool, |c| {
        if let Some(idx) = c.accounts.iter().position(|a| a.name == *target) {
            apply_account_action_to_config(
                &mut c.accounts,
                idx,
                if enable { "enable" } else { "disable" },
                None,
            );
            found = true;
        }
        Ok(())
    })?;
    if !found {
        if as_json {
            return Ok(emit_json_err(
                "account_not_found",
                &format!("Account \"{target}\" not found"),
            ));
        }
        return Err(anyhow!("계정 \"{target}\"을 찾을 수 없습니다."));
    }
    let applied = notify_running_server_sync(config_path, &updated).await;
    if as_json {
        println!(
            "{}",
            json!({ "ok": true, "account": target, "enabled": enable, "applied": applied })
        );
    } else {
        println!(
            "[{}] 계정 \"{target}\" {} 완료 (반영: {applied}).",
            pool.display_title(),
            if enable { "활성화" } else { "비활성화" }
        );
    }
    Ok(0)
}

async fn cmd_priority(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let pos = positional_args(args, &["--config"]);
    if pos.len() < 2 {
        return Err(anyhow!(
            "사용법: {} priority <계정 이름> <숫자|top|auto>",
            pool.cli_name()
        ));
    }
    let target = &pos[0];
    let parsed = parse_priority(&Value::String(pos[1].clone()))
        .ok_or_else(|| anyhow!("잘못된 우선순위 값입니다: {}", pos[1]))?;

    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    if let Some(ref client) = cfg.client {
        let Some(n) = remote_account_n(client, target).await? else {
            return remote_account_not_found(target, as_json);
        };
        let mut res = remote_call(
            client,
            Method::POST,
            &format!("/teamproxy/accounts/{n}/priority"),
            Some(&json!({ "name": target, "priority": pos[1] })),
        )
        .await?;
        if as_json {
            mark_remote_applied(&mut res);
            println!("{res}");
        } else {
            println!("[{}] 원격 계정 \"{target}\" 우선순위 {} 설정 완료.", pool.display_title(), pos[1]);
        }
        return Ok(0);
    }

    let mut found = false;
    let mut new_prio: Option<i64> = None;
    let mut tied = Vec::new();
    let updated = atomic_config_update(config_path, pool, |c| {
        if let Some(idx) = c.accounts.iter().position(|a| a.name == *target) {
            apply_account_action_to_config(&mut c.accounts, idx, "priority", Some(&parsed));
            new_prio = c.accounts[idx].priority;
            tied = tied_with(&c.accounts, idx);
            found = true;
        }
        Ok(())
    })?;
    if !found {
        if as_json {
            return Ok(emit_json_err(
                "account_not_found",
                &format!("Account \"{target}\" not found"),
            ));
        }
        return Err(anyhow!("계정 \"{target}\"을 찾을 수 없습니다."));
    }
    let applied = notify_running_server_sync(config_path, &updated).await;
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "account": target,
                "priority": new_prio,
                "tiedWith": tied,
                "applied": applied,
            })
        );
    } else {
        println!(
            "[{}] 계정 \"{target}\" 우선순위 {:?} 설정 완료 (반영: {applied}).",
            pool.display_title(),
            new_prio
        );
        if !tied.is_empty() {
            println!("  참고: {}과 같은 순번입니다.", tied.join(", "));
        }
    }
    Ok(0)
}

/// A non-2xx control-API answer as the command's failure (never reported as success).
fn http_failure(code: &str, status: reqwest::StatusCode, body: &Value, as_json: bool) -> Result<i32> {
    let detail = body
        .get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(|v| v.as_str())
        .or_else(|| body.get("message").and_then(|v| v.as_str()))
        .unwrap_or("");
    let msg = if detail.is_empty() {
        format!("서버가 HTTP {}로 거절했습니다.", status.as_u16())
    } else {
        format!("서버가 HTTP {}로 거절했습니다: {detail}", status.as_u16())
    };
    if as_json {
        return Ok(emit_json_err(code, &msg));
    }
    Err(anyhow!(msg))
}

async fn cmd_use(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let pos = positional_args(args, &["--config"]);
    let target = pos
        .first()
        .ok_or_else(|| anyhow!("사용법: {} use <번호|이름|auto>", pool.cli_name()))?;
    let cfg = load_or_create_config(config_path, pool)?;

    let (base_url, api_key, remote_mode) = if let Some(ref client) = cfg.client {
        (client.url.clone(), client.token.clone(), true)
    } else {
        let Some((port, _, _)) = probe_running_server(config_path, &cfg).await else {
            if as_json {
                return Ok(emit_json_err("not_running", "Server is not running"));
            }
            return Err(anyhow!("실행 중인 서버가 없습니다."));
        };
        (
            format!("http://127.0.0.1:{port}"),
            cfg.proxy.api_key.clone().unwrap_or_default(),
            false,
        )
    };
    let client = build_http_client(Some(Duration::from_secs(10)), false)?;

    if target.eq_ignore_ascii_case("auto") {
        let resp = client
            .post(format!("{base_url}/teamproxy/use/auto"))
            .header("x-api-key", &api_key)
            .send()
            .await?;
        let st = resp.status();
        let val: Value = resp.json().await.unwrap_or(Value::Null);
        if !st.is_success() {
            return http_failure("use_auto_failed", st, &val, as_json);
        }
        if as_json {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "released": val.get("released").cloned().unwrap_or(Value::Null),
                    "account": val.get("current").cloned().unwrap_or(Value::Null),
                    "manual": false,
                    "applied": if remote_mode { "remote" } else { "live" },
                })
            );
        } else {
            println!("[{}] 자동 선택 순서로 복귀했습니다.", pool.display_title());
        }
        return Ok(0);
    }

    let status_resp = client
        .get(format!("{base_url}/teamproxy/status"))
        .header("x-api-key", &api_key)
        .send()
        .await?;
    let status_code = status_resp.status();
    let status_val: Value = status_resp.json().await.unwrap_or(Value::Null);
    if !status_code.is_success() {
        return http_failure("status_failed", status_code, &status_val, as_json);
    }
    let accounts = status_val
        .get("accounts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let chosen = if let Ok(num) = target.parse::<usize>() {
        accounts
            .iter()
            .find(|a| a.get("n").and_then(|v| v.as_u64()) == Some(num as u64))
    } else {
        accounts
            .iter()
            .find(|a| a.get("name").and_then(|v| v.as_str()) == Some(target.as_str()))
    };
    let Some(acct) = chosen else {
        if as_json {
            return Ok(emit_json_err("account_not_found", "계정을 찾을 수 없습니다."));
        }
        return Err(anyhow!("계정 \"{target}\"을 찾을 수 없습니다."));
    };
    let n = acct.get("n").and_then(|v| v.as_u64()).unwrap_or(1);
    let name = acct.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let resp = client
        .post(format!("{base_url}/teamproxy/accounts/{n}/use"))
        .header("x-api-key", &api_key)
        .json(&json!({ "name": name }))
        .send()
        .await?;
    let st = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !st.is_success() {
        let code = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("use_failed");
        let reason = body
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("unusable");
        if as_json {
            return Ok(emit_json_err(code, &format!("{name}: {reason}")));
        }
        return Err(anyhow!("{name}: 지금 사용할 수 없습니다 ({reason})."));
    }
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "account": name,
                "n": n,
                "manual": true,
                "applied": if remote_mode { "remote" } else { "live" },
            })
        );
    } else {
        println!("[{}] 수동 계정 \"{name}\"({n}번)으로 전환했습니다 (순번은 그대로).", pool.display_title());
    }
    Ok(0)
}

async fn cmd_reload(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let cfg = load_or_create_config(config_path, pool)?;
    if let Some(ref client) = cfg.client {
        let data = remote_call(client, Method::POST, "/teamproxy/reload", None).await?;
        if as_json {
            println!("{data}");
        } else {
            println!("[{}] 원격 풀 쿼터 재측정 완료: {data}", pool.display_title());
        }
        return Ok(0);
    }
    let Some((port, _, _)) = probe_running_server(config_path, &cfg).await else {
        if as_json {
            return Ok(emit_json_err("not_running", "Server is not running"));
        }
        return Err(anyhow!("실행 중인 서버가 없습니다."));
    };
    let client = build_http_client(Some(Duration::from_secs(30)), false)?;
    let mut req = client.post(format!("http://127.0.0.1:{port}/teamproxy/reload"));
    if let Some(ref key) = cfg.proxy.api_key {
        req = req.header("x-api-key", key);
    }
    let resp = req.send().await?;
    let st = resp.status();
    let val: Value = resp.json().await.unwrap_or(Value::Null);
    if !st.is_success() {
        if as_json {
            return Ok(emit_json_err(
                "reload_failed",
                val.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Reload failed"),
            ));
        }
        return Err(anyhow!("재측정 실패 (HTTP {})", st.as_u16()));
    }
    if as_json {
        println!(
            "{}",
            json!({
                "ok": true,
                "measured": val.get("measured").cloned().unwrap_or(json!(0)),
                "targets": val.get("targets").cloned().unwrap_or(json!(0)),
                "total": val.get("total").cloned().unwrap_or(json!(0)),
                "unmeasured": val.get("unmeasured").cloned().unwrap_or_else(|| json!([])),
            })
        );
    } else {
        println!(
            "[{}] 쿼터 재측정 완료: {}/{} 계정 측정.",
            pool.display_title(),
            val.get("measured").and_then(|v| v.as_u64()).unwrap_or(0),
            val.get("targets").and_then(|v| v.as_u64()).unwrap_or(0)
        );
    }
    Ok(0)
}

async fn cmd_subscription(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let pos = positional_args(args, &["--config", "--ends-on"]);
    if pos.len() < 2 {
        return Err(anyhow!(
            "사용법: {} subscription <계정> <cancel|clear|disabled|ok> [--ends-on YYYY-MM-DD]",
            pool.cli_name()
        ));
    }
    let selector = &pos[0];
    let action = pos[1].as_str();
    let ends_on = flag_value(args, "--ends-on");

    let mut matched_name = String::new();
    let updated = atomic_config_update(config_path, pool, |c| {
        let matches: Vec<usize> = c
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| selector_matches(&a.name, a.email.as_deref(), selector))
            .map(|(i, _)| i)
            .collect();
        if matches.len() != 1 {
            return Err(anyhow!(
                "계정 \"{selector}\"을 정확히 1개 찾지 못했습니다 ({}개 일치).",
                matches.len()
            ));
        }
        let idx = matches[0];
        matched_name = c.accounts[idx].name.clone();
        match action {
            "cancel" => {
                if pool != PoolKind::Codex {
                    return Err(anyhow!("cancel은 Codex 풀에서만 지원됩니다."));
                }
                let ends_at = match ends_on.as_deref() {
                    Some(d) => Some(cancellation_ends_at(d, None)?),
                    None => None,
                };
                c.accounts[idx].subscription_cancellation =
                    Some(apply_subscription_cancellation(ends_at.as_deref(), now_ms())?);
            }
            "clear" => {
                c.accounts[idx].subscription_cancellation = None;
            }
            "disabled" => {
                c.accounts[idx].subscription_disabled = Some(true);
            }
            "ok" => {
                c.accounts[idx].subscription_disabled = None;
            }
            other => return Err(anyhow!("알 수 없는 subscription 동작: {other}")),
        }
        Ok(())
    })?;
    let applied = notify_running_server_sync(config_path, &updated).await;
    if as_json {
        println!(
            "{}",
            json!({ "ok": true, "account": matched_name, "action": action, "applied": applied })
        );
    } else {
        println!(
            "[{}] 계정 \"{matched_name}\" 구독 상태({action}) 저장 완료 (반영: {applied}).",
            pool.display_title()
        );
    }
    Ok(0)
}

async fn cmd_env(pool: PoolKind, config_path: &Path, _args: &[String]) -> Result<i32> {
    let cfg = load_or_create_config(config_path, pool)?;
    let port = cfg.effective_port();
    match pool {
        PoolKind::Anthropic => {
            // No ANTHROPIC_API_KEY: Claude Code would switch from subscription (OAuth) mode to
            // API-key mode; `run` launches it the same way (base URL only).
            println!("export ANTHROPIC_BASE_URL=\"http://127.0.0.1:{port}\"");
        }
        PoolKind::Codex => {
            println!("export TEAMCODEX_BASE_URL=\"http://127.0.0.1:{port}/codex\"");
        }
        PoolKind::Agy => {
            println!("export CLOUD_CODE_URL=\"http://127.0.0.1:{port}\"");
        }
        PoolKind::Grok => {
            println!("export GROK_CLI_CHAT_PROXY_BASE_URL=\"http://127.0.0.1:{port}/v1\"");
        }
        PoolKind::Cursor => {
            println!("export CURSOR_API_ENDPOINT=\"http://localhost:{port}\"");
        }
        PoolKind::Gateway => {
            let default_model = cfg
                .accounts
                .iter()
                .find(|a| a.enabled != Some(false))
                .and_then(|a| a.default_model.as_deref());
            let env_map = build_gateway_run_env(port, cfg.proxy.api_key.as_deref(), default_model);
            let mut keys: Vec<&String> = env_map.keys().collect();
            keys.sort();
            for k in keys {
                println!("export {k}=\"{}\"", env_map[k]);
            }
        }
    }
    Ok(0)
}

// ── BYOK subcommand (shared master key, Basic Auth, and per-pool controls) ─

fn strip_sensitive_byok_fields(val: &mut Value) {
    if let Some(obj) = val.as_object_mut() {
        obj.remove("password");
        obj.remove("passwordHash");
        obj.remove("password_hash");
    }
}

fn read_byok_auth_credentials(args: &[String]) -> Result<(String, String)> {
    let user = flag_value(args, "--user")
        .or_else(|| flag_value(args, "--username"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("--user <아이디>를 지정해야 합니다."))?;
    if user.contains(':') {
        return Err(anyhow!(
            "BYOK Basic Auth 아이디에는 ':' 문자를 사용할 수 없습니다."
        ));
    }
    let pass = if has_flag(args, "--password-stdin") {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
        buf.trim_end_matches(['\r', '\n']).to_string()
    } else if let Some(p) = flag_value(args, "--password") {
        p
    } else {
        return Err(anyhow!(
            "--password <비밀번호> 또는 --password-stdin 중 하나를 지정해야 합니다."
        ));
    };
    if pass.is_empty() {
        return Err(anyhow!("BYOK Basic Auth 비밀번호는 비어 있을 수 없습니다."));
    }
    Ok((user, pass))
}

async fn cmd_byok(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let pos = positional_args(
        args,
        &["--config", "--prefix", "--user", "--username", "--password"],
    );
    let sub = pos.first().map(String::as_str).unwrap_or("status");
    let sub2 = pos.get(1).map(String::as_str);
    let allow_local = has_flag(args, "--allow-local-without-key");
    let is_shared_flag = has_flag(args, "--shared");

    // In remote client mode, manage BYOK directly on the remote TeamProxy server so
    // `/byok/*` calls through the local loopback relay or Tailscale URL succeed immediately.
    let existing_cfg =
        load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    if let Some(ref client) = existing_cfg.client {
        let local_port = existing_cfg.effective_port();
        match sub {
            "on" | "enable" => {
                let body = if allow_local {
                    json!({ "allowLocalWithoutKey": true })
                } else {
                    json!({})
                };
                let mut data =
                    remote_call(client, Method::POST, "/teamproxy/byok/enable", Some(&body)).await?;
                strip_sensitive_byok_fields(&mut data);
                let prefix = data
                    .get("prefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or("/byok");
                let local_base = format_byok_base_url(local_port, prefix);
                let remote_base = format!(
                    "{}{}/v1",
                    client.url.trim_end_matches('/'),
                    prefix.trim_end_matches('/')
                );
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("localBaseUrl".to_string(), json!(local_base));
                    obj.insert("remoteBaseUrl".to_string(), json!(remote_base));
                    obj.insert("baseUrl".to_string(), json!(local_base));
                    obj.insert("applied".to_string(), json!("remote"));
                }
                if as_json {
                    println!("{data}");
                } else {
                    println!(
                        "[{}] 원격 서버({}) BYOK 활성화 완료.",
                        pool.display_title(),
                        client.url
                    );
                    println!("  로컬 중계 Base URL : {local_base}");
                    println!("  원격 Base URL      : {remote_base}");
                    if let Some(k) = data.get("apiKey").and_then(|v| v.as_str()) {
                        println!("  API Key            : {k}");
                    }
                }
                return Ok(0);
            }
            "off" | "disable" => {
                let mut data =
                    remote_call(client, Method::POST, "/teamproxy/byok/disable", None).await?;
                strip_sensitive_byok_fields(&mut data);
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("applied".to_string(), json!("remote"));
                }
                if as_json {
                    println!("{data}");
                } else {
                    println!(
                        "[{}] 원격 서버({}) BYOK를 껐습니다.",
                        pool.display_title(),
                        client.url
                    );
                }
                return Ok(0);
            }
            "rotate" if is_shared_flag => {
                let mut data =
                    remote_call(client, Method::POST, "/teamproxy/byok/shared/rotate", None)
                        .await?;
                strip_sensitive_byok_fields(&mut data);
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("shared".to_string(), json!(true));
                    obj.insert("applied".to_string(), json!("remote"));
                }
                if as_json {
                    println!("{data}");
                } else {
                    println!(
                        "[공용 BYOK] 원격 서버({}) 공용 마스터 키를 재발급했습니다.",
                        client.url
                    );
                    if let Some(k) = data
                        .get("apiKey")
                        .or_else(|| data.get("sharedApiKey"))
                        .and_then(|v| v.as_str())
                    {
                        println!("  마스터 API Key : {k}");
                    }
                    println!("  6개 풀 전체에 즉시 반영됩니다.");
                }
                return Ok(0);
            }
            "rotate" => {
                let mut data =
                    remote_call(client, Method::POST, "/teamproxy/byok/rotate", None).await?;
                strip_sensitive_byok_fields(&mut data);
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("applied".to_string(), json!("remote"));
                }
                if as_json {
                    println!("{data}");
                } else {
                    println!(
                        "[{}] 원격 서버({}) BYOK 키를 재발급했습니다.",
                        pool.display_title(),
                        client.url
                    );
                    if let Some(k) = data.get("apiKey").and_then(|v| v.as_str()) {
                        println!("  API Key : {k}");
                    }
                }
                return Ok(0);
            }
            "shared" => match sub2.unwrap_or("status") {
                "status" => {
                    let mut data =
                        remote_call(client, Method::GET, "/teamproxy/byok/shared/status", None)
                            .await?;
                    strip_sensitive_byok_fields(&mut data);
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("remote".to_string(), json!(true));
                        obj.insert("shared".to_string(), json!(true));
                    }
                    if as_json {
                        println!("{data}");
                    } else {
                        let shared_enabled = data
                            .get("sharedEnabled")
                            .or_else(|| data.get("enabled"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        println!(
                            "[공용 BYOK] 원격({}) 상태: {}",
                            client.url,
                            if shared_enabled { "켜짐" } else { "꺼짐" }
                        );
                        if let Some(k) = data
                            .get("sharedApiKey")
                            .or_else(|| data.get("apiKey"))
                            .and_then(|v| v.as_str())
                        {
                            println!("  마스터 API Key : {k}");
                        }
                        let basic_on = data
                            .get("basicAuthEnabled")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let user = data.get("username").and_then(|v| v.as_str()).unwrap_or("");
                        if basic_on {
                            println!("  Basic Auth     : 켜짐 (사용자: {user})");
                        } else {
                            println!("  Basic Auth     : 꺼짐");
                        }
                    }
                    return Ok(0);
                }
                "rotate" => {
                    let mut data =
                        remote_call(client, Method::POST, "/teamproxy/byok/shared/rotate", None)
                            .await?;
                    strip_sensitive_byok_fields(&mut data);
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("remote".to_string(), json!(true));
                        obj.insert("shared".to_string(), json!(true));
                        obj.insert("applied".to_string(), json!("remote"));
                    }
                    if as_json {
                        println!("{data}");
                    } else {
                        println!(
                            "[공용 BYOK] 원격 서버({}) 공용 마스터 키를 재발급했습니다.",
                            client.url
                        );
                        if let Some(k) = data
                            .get("apiKey")
                            .or_else(|| data.get("sharedApiKey"))
                            .and_then(|v| v.as_str())
                        {
                            println!("  마스터 API Key : {k}");
                        }
                        println!("  6개 풀 전체에 즉시 반영됩니다.");
                    }
                    return Ok(0);
                }
                other => {
                    return Err(anyhow!(
                        "알 수 없는 byok shared 하위 명령: {other} (status|rotate)"
                    ));
                }
            },
            "auth" => match sub2.unwrap_or("") {
                "set" => {
                    let (user, pass) = read_byok_auth_credentials(args)?;
                    let body = json!({ "username": user, "password": pass });
                    let mut data = remote_call(
                        client,
                        Method::POST,
                        "/teamproxy/byok/shared/auth",
                        Some(&body),
                    )
                    .await?;
                    strip_sensitive_byok_fields(&mut data);
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("remote".to_string(), json!(true));
                        obj.insert("applied".to_string(), json!("remote"));
                    }
                    if as_json {
                        println!("{data}");
                    } else {
                        let shown_user = data
                            .get("username")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&user);
                        println!(
                            "[공용 BYOK] 원격 서버({}) HTTP Basic Auth 계정을 설정했습니다.",
                            client.url
                        );
                        println!("  사용자 아이디 : {shown_user}");
                        println!("  6개 풀 전체에 즉시 반영됩니다.");
                    }
                    return Ok(0);
                }
                "clear" => {
                    let body = json!({ "clear": true });
                    let mut data = remote_call(
                        client,
                        Method::POST,
                        "/teamproxy/byok/shared/auth",
                        Some(&body),
                    )
                    .await?;
                    strip_sensitive_byok_fields(&mut data);
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("remote".to_string(), json!(true));
                        obj.insert("applied".to_string(), json!("remote"));
                    }
                    if as_json {
                        println!("{data}");
                    } else {
                        println!(
                            "[공용 BYOK] 원격 서버({}) HTTP Basic Auth 설정을 해제했습니다.",
                            client.url
                        );
                        println!("  6개 풀 전체에 즉시 반영됩니다.");
                    }
                    return Ok(0);
                }
                _ => {
                    return Err(anyhow!(
                        "사용법: {} byok auth set --user <아이디> (--password <비밀번호> | --password-stdin) | clear",
                        pool.cli_name()
                    ));
                }
            },
            "status" => {
                let mut data =
                    remote_call(client, Method::GET, "/teamproxy/byok/status", None).await?;
                strip_sensitive_byok_fields(&mut data);
                let prefix = data
                    .get("prefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or("/byok");
                let local_base = format_byok_base_url(local_port, prefix);
                let remote_base = format!(
                    "{}{}/v1",
                    client.url.trim_end_matches('/'),
                    prefix.trim_end_matches('/')
                );
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("remote".to_string(), json!(true));
                    obj.insert("localBaseUrl".to_string(), json!(local_base));
                    obj.insert("remoteBaseUrl".to_string(), json!(remote_base));
                    obj.insert("baseUrl".to_string(), json!(local_base));
                }
                if as_json {
                    println!("{data}");
                } else {
                    let enabled = data
                        .get("enabled")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    println!(
                        "[{}] 원격({}) BYOK 상태: {}",
                        pool.display_title(),
                        client.url,
                        if enabled { "켜짐" } else { "꺼짐" }
                    );
                    println!("  로컬 중계 Base URL : {local_base}");
                    println!("  원격 Base URL      : {remote_base}");
                    if let Some(k) = data.get("apiKey").and_then(|v| v.as_str()) {
                        println!("  API Key            : {k}");
                    }
                    if let Some(sk) = data.get("sharedApiKey").and_then(|v| v.as_str()) {
                        println!("  공용 마스터 키     : {sk}");
                    }
                    if let Some(basic_on) = data.get("basicAuthEnabled").and_then(|v| v.as_bool()) {
                        let user = data.get("username").and_then(|v| v.as_str()).unwrap_or("");
                        if basic_on {
                            println!("  Basic Auth         : 켜짐 (사용자: {user})");
                        } else {
                            println!("  Basic Auth         : 꺼짐");
                        }
                    }
                }
                return Ok(0);
            }
            _ => {}
        }
    }

    match sub {
        "on" | "enable" => {
            let mut enable_res = None;
            let updated = atomic_config_update(config_path, pool, |cfg| {
                if allow_local {
                    cfg.byok
                        .get_or_insert_with(Default::default)
                        .allow_local_without_key = Some(true);
                }
                if let Some(pfx) = flag_value(args, "--prefix") {
                    cfg.byok.get_or_insert_with(Default::default).prefix = Some(pfx);
                }
                enable_res = Some(enable_byok(cfg));
                Ok(())
            })?;
            let res = enable_res.unwrap();
            let applied = notify_running_server_sync(config_path, &updated).await;
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "enabled": res.enabled,
                        "generated": res.generated,
                        "apiKey": res.api_key,
                        "prefix": res.prefix,
                        "baseUrl": res.base_url,
                        "allowLocalWithoutKey": res.allow_local_without_key,
                        "minUsableAccounts": res.min_usable_accounts,
                        "maxConcurrent": res.max_concurrent,
                        "applied": applied,
                    })
                );
            } else {
                println!(
                    "[{}] BYOK 활성화 완료 ({}, 반영: {applied})",
                    pool.display_title(),
                    if res.generated {
                        "고정 API 키 자동 생성됨"
                    } else {
                        "기존 고정 API 키 유지"
                    }
                );
                println!("  Base URL : {}", res.base_url);
                println!("  API Key  : {}", res.api_key);
                println!("  서드파티 앱에 위 Base URL과 API Key를 그대로 붙여 넣으세요.");
            }
            Ok(0)
        }
        "off" | "disable" => {
            let updated = atomic_config_update(config_path, pool, |cfg| {
                disable_byok(cfg);
                Ok(())
            })?;
            let applied = notify_running_server_sync(config_path, &updated).await;
            if as_json {
                println!(
                    "{}",
                    json!({ "ok": true, "enabled": false, "applied": applied })
                );
            } else {
                println!(
                    "[{}] BYOK를 껐습니다 (기존 고정키는 보존됨, 반영: {applied}).",
                    pool.display_title()
                );
            }
            Ok(0)
        }
        "rotate" if is_shared_flag => {
            let shared_path = get_shared_byok_path();
            let updated = rotate_shared_byok_key(&shared_path)?;
            let basic_auth_enabled = updated.has_basic_auth();
            let username = if basic_auth_enabled {
                updated.username.clone()
            } else {
                String::new()
            };
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "shared": true,
                        "apiKey": updated.api_key,
                        "sharedEnabled": updated.enabled,
                        "sharedConfigPath": shared_path.to_string_lossy(),
                        "basicAuthEnabled": basic_auth_enabled,
                        "username": username,
                    })
                );
            } else {
                println!("[공용 BYOK] 공용 마스터 키를 재발급했습니다.");
                println!("  마스터 API Key : {}", updated.api_key);
                println!("  설정 파일      : {}", shared_path.display());
                println!("  6개 풀 전체에 즉시 반영됩니다.");
            }
            Ok(0)
        }
        "rotate" => {
            let mut fresh = String::new();
            let updated = atomic_config_update(config_path, pool, |cfg| {
                fresh = rotate_byok_key(cfg);
                Ok(())
            })?;
            let applied = notify_running_server_sync(config_path, &updated).await;
            if as_json {
                println!(
                    "{}",
                    json!({ "ok": true, "apiKey": fresh, "applied": applied })
                );
            } else {
                println!(
                    "[{}] 새 BYOK 고정 API 키를 생성해 교체했습니다 (반영: {applied}).",
                    pool.display_title()
                );
                println!("  API Key  : {fresh}");
            }
            Ok(0)
        }
        "shared" => match sub2.unwrap_or("status") {
            "status" => {
                let shared_path = get_shared_byok_path();
                let shared = ensure_shared_byok_config(&shared_path)?;
                let has_shared_key = shared.has_valid_key();
                let shared_api_key_val = if shared.enabled && has_shared_key {
                    Value::String(shared.api_key.clone())
                } else {
                    Value::Null
                };
                let basic_auth_enabled = shared.has_basic_auth();
                let username = if basic_auth_enabled {
                    shared.username.clone()
                } else {
                    String::new()
                };
                if as_json {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "shared": true,
                            "sharedEnabled": shared.enabled,
                            "hasSharedKey": has_shared_key,
                            "sharedApiKey": shared_api_key_val,
                            "apiKey": if shared.enabled && has_shared_key {
                                Value::String(shared.api_key.clone())
                            } else {
                                Value::Null
                            },
                            "prefix": shared.prefix,
                            "minUsableAccounts": shared.min_usable_accounts,
                            "maxConcurrent": shared.max_concurrent,
                            "sharedConfigPath": shared_path.to_string_lossy(),
                            "basicAuthEnabled": basic_auth_enabled,
                            "username": username,
                        })
                    );
                } else {
                    println!(
                        "[공용 BYOK] 상태: {}",
                        if shared.enabled { "켜짐" } else { "꺼짐" }
                    );
                    println!(
                        "  마스터 API Key : {}",
                        if shared.enabled && has_shared_key {
                            shared.api_key.as_str()
                        } else if !shared.enabled {
                            "꺼짐"
                        } else {
                            "미설정"
                        }
                    );
                    if basic_auth_enabled {
                        println!("  Basic Auth     : 켜짐 (사용자: {username})");
                    } else {
                        println!("  Basic Auth     : 꺼짐");
                    }
                    println!("  설정 파일      : {}", shared_path.display());
                }
                Ok(0)
            }
            "rotate" => {
                let shared_path = get_shared_byok_path();
                let updated = rotate_shared_byok_key(&shared_path)?;
                let basic_auth_enabled = updated.has_basic_auth();
                let username = if basic_auth_enabled {
                    updated.username.clone()
                } else {
                    String::new()
                };
                if as_json {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "shared": true,
                            "apiKey": updated.api_key,
                            "sharedEnabled": updated.enabled,
                            "sharedConfigPath": shared_path.to_string_lossy(),
                            "basicAuthEnabled": basic_auth_enabled,
                            "username": username,
                        })
                    );
                } else {
                    println!("[공용 BYOK] 공용 마스터 키를 재발급했습니다.");
                    println!("  마스터 API Key : {}", updated.api_key);
                    println!("  설정 파일      : {}", shared_path.display());
                    println!("  6개 풀 전체에 즉시 반영됩니다.");
                }
                Ok(0)
            }
            other => Err(anyhow!(
                "알 수 없는 byok shared 하위 명령: {other} (status|rotate)"
            )),
        },
        "auth" => match sub2.unwrap_or("") {
            "set" => {
                let (user, pass) = read_byok_auth_credentials(args)?;
                let shared_path = get_shared_byok_path();
                let updated = set_shared_byok_basic_auth(&shared_path, &user, &pass)?;
                let basic_auth_enabled = updated.has_basic_auth();
                let username = if basic_auth_enabled {
                    updated.username.clone()
                } else {
                    String::new()
                };
                if as_json {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "basicAuthEnabled": basic_auth_enabled,
                            "username": username,
                            "sharedConfigPath": shared_path.to_string_lossy(),
                        })
                    );
                } else {
                    println!("[공용 BYOK] HTTP Basic Auth 계정을 설정했습니다.");
                    println!("  사용자 아이디 : {username}");
                    println!("  6개 풀 전체에 즉시 반영됩니다.");
                }
                Ok(0)
            }
            "clear" => {
                let shared_path = get_shared_byok_path();
                let _updated = clear_shared_byok_basic_auth(&shared_path)?;
                if as_json {
                    println!(
                        "{}",
                        json!({
                            "ok": true,
                            "basicAuthEnabled": false,
                            "username": "",
                            "sharedConfigPath": shared_path.to_string_lossy(),
                        })
                    );
                } else {
                    println!("[공용 BYOK] HTTP Basic Auth 설정을 해제했습니다.");
                    println!("  6개 풀 전체에 즉시 반영됩니다.");
                }
                Ok(0)
            }
            _ => Err(anyhow!(
                "사용법: {} byok auth set --user <아이디> (--password <비밀번호> | --password-stdin) | clear",
                pool.cli_name()
            )),
        },
        "status" => {
            let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
            let shared_path = get_shared_byok_path();
            let shared = ensure_shared_byok_config(&shared_path)?;
            let norm = normalize_byok_config_with_shared(cfg.byok.as_ref(), Some(&shared));
            let base_url = format_byok_base_url(cfg.effective_port(), &norm.prefix);
            let stored_key = cfg.byok.as_ref().and_then(|b| b.api_key.clone());
            let has_shared_key = shared.has_valid_key();
            let shared_api_key_val = if shared.enabled && has_shared_key {
                Value::String(shared.api_key.clone())
            } else {
                Value::Null
            };
            let basic_auth_enabled = shared.has_basic_auth();
            let username = if basic_auth_enabled {
                shared.username.clone()
            } else {
                String::new()
            };
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "enabled": norm.enabled,
                        "prefix": norm.prefix,
                        "baseUrl": base_url,
                        "hasKey": !norm.api_key.is_empty() || stored_key.as_deref().is_some_and(|k| !k.is_empty()),
                        "apiKey": if norm.enabled && !norm.api_key.is_empty() {
                            Value::String(norm.api_key.clone())
                        } else {
                            Value::Null
                        },
                        "allowLocalWithoutKey": norm.allow_local_without_key,
                        "minUsableAccounts": norm.min_usable_accounts,
                        "maxConcurrent": norm.max_concurrent,
                        "error": norm.error,
                        "sharedEnabled": shared.enabled,
                        "hasSharedKey": has_shared_key,
                        "sharedApiKey": shared_api_key_val,
                        "sharedConfigPath": shared_path.to_string_lossy(),
                        "basicAuthEnabled": basic_auth_enabled,
                        "username": username,
                    })
                );
            } else {
                println!(
                    "[{}] BYOK 상태: {}",
                    pool.display_title(),
                    if norm.enabled { "켜짐" } else { "꺼짐" }
                );
                println!("  Base URL       : {base_url}");
                if norm.enabled && !norm.api_key.is_empty() {
                    println!("  API Key        : {}", norm.api_key);
                } else if let Some(ref err) = norm.error {
                    println!("  안내           : {err}");
                }
                println!(
                    "  공용 마스터 키 : {}",
                    if shared.enabled && has_shared_key {
                        shared.api_key.as_str()
                    } else if !shared.enabled {
                        "꺼짐"
                    } else {
                        "미설정"
                    }
                );
                if basic_auth_enabled {
                    println!("  Basic Auth     : 켜짐 (사용자: {username})");
                } else {
                    println!("  Basic Auth     : 꺼짐");
                }
                println!("  공용 설정 파일 : {}", shared_path.display());
            }
            Ok(0)
        }
        other => Err(anyhow!(
            "알 수 없는 byok 하위 명령: {other} (on|off|rotate [--shared]|status|shared|auth)"
        )),
    }
}

// ── Remote Tailscale serve & client-mode commands ────────────────────────

/// Run one `tailscale` command; a non-zero exit is an error carrying its stderr.
fn run_tailscale(ts: &Path, args: &[&str]) -> Result<()> {
    let mut cmd = Command::new(ts);
    teamproxy_platform::configure_hidden_command(&mut cmd);
    let out = cmd
        .args(args)
        .output()
        .map_err(|e| anyhow!("tailscale 실행 실패({}): {e}", ts.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!(
            "tailscale {} 실패 (종료 코드 {:?}): {}",
            args.join(" "),
            out.status.code(),
            stderr.trim()
        ));
    }
    Ok(())
}

/// The login (`LoginName`) of the user this machine's tailscale is signed in as, from
/// `tailscale status --json` (`Self.UserID` → `User[<id>].LoginName`).
pub fn parse_tailscale_self_login(status: &Value) -> Option<String> {
    let uid = status.get("Self")?.get("UserID")?;
    let key = match uid {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    status
        .get("User")?
        .get(&key)?
        .get("LoginName")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn detect_tailscale_login(ts: &Path) -> Option<String> {
    let mut cmd = Command::new(ts);
    teamproxy_platform::configure_hidden_command(&mut cmd);
    let out = cmd.args(["status", "--json"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&out.stdout).ok()?;
    parse_tailscale_self_login(&val)
}

async fn cmd_remote(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let pos = positional_args(args, &["--config", "--token-file", "--port", "--allow-login"]);
    let sub = pos.first().map(String::as_str).unwrap_or("status");

    match sub {
        "on" => {
            let port_override = match flag_value(args, "--port") {
                Some(raw) => Some(
                    raw.parse::<u16>()
                        .map_err(|_| anyhow!("--port 값이 올바르지 않습니다: {raw}"))?,
                ),
                None => None,
            };
            let current =
                load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
            let current_remote = current.remote.clone().unwrap_or_default();
            let remote_port = port_override
                .or(current_remote.port)
                .unwrap_or_else(|| pool.default_remote_port());
            let local_port = current.effective_port();
            let ts = default_tailscale_bin();

            // The server only admits listed Tailscale logins, so an empty list would lock
            // everyone out: take `--allow-login`, else keep the saved list, else the login
            // this machine's tailscale is signed in as.
            let explicit: Vec<String> = flag_values(args, "--allow-login")
                .iter()
                .flat_map(|v| v.split(','))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            let allow_logins = if !explicit.is_empty() {
                explicit
            } else if !current_remote.allow_logins.is_empty() {
                current_remote.allow_logins.clone()
            } else {
                let login = detect_tailscale_login(&ts).ok_or_else(|| {
                    anyhow!("허용할 Tailscale 로그인을 찾지 못했습니다. --allow-login <로그인>으로 지정하세요.")
                })?;
                vec![login]
            };

            run_tailscale(
                &ts,
                &[
                    "serve",
                    "--bg",
                    &format!("--https={remote_port}"),
                    &format!("http://127.0.0.1:{local_port}"),
                ],
            )?;
            let updated = atomic_config_update(config_path, pool, |cfg| {
                let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
                rem.enabled = true;
                if rem.token.as_deref().unwrap_or("").is_empty() {
                    rem.token = Some(new_remote_token());
                }
                if let Some(p) = port_override {
                    rem.port = Some(p);
                }
                rem.allow_logins = allow_logins.clone();
                Ok(())
            })?;
            let applied = notify_running_server_sync(config_path, &updated).await;
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "enabled": true,
                        "port": remote_port,
                        "allowLogins": allow_logins,
                        "applied": applied,
                    })
                );
            } else {
                println!(
                    "[{}] 원격 접속(Tailscale serve https:{remote_port} -> 127.0.0.1:{local_port})을 켰습니다 (허용 로그인: {}, 반영: {applied}).",
                    pool.display_title(),
                    allow_logins.join(", ")
                );
            }
            Ok(0)
        }
        "off" => {
            let mut remote_port = pool.default_remote_port();
            // Close the server side first (safe direction), then drop the tailscale route.
            let updated = atomic_config_update(config_path, pool, |cfg| {
                let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
                rem.enabled = false;
                remote_port = rem.port.unwrap_or_else(|| pool.default_remote_port());
                Ok(())
            })?;
            let applied = notify_running_server_sync(config_path, &updated).await;
            let ts = default_tailscale_bin();
            run_tailscale(&ts, &["serve", &format!("--https={remote_port}"), "off"])?;
            if as_json {
                println!("{}", json!({ "ok": true, "enabled": false, "applied": applied }));
            } else {
                println!("[{}] 원격 접속을 껐습니다 (반영: {applied}).", pool.display_title());
            }
            Ok(0)
        }
        "token" => {
            let rotate = has_flag(args, "--rotate");
            let mut token = String::new();
            let mut changed = false;
            let updated = atomic_config_update(config_path, pool, |cfg| {
                let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
                if rotate || rem.token.as_deref().unwrap_or("").is_empty() {
                    rem.token = Some(new_remote_token());
                    changed = true;
                }
                token = rem.token.clone().unwrap_or_default();
                Ok(())
            })?;
            // A new token (first issue or rotation) must reach a running server.
            if changed {
                let _ = notify_running_server_sync(config_path, &updated).await;
            }
            if as_json {
                println!("{}", json!({ "ok": true, "token": token, "rotated": rotate }));
            } else {
                println!("{token}");
            }
            Ok(0)
        }
        "use" => {
            if has_flag(args, "--off") {
                atomic_config_update(config_path, pool, |cfg| {
                    cfg.client = None;
                    Ok(())
                })?;
                if as_json {
                    println!("{}", json!({ "ok": true, "client": Value::Null }));
                } else {
                    println!("[{}] 원격 클라이언트 모드를 해제했습니다.", pool.display_title());
                }
                return Ok(0);
            }
            if pool == PoolKind::Cursor {
                return Err(anyhow!("Cursor(teambuild) 풀은 원격 클라이언트 모드를 지원하지 않습니다."));
            }
            let raw_url = pos
                .get(1)
                .ok_or_else(|| anyhow!("사용법: {} remote use <URL> [--token-file <경로>]", pool.cli_name()))?;
            let origin = normalize_client_url(raw_url, pool)?;
            let token = if let Some(tf) = flag_value(args, "--token-file") {
                std::fs::read_to_string(teamproxy_platform::expand_tilde(&tf))?
                    .trim()
                    .to_string()
            } else {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
                buf.trim().to_string()
            };
            if !valid_remote_token(&token) {
                return Err(anyhow!("유효한 원격 토큰이 아닙니다 (출력 가능한 ASCII 문자열 필요)."));
            }
            let client_cfg = RemoteClientConfig {
                url: origin.clone(),
                token,
                extra: Default::default(),
            };
            let check = remote_call(&client_cfg, Method::GET, "/teamproxy/status", None).await?;
            if check.get("pool").and_then(|v| v.as_str()) != Some(pool.pool_key()) {
                return Err(anyhow!(
                    "원격 풀 종류({:?})가 현재 풀({})과 다릅니다.",
                    check.get("pool").and_then(|v| v.as_str()),
                    pool.pool_key()
                ));
            }
            atomic_config_update(config_path, pool, |cfg| {
                if !cfg.accounts.is_empty() {
                    return Err(anyhow!("로컬 계정이 있는 설정에서는 원격 클라이언트 모드를 켤 수 없습니다."));
                }
                cfg.provider = Some(pool.as_provider_str().to_string());
                cfg.client = Some(client_cfg.clone());
                Ok(())
            })?;
            if as_json {
                println!("{}", json!({ "ok": true, "url": origin }));
            } else {
                println!("[{}] 원격 풀 연결 설정 완료: {origin}", pool.display_title());
            }
            Ok(0)
        }
        "status" => {
            let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
            let rem = cfg.remote.unwrap_or_default();
            let port = rem.port.unwrap_or_else(|| pool.default_remote_port());
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "pool": pool.pool_key(),
                        "enabled": rem.enabled,
                        "port": port,
                        "hasToken": rem.token.as_deref().is_some_and(|t| !t.is_empty()),
                        "allowLogins": rem.allow_logins,
                        "clientUrl": cfg.client.as_ref().map(|c| &c.url),
                    })
                );
            } else {
                println!(
                    "[{}] 원격 접속: {} (HTTPS 포트 {port}, 허용 로그인: {:?})",
                    pool.display_title(),
                    if rem.enabled { "켜짐" } else { "꺼짐" },
                    rem.allow_logins
                );
                if let Some(ref c) = cfg.client {
                    println!("  클라이언트 모드 대상: {}", c.url);
                }
            }
            Ok(0)
        }
        other => Err(anyhow!("알 수 없는 remote 하위 명령: {other}")),
    }
}

// ── Statusline & Codex MCP server ────────────────────────────────────────

async fn cmd_statusline(default_pool: PoolKind, args: &[String]) -> i32 {
    let pool = flag_value(args, "--pool")
        .and_then(|s| PoolKind::from_str_loose(&s))
        .unwrap_or(default_pool);
    let config_path = flag_value(args, "--config")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(|| get_config_path(Some(pool)));
    let width = flag_value(args, "--width")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&w| w > 0)
        .unwrap_or(100);

    // The Codex MCP server is a JSON-RPC peer, not a printed status line: the HUD guards below
    // (which only stop a nested terminal status line from printing twice) must never make it
    // exit silently, or Codex sees its MCP server die on startup.
    if has_flag(args, "--mcp") {
        run_mcp_statusline_server(&config_path, width).await;
        return 0;
    }
    if std::env::var("TEAMCLAUDE_HUD").is_ok_and(|v| !v.is_empty())
        || std::env::var("TEAMCLAUDE_STATUSLINE_WRAPPED").is_ok_and(|v| !v.is_empty())
    {
        return 0;
    }
    let color = !has_flag(args, "--no-color") && std::env::var("NO_COLOR").is_err();

    let max_lines = match pool {
        PoolKind::Codex => 3,
        PoolKind::Grok => 5,
        _ => 20,
    };
    if let Some(status) = fetch_local_pool_status(&config_path).await {
        let lines = fit_pool(&status, pool, max_lines, width, color, None, now_ms());
        if !lines.is_empty() {
            println!("{}", lines.join("\n"));
        }
    }
    0
}

// ── Install / Uninstall / GUI ────────────────────────────────────────────

/// Pools named by `--pools a,b,…` (all pools only when the flag is absent). Any name that is
/// not a pool — a typo, an empty list, a missing value — is an error, never "all pools":
/// `uninstall --purge` acts on exactly the pools named.
pub fn parse_pools_flag(args: &[String]) -> Result<Vec<PoolKind>> {
    let present = args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--pools" || a.starts_with("--pools="));
    if !present {
        return Ok(PoolKind::ALL.to_vec());
    }
    let raw = flag_value_before_sep(args, "--pools")
        .ok_or_else(|| anyhow!("--pools 값이 없습니다 (예: --pools claude,codex)."))?;
    let mut pools = Vec::new();
    let mut unknown = Vec::new();
    for name in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match PoolKind::from_str_loose(name) {
            Some(p) if !pools.contains(&p) => pools.push(p),
            Some(_) => {}
            None => unknown.push(name.to_string()),
        }
    }
    if !unknown.is_empty() {
        return Err(anyhow!(
            "알 수 없는 풀 이름: {} (가능: claude, codex, agy, grok, cursor, gateway)",
            unknown.join(", ")
        ));
    }
    if pools.is_empty() {
        return Err(anyhow!("--pools에 풀 이름이 없습니다 (예: --pools claude,codex)."));
    }
    Ok(pools)
}

/// Report a usage error for install/uninstall in the requested output mode.
fn usage_failure(as_json: bool, code: &str, msg: &str) -> i32 {
    if as_json {
        return emit_json_err(code, msg);
    }
    eprintln!("{msg}");
    1
}

async fn cmd_install(args: &[String]) -> i32 {
    let as_json = has_flag(args, "--json");
    let pools = match parse_pools_flag(args) {
        Ok(p) => p,
        Err(e) => return usage_failure(as_json, "usage", &e.to_string()),
    };
    let register_service = has_flag(args, "--service");
    let bin_dir = flag_value(args, "--bin-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_bin_dir);
    let cfg_dir = flag_value(args, "--config-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_config_dir);

    let exe = match canonical_current_exe() {
        Ok(p) => p,
        Err(e) => {
            if as_json {
                return emit_json_err("install_failed", &e.to_string());
            }
            eprintln!("실행 파일 경로를 찾지 못했습니다: {e}");
            return 1;
        }
    };

    let mut installed_pools = serde_json::Map::new();
    let mut service_failures: Vec<String> = Vec::new();
    for pool in &pools {
        let alias = pool.cli_name();
        if let Err(e) = create_multicall_link(&exe, &bin_dir, alias) {
            if as_json {
                return emit_json_err("install_failed", &e.to_string());
            }
            eprintln!("링크 생성 실패({alias}): {e}");
            return 1;
        }
        if *pool == PoolKind::Cursor {
            let _ = create_multicall_link(&exe, &bin_dir, "teamcursor");
        }

        let cfg_path = pool_config_path(&cfg_dir, *pool);
        // Only a registered server needs a config before login (`allowNoAccounts`); links alone leave none behind.
        let cfg_status = if cfg_path.exists() {
            "existing_kept"
        } else if !register_service {
            "not_created"
        } else {
            let mut def = TeamProxyConfig::create_default(*pool);
            def.proxy.allow_no_accounts = Some(true);
            if let Err(e) = teamproxy_core::config::save_config_atomic(&cfg_path, &def) {
                if as_json {
                    return emit_json_err("config_failed", &e.to_string());
                }
                eprintln!("설정 생성 실패({}): {e}", cfg_path.display());
                return 1;
            }
            "created"
        };

        let mut svc_status = Value::Null;
        let mut retired = Value::Null;
        if register_service {
            // A legacy service on the same port would fight the new one: retire it first.
            match retire_legacy_services(pool.pool_key()) {
                Ok(list) => retired = serde_json::to_value(&list).unwrap_or(Value::Null),
                Err(e) => {
                    service_failures.push(format!("{} 옛 서비스 정리: {e}", pool.cli_name()));
                    retired = json!({ "error": e.to_string() });
                }
            }
            let label = ServiceConfig::default_label(pool.pool_key());
            let svc_cfg = ServiceConfig {
                pool: pool.pool_key().to_string(),
                label: label.clone(),
                program: exe.clone(),
                args: service_program_args(*pool, &cfg_path),
                env: vec![
                    (
                        "TEAMCLAUDE_CONFIG".to_string(),
                        cfg_path.to_string_lossy().to_string(),
                    ),
                    (
                        "TEAMCLAUDE_PROVIDER".to_string(),
                        pool.as_provider_str().to_string(),
                    ),
                ],
                log_path: default_log_dir().join(format!("{}.log", pool.pool_key())),
            };
            match service_install(&svc_cfg) {
                Ok(st) => svc_status = serde_json::to_value(st).unwrap_or(Value::Null),
                Err(e) => {
                    service_failures.push(format!("{} 서비스 등록({label}): {e}", pool.cli_name()));
                    svc_status = json!({ "error": e.to_string() });
                }
            }
        }

        installed_pools.insert(
            pool.pool_key().to_string(),
            json!({
                "cli": alias,
                "port": pool.default_port(),
                "config": cfg_status,
                "configPath": cfg_path.to_string_lossy(),
                "service": svc_status,
                "legacyRetired": retired,
            }),
        );
    }

    let shared_byok_path = match std::env::var(SHARED_BYOK_ENV_VAR) {
        Ok(explicit) if !explicit.trim().is_empty() => {
            teamproxy_platform::expand_tilde(explicit.trim())
        }
        _ => cfg_dir.join(SHARED_BYOK_FILENAME),
    };
    let shared_byok_existed = shared_byok_path.exists();
    let shared_byok = match ensure_shared_byok_config(&shared_byok_path) {
        Ok(cfg) => cfg,
        Err(e) => {
            if as_json {
                return emit_json_err("shared_byok_failed", &e.to_string());
            }
            eprintln!(
                "공용 BYOK 설정 초기화 실패({}): {e}",
                shared_byok_path.display()
            );
            return 1;
        }
    };
    let shared_byok_created = !shared_byok_existed;
    let ok = service_failures.is_empty();

    if as_json {
        println!(
            "{}",
            json!({
                "done": true,
                "ok": ok,
                "serviceFailures": service_failures,
                "version": TEAMPROXY_VERSION,
                "binDir": bin_dir.to_string_lossy(),
                "pools": installed_pools,
                "sharedByok": {
                    "path": shared_byok_path.to_string_lossy(),
                    "created": shared_byok_created,
                    "enabled": shared_byok.enabled,
                    "hasKey": shared_byok.has_valid_key(),
                },
            })
        );
    } else {
        println!(
            "teamproxy {TEAMPROXY_VERSION} 설치 완료 ({}개 풀, 링크 폴더: {}).",
            pools.len(),
            bin_dir.display()
        );
        println!(
            "  공용 BYOK 설정: {} ({})",
            shared_byok_path.display(),
            if shared_byok_created {
                "신규 생성됨"
            } else {
                "기존 설정 유지"
            }
        );
        for f in &service_failures {
            eprintln!("  서비스 등록 실패: {f}");
        }
    }
    if ok {
        0
    } else {
        1
    }
}

/// Per-pool service removals that failed (`uninstall` then reports `ok:false`, exit 1).
pub fn uninstall_service_failures(services: &serde_json::Map<String, Value>) -> Vec<String> {
    services
        .iter()
        .filter(|(_, r)| r["action"] == "error")
        .map(|(pool, r)| format!("{pool}: {}", r["error"].as_str().unwrap_or("")))
        .collect()
}

fn cmd_uninstall(args: &[String]) -> i32 {
    let as_json = has_flag(args, "--json");
    let purge = has_flag(args, "--purge");
    let pools = match parse_pools_flag(args) {
        Ok(p) => p,
        Err(e) => return usage_failure(as_json, "usage", &e.to_string()),
    };
    let bin_dir = flag_value(args, "--bin-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_bin_dir);
    let cfg_dir = flag_value(args, "--config-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_config_dir);

    let mut removed = Vec::new();
    let mut services = serde_json::Map::new();
    for pool in &pools {
        let cfg_path = pool_config_path(&cfg_dir, *pool);
        // The OS service is installed for the default pool config; uninstalling some other
        // config (`--config-dir /tmp/x`, tests) must never stop or remove the machine's service.
        let service_result = if service_manages_config(*pool, &cfg_path) {
            let label = ServiceConfig::default_label(pool.pool_key());
            let _ = service_stop(&label);
            match service_uninstall(&label) {
                Ok(()) => json!({ "label": label, "action": "removed" }),
                Err(e) => json!({ "label": label, "action": "error", "error": e.to_string() }),
            }
        } else {
            json!({ "action": "skipped_not_owned" })
        };
        services.insert(pool.pool_key().to_string(), service_result);
        let _ = remove_multicall_link(&bin_dir, pool.cli_name());
        if *pool == PoolKind::Cursor {
            let _ = remove_multicall_link(&bin_dir, "teamcursor");
        }
        if purge {
            let _ = std::fs::remove_file(&cfg_path);
            let _ = std::fs::remove_file(get_server_state_path(&cfg_path));
            let _ = std::fs::remove_file(get_quota_cache_path(&cfg_path));
        }
        removed.push(pool.pool_key());
    }

    let failures = uninstall_service_failures(&services);
    let ok = failures.is_empty();
    if as_json {
        println!(
            "{}",
            json!({
                "done": true,
                "ok": ok,
                "removed": removed,
                "purged": purge,
                "services": services,
                "serviceFailures": failures,
            })
        );
    } else {
        println!(
            "teamproxy 제거 완료 (풀: {:?}, 설정 삭제: {purge}).",
            removed
        );
        for (pool, r) in &services {
            if r["action"] == "skipped_not_owned" {
                println!("  {pool}: OS 서비스는 기본 설정용이라 건드리지 않았습니다.");
            }
        }
        for f in &failures {
            eprintln!("  서비스 제거 실패: {f}");
        }
    }
    if ok {
        0
    } else {
        1
    }
}

/// Locate the `teamproxy-gui` binary beside the CLI executable, in `~/.local/bin`, or on `PATH`.
pub fn resolve_gui_binary(cli_exe: Option<&Path>) -> Option<PathBuf> {
    let bin_name = gui_bin_name();
    if let Some(exe) = cli_exe {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let user_bin = default_bin_dir().join(bin_name);
    if user_bin.is_file() {
        return Some(user_bin);
    }
    teamproxy_platform::resolve_binary_in_path("teamproxy-gui")
}

fn cmd_gui(args: &[String]) -> i32 {
    let exe = std::env::current_exe().ok();
    let candidate = resolve_gui_binary(exe.as_deref()).unwrap_or_else(|| PathBuf::from(gui_bin_name()));

    match Command::new(&candidate).args(args).spawn() {
        Ok(_) => {
            println!("teamproxy-gui를 실행했습니다 ({}).", candidate.display());
            0
        }
        Err(e) => {
            eprintln!("teamproxy-gui 실행 실패({}): {e}", candidate.display());
            1
        }
    }
}

fn gui_bin_name() -> &'static str {
    if teamproxy_platform::platform_name() == "windows" {
        "teamproxy-gui.exe"
    } else {
        "teamproxy-gui"
    }
}

/// Ensure `is_process_alive` and `AccountConfig` stay linked cleanly.
pub fn check_pid_alive(pid: u32) -> bool {
    let _unused: Option<AccountConfig> = None;
    is_process_alive(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_pools_flag_rejects_typos_and_never_falls_back_to_all() {
        assert_eq!(parse_pools_flag(&s(&["--purge"])).unwrap(), PoolKind::ALL.to_vec());
        assert_eq!(
            parse_pools_flag(&s(&["--pools", "claude,codex"])).unwrap(),
            vec![PoolKind::Anthropic, PoolKind::Codex]
        );
        assert_eq!(
            parse_pools_flag(&s(&["--pools=cursor, build"])).unwrap(),
            vec![PoolKind::Cursor]
        );
        for bad in [
            s(&["--pools", "claude,cdex", "--purge"]),
            s(&["--pools", "cdex"]),
            s(&["--pools"]),
            s(&["--pools", "--purge"]),
            s(&["--pools="]),
            s(&["--pools", ",,"]),
        ] {
            let err = parse_pools_flag(&bad);
            assert!(err.is_err(), "{bad:?} must be rejected, got {err:?}");
        }
    }

    #[test]
    fn positional_args_keeps_negative_numbers_and_everything_after_separator() {
        assert_eq!(
            positional_args(&s(&["alpha", "-1", "--json"]), &["--config"]),
            s(&["alpha", "-1"])
        );
        assert_eq!(
            positional_args(&s(&["--config", "x", "beta", "--", "--weird", "-v"]), &["--config"]),
            s(&["beta", "--weird", "-v"])
        );
        assert!(is_negative_number("-2.5"));
        assert!(!is_negative_number("-v"));
        assert!(!is_negative_number("-"));
    }

    #[test]
    fn alias_binaries_never_reinterpret_argv1_as_pool_prefix() {
        let inv = resolve_multicall(&s(&["/usr/bin/teamclaude", "codex", "status"]));
        assert_eq!(inv.pool, PoolKind::Anthropic);
        assert_eq!(inv.args, s(&["codex", "status"]));
        let inv = resolve_multicall(&s(&["teamproxy", "codex", "status"]));
        assert_eq!(inv.pool, PoolKind::Codex);
        assert_eq!(inv.args, s(&["status"]));
    }

    #[test]
    fn alias_with_its_own_pool_prefix_resolves_to_that_pool_and_command() {
        for argv in [
            s(&["/x/teamclaude", "anthropic", "server"]),
            s(&["/x/teamclaude", "claude", "server"]),
            s(&["/x/teamclaude", "teamclaude", "server"]),
        ] {
            let inv = resolve_multicall(&argv);
            assert_eq!(inv.pool, PoolKind::Anthropic, "{argv:?}");
            assert_eq!(inv.args, s(&["server"]), "{argv:?}");
        }
        // Another pool's name after an alias stays an argument.
        let inv = resolve_multicall(&s(&["/x/teamclaude", "codex", "server"]));
        assert_eq!(inv.pool, PoolKind::Anthropic);
        assert_eq!(inv.args, s(&["codex", "server"]));
    }

    #[test]
    fn daemon_and_service_children_round_trip_through_any_argv0() {
        let cfg = Path::new("/cfg/pool.json");
        for &(alias, alias_pool) in MULTICALL_BIN_NAMES {
            for pool in PoolKind::ALL {
                // A child runs as the generic binary, or as the alias it was launched through
                // (macOS `current_exe()` / older service definitions) — only for that alias's pool.
                if alias_pool.is_some_and(|p| p != pool) {
                    continue;
                }
                let argv0 = format!("/x/{alias}");
                for child in [
                    ServerOverrides { port: Some(1234), host: None }.daemon_child_args(pool, cfg),
                    service_program_args(pool, cfg),
                ] {
                    let mut argv = vec![argv0.clone()];
                    argv.extend(child.clone());
                    let inv = resolve_multicall(&argv);
                    assert_eq!(inv.pool, pool, "{argv:?}");
                    assert_eq!(inv.args.first().map(String::as_str), Some("server"), "{argv:?}");
                    assert_eq!(inv.args[1..], child[2..], "{argv:?}");
                }
            }
        }
    }

    fn legacy(loaded: bool, running: bool, path: bool) -> LegacyService {
        LegacyService {
            label: "com.hyeongsu.teamclaude".into(),
            path: path.then(|| PathBuf::from("/x/com.hyeongsu.teamclaude.plist")),
            loaded,
            running,
            pid: running.then_some(77),
        }
    }

    #[test]
    fn stop_takes_legacy_down_for_the_session_and_never_for_foreign_configs() {
        let running = [legacy(true, true, true)];
        let loaded_idle = [legacy(true, false, true)];
        let defined_only = [legacy(false, false, true)];
        assert!(plan_stop_legacy(true, &running));
        assert!(plan_stop_legacy(true, &loaded_idle));
        // Not loaded: nothing to bring down (and stop never retires).
        assert!(!plan_stop_legacy(true, &defined_only));
        // A temporary / custom config never touches the machine's legacy services.
        assert!(!plan_stop_legacy(false, &running));
        assert!(!plan_stop_legacy(true, &[]));
        // `stopped` reflects what really went down.
        assert!(stop_result_stopped(true, false, false), "legacy server was running");
        assert!(!stop_result_stopped(false, false, false), "nothing was running");
        assert!(stop_result_stopped(false, false, true));
        assert!(stop_result_stopped(false, true, false));
    }

    #[test]
    fn restart_plan_prefers_new_service_then_legacy_owner_then_daemon() {
        let lbl = "teamproxy.claude";
        assert_eq!(
            plan_restart(true, true, lbl, &[legacy(true, true, true)]),
            RestartPlan::Service(lbl.into())
        );
        assert_eq!(plan_restart(true, false, lbl, &[legacy(true, true, true)]), RestartPlan::Legacy);
        // A legacy definition that is not loaded is kickstarted back too (never replaced by a daemon).
        assert_eq!(plan_restart(true, false, lbl, &[legacy(false, false, true)]), RestartPlan::Legacy);
        assert_eq!(plan_restart(true, false, lbl, &[]), RestartPlan::Daemon);
        // Foreign config: neither the service nor the legacy owns it.
        assert_eq!(plan_restart(false, true, lbl, &[legacy(true, true, true)]), RestartPlan::Daemon);
    }

    #[test]
    fn uninstall_reports_failed_service_removal() {
        let mut m = serde_json::Map::new();
        m.insert("claude".into(), json!({ "action": "removed", "label": "a" }));
        m.insert("codex".into(), json!({ "action": "skipped_not_owned" }));
        assert!(uninstall_service_failures(&m).is_empty());
        m.insert("grok".into(), json!({ "action": "error", "label": "g", "error": "denied" }));
        assert_eq!(uninstall_service_failures(&m), vec!["grok: denied".to_string()]);
    }

    #[test]
    fn only_a_new_login_revokes_the_replaced_codex_refresh_token() {
        assert_eq!(
            codex_refresh_to_revoke(PoolKind::Codex, Some("old"), Some("new")).as_deref(),
            Some("old")
        );
        assert_eq!(codex_refresh_to_revoke(PoolKind::Codex, Some("same"), Some("same")), None);
        assert_eq!(codex_refresh_to_revoke(PoolKind::Codex, None, Some("new")), None);
        assert_eq!(codex_refresh_to_revoke(PoolKind::Codex, Some(""), Some("new")), None);
        assert_eq!(codex_refresh_to_revoke(PoolKind::Grok, Some("old"), Some("new")), None);
    }

    #[test]
    fn multicall_needle_matches_every_alias() {
        let needle = multicall_command_needle();
        assert_eq!(needle, "team");
        for (name, _) in MULTICALL_BIN_NAMES {
            assert!(name.contains(&needle), "{name}");
        }
    }

    #[test]
    fn run_args_strip_teamproxy_flags_only_before_separator() {
        let run = parse_run_args(
            PoolKind::Anthropic,
            &s(&["--config", "a.json", "--yolo", "-p", "hi", "--", "--config", "b", "--yolo"]),
        );
        assert!(run.explicit_yolo);
        assert!(!run.no_yolo);
        assert_eq!(run.passthrough, s(&["-p", "hi", "--config", "b", "--yolo"]));

        let run = parse_run_args(PoolKind::Codex, &s(&["--config=a.json", "--no-yolo", "exec", "x"]));
        assert!(run.no_yolo);
        assert_eq!(run.passthrough, s(&["exec", "x"]));
        // Cursor's own `--yolo` is a CLI flag and passes through.
        let run = parse_run_args(PoolKind::Cursor, &s(&["--yolo", "-p", "x"]));
        assert_eq!(run.passthrough, s(&["--yolo", "-p", "x"]));
    }

    #[test]
    fn codex_yolo_detects_equals_and_attached_forms_and_ignores_text_after_separator() {
        for given in [
            s(&["--sandbox=read-only", "exec", "x"]),
            s(&["--ask-for-approval=never", "exec", "x"]),
            s(&["-a=never", "exec", "x"]),
            s(&["-s=workspace-write", "exec", "x"]),
            s(&["-sread-only", "exec", "x"]),
            s(&["exec", "-s", "read-only", "x"]),
        ] {
            assert_eq!(
                apply_default_yolo_args(PoolKind::Codex, &given),
                given,
                "explicit permission flag must suppress injection: {given:?}"
            );
        }
        // A `-s` that is prompt text after the CLI's own `--` is not a flag.
        assert_eq!(
            apply_default_yolo_args(PoolKind::Codex, &s(&["--", "exec", "--", "-s"])),
            s(&["--dangerously-bypass-approvals-and-sandbox", "exec", "--", "-s"])
        );
    }

    #[test]
    fn resume_keeps_session_id_next_to_resume_flag_for_every_pool() {
        assert_eq!(
            build_pool_cli_args(PoolKind::Anthropic, &s(&["sess-123"]), true).unwrap(),
            s(&["--dangerously-skip-permissions", "--resume", "sess-123"])
        );
        assert_eq!(
            build_pool_cli_args(PoolKind::Anthropic, &s(&["--no-yolo", "sess-1", "--", "-p", "x"]), true)
                .unwrap(),
            s(&["--resume", "sess-1", "-p", "x"])
        );
        assert_eq!(
            build_pool_cli_args(PoolKind::Cursor, &s(&["chat-9"]), true).unwrap(),
            s(&["--yolo", "--resume", "chat-9"])
        );
        let uuid = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        assert!(is_codex_session_id(uuid));
        assert_eq!(
            build_pool_cli_args(PoolKind::Codex, &s(&[uuid]), true).unwrap(),
            s(&["resume", "--dangerously-bypass-approvals-and-sandbox", uuid])
        );
        assert!(build_pool_cli_args(PoolKind::Codex, &s(&["--last"]), true).is_err());
        for pool in [PoolKind::Agy, PoolKind::Grok, PoolKind::Gateway] {
            let err = build_pool_cli_args(pool, &s(&["x"]), true).unwrap_err().to_string();
            assert!(err.contains("resume"), "{pool:?}: {err}");
        }
        // Plain `run` is unchanged for these pools.
        assert_eq!(
            build_pool_cli_args(PoolKind::Grok, &s(&["-p", "hi"]), false).unwrap(),
            s(&["--always-approve", "-p", "hi"])
        );
    }

    #[test]
    fn preapprove_never_overwrites_unreadable_or_foreign_claude_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let token = "tok-0123456789abcdefghijklmnop";
        let suffix: String = token.chars().skip(token.len() - 20).collect();

        // Missing file: created with only the approval (0600 on unix).
        assert!(preapprove_claude_api_key_at(&path, token).unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["customApiKeyResponses"]["approved"][0], json!(suffix));
        // Idempotent.
        assert!(!preapprove_claude_api_key_at(&path, token).unwrap());

        // Existing settings are kept.
        std::fs::write(&path, r#"{"theme":"dark","customApiKeyResponses":{"rejected":["x"]}}"#).unwrap();
        assert!(preapprove_claude_api_key_at(&path, token).unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["customApiKeyResponses"]["rejected"][0], "x");
        assert_eq!(v["customApiKeyResponses"]["approved"][0], json!(suffix));

        // Broken JSON / non-object / odd shape: error, file untouched.
        for raw in [
            "{ not json",
            "[1,2,3]",
            r#"{"customApiKeyResponses":{"approved":"nope"}}"#,
        ] {
            std::fs::write(&path, raw).unwrap();
            assert!(preapprove_claude_api_key_at(&path, token).is_err(), "{raw}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
    }

    #[test]
    fn reauth_identity_uses_uuid_then_stored_email_then_name() {
        let with_uuid = AccountConfig {
            name: "main".into(),
            account_uuid: Some("u-1".into()),
            email: Some("a@x.com".into()),
            ..Default::default()
        };
        assert!(reauth_identity_matches(&with_uuid, Some("u-1"), Some("other@x.com")));
        assert!(!reauth_identity_matches(&with_uuid, Some("u-2"), Some("a@x.com")));

        let email_only = AccountConfig {
            name: "work".into(),
            email: Some("Bob@X.com".into()),
            ..Default::default()
        };
        assert!(reauth_identity_matches(&email_only, None, Some("bob@x.com")));
        assert!(!reauth_identity_matches(&email_only, None, Some("work")));

        let named_by_email = AccountConfig { name: "c@x.com".into(), ..Default::default() };
        assert!(reauth_identity_matches(&named_by_email, Some("u-9"), Some("C@x.com")));
        assert!(!reauth_identity_matches(&named_by_email, None, None));
    }

    #[test]
    fn sync_tries_http_first_and_sighup_only_as_fallback() {
        use std::cell::Cell;
        // HTTP worked: SIGHUP is never attempted.
        let tried = Cell::new(false);
        let p = choose_sync_path(true, true, || {
            tried.set(true);
            true
        });
        assert_eq!(p, SyncPath::Http);
        assert!(!tried.get(), "SIGHUP must not be sent when HTTP sync succeeded");
        assert_eq!(p.applied_label(), "live");
        // HTTP failed: a verified SIGHUP still makes it live, and says so.
        let p = choose_sync_path(true, false, || true);
        assert_eq!(p, SyncPath::Sighup);
        assert_eq!(p.applied_label(), "live");
        // Neither (e.g. pid failed identity checks): restart required.
        assert_eq!(choose_sync_path(true, false, || false).applied_label(), "restart_required");
        // No server: config only, nothing attempted.
        let tried = Cell::new(false);
        let p = choose_sync_path(false, false, || {
            tried.set(true);
            true
        });
        assert_eq!(p.applied_label(), "config_only");
        assert!(!tried.get());
    }

    #[test]
    fn service_ownership_uses_definition_path_then_default() {
        let dir = tempfile::tempdir().unwrap();
        let x = dir.path().join("x.json");
        let y = dir.path().join("y.json");
        let def = dir.path().join("default.json");
        for p in [&x, &y, &def] {
            std::fs::write(p, "{}").unwrap();
        }
        // Definition names x: only x is owned (even if it is not the default path).
        assert!(service_owns_config(Some(&x), &def, &x));
        assert!(!service_owns_config(Some(&y), &def, &x));
        assert!(!service_owns_config(Some(&x), &def, &def));
        // Same file through a different spelling still matches (canonicalized).
        let x_alias = dir.path().join(".").join("x.json");
        assert!(service_owns_config(Some(&x), &def, &x_alias));
        // Unknown definition: the default pool config rule.
        assert!(service_owns_config(None, &def, &def));
        assert!(!service_owns_config(None, &def, &x));
        // Paths that do not exist compare literally.
        let ghost = dir.path().join("ghost.json");
        assert!(service_owns_config(Some(&ghost), &def, &ghost));
        assert!(!service_owns_config(None, &def, &ghost));
    }

    #[test]
    fn server_identity_always_checks_command_line_and_recorded_token() {
        let st = teamproxy_core::config::ServerStateFile {
            pid: 4242,
            port: 1,
            provider: "anthropic".into(),
            started_at: String::new(),
            start_token: Some("tok".into()),
            lifecycle_id: None,
            config_path: None,
        };
        let id = server_identity(&st);
        assert_eq!(id.start_token.as_deref(), Some("tok"));
        assert_eq!(id.command_contains.as_deref(), Some("team"));
        // An old record without a token is still guarded by the command line.
        let old = teamproxy_core::config::ServerStateFile { start_token: Some("  ".into()), ..st };
        let id = server_identity(&old);
        assert_eq!(id.start_token, None);
        assert_eq!(id.command_contains.as_deref(), Some("team"));
        // A pid that is not alive never matches (so no SIGHUP is sent).
        let dead = ProcessIdentity { pid: u32::MAX - 7, start_token: None, command_contains: Some("team".into()) };
        assert!(!teamproxy_platform::process_identity_matches(&dead));
    }

    #[test]
    fn tailscale_self_login_and_header_args_parse() {
        let st = json!({
            "Self": { "UserID": 12345 },
            "User": { "12345": { "LoginName": "me@example.com" }, "7": { "LoginName": "x@y" } }
        });
        assert_eq!(parse_tailscale_self_login(&st).as_deref(), Some("me@example.com"));
        assert_eq!(parse_tailscale_self_login(&json!({ "Self": {} })), None);

        assert_eq!(
            parse_header_arg("X-Trace:  abc ").unwrap(),
            ("X-Trace".to_string(), "abc".to_string())
        );
        assert!(parse_header_arg("no-colon").is_err());
        assert!(parse_header_arg("bad name: v").is_err());
        assert_eq!(
            flag_values(&s(&["--header", "A: 1", "--header=B: 2", "--", "--header", "C: 3"]), "--header"),
            s(&["A: 1", "B: 2"])
        );
    }

    #[test]
    fn daemon_child_gets_port_and_host_overrides() {
        let o = ServerOverrides::from_args(&s(&["--port", "19999", "--host", "127.0.0.1"])).unwrap();
        let args = o.daemon_child_args(PoolKind::Codex, Path::new("/tmp/c.json"));
        assert_eq!(
            args,
            s(&["codex", "server", "--config", "/tmp/c.json", "--port", "19999", "--host", "127.0.0.1"])
        );
        assert!(ServerOverrides::from_args(&s(&["--port", "abc"])).is_err());
        let plain = ServerOverrides::default().daemon_child_args(PoolKind::Codex, Path::new("c"));
        assert_eq!(plain.len(), 4);
    }
}
