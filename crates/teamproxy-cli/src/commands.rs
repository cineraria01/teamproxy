//! Multicall pool detection and full CLI command implementations for teamproxy.

use crate::statusline::{fetch_local_pool_status, fit_pool, render_pool_table, run_mcp_statusline_server};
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
    build_agy_run_env, load_agy_code_assist, login_agy_oauth, parse_agy_credentials,
    parse_agy_stored_login, read_agy_keychain_login, resolve_agy_bin, resolve_agy_oauth_client,
};
use teamproxy_core::providers::anthropic::{
    fetch_profile, import_credentials as import_claude_credentials, login_anthropic_oauth,
};
use teamproxy_core::providers::codex::{
    assert_safe_codex_args, build_codex_proxy_args, import_codex_credentials,
    resolve_codex_cli_bin, revoke_codex_refresh_token,
};
use teamproxy_core::providers::cursor::{
    build_cursor_run_env, fetch_cursor_me, login_cursor_browser, read_cursor_local_login,
    resolve_cursor_bin,
};
use teamproxy_core::providers::gateway::{
    build_gateway_run_env, resolve_account_base_url, GatewayPreset,
};
use teamproxy_core::providers::grok::{
    build_grok_run_env, fetch_grok_user, login_grok_device, read_grok_auth_file, resolve_grok_bin,
};
use teamproxy_core::subscription::{
    apply_subscription_cancellation, cancellation_ends_at, selector_matches,
};
use teamproxy_core::tls::build_http_client;
use teamproxy_platform::{
    create_multicall_link, default_bin_dir, default_config_dir, default_log_dir,
    default_tailscale_bin, is_process_alive, open_browser, remove_multicall_link, send_sighup,
    service_install, service_restart, service_stop, service_uninstall, terminate_verified_process,
    ProcessIdentity, ServiceConfig,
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

pub fn resolve_multicall(argv: &[String]) -> ResolvedInvocation {
    let bin_stem = argv
        .first()
        .and_then(|a| Path::new(a).file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("teamproxy")
        .to_ascii_lowercase();

    let from_bin = match bin_stem.as_str() {
        "teamclaude" => Some(PoolKind::Anthropic),
        "teamcodex" => Some(PoolKind::Codex),
        "teamagy" => Some(PoolKind::Agy),
        "teamgrok" => Some(PoolKind::Grok),
        "teambuild" | "teamcursor" => Some(PoolKind::Cursor),
        "teamgateway" => Some(PoolKind::Gateway),
        _ => None,
    };

    let mut rest: Vec<String> = argv.iter().skip(1).cloned().collect();
    let mut from_prefix = None;
    if let Some(first) = rest.first() {
        let lower = first.to_ascii_lowercase();
        let matched = match lower.as_str() {
            "claude" | "anthropic" => Some(PoolKind::Anthropic),
            "codex" => Some(PoolKind::Codex),
            "agy" => Some(PoolKind::Agy),
            "grok" => Some(PoolKind::Grok),
            "cursor" | "build" => Some(PoolKind::Cursor),
            "gateway" | "gw" => Some(PoolKind::Gateway),
            _ => None,
        };
        if let Some(p) = matched {
            from_prefix = Some(p);
            rest.remove(0);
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

fn positional_args(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--" {
            continue;
        }
        if value_flags.iter().any(|f| a == f) {
            skip_next = true;
            continue;
        }
        if a.starts_with('-') {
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
        Some("--") => ("run", &inv.args[1..]),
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
        return cmd_uninstall(sub_args).await;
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
  remote on|off|status|token [--rotate]|use <URL> [--off]
      Tailscale serve 원격 접근 및 원격 클라이언트 모드
  api <METHOD> <PATH> [--data JSON]               프록시 경유 API 호출
  env                                             셸 환경변수 export 출력

설치 & 도구:
  statusline [--mcp] [--pool <풀>] [--width N]    터미널/Codex MCP 상태줄
  install [--pools claude,codex,agy,grok,cursor] [--service] [--json]
  uninstall [--purge] [--json]
  gui                                             데스크톱 GUI 실행"#,
        title = pool.display_title()
    );
}

// ── Live server discovery & reload helper ────────────────────────────────

async fn probe_running_server(config_path: &Path, cfg: &TeamProxyConfig) -> Option<(u16, Option<u32>, Value)> {
    let state = read_server_state(config_path);
    let mut ports = Vec::new();
    if let Some(ref st) = state {
        ports.push(st.port);
    }
    let cfg_port = cfg.effective_port();
    if !ports.contains(&cfg_port) {
        ports.push(cfg_port);
    }
    let client = build_http_client(Some(Duration::from_millis(1500)), false).ok()?;
    let key = cfg.proxy.api_key.as_deref().unwrap_or("");
    for port in ports {
        let mut req = client
            .get(format!("http://127.0.0.1:{port}/teamclaude/status"))
            .header("x-teamcodex-status-identity", "1");
        if !key.is_empty() {
            req = req.header("x-api-key", key);
        }
        if let Ok(resp) = req.send().await {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if val.get("accounts").is_some() {
                        let pid = state.as_ref().and_then(|s| (s.port == port).then_some(s.pid));
                        return Some((port, pid, val));
                    }
                }
            }
        }
    }
    None
}

async fn notify_running_server_sync(config_path: &Path, cfg: &TeamProxyConfig) -> &'static str {
    let Some((port, pid, status)) = probe_running_server(config_path, cfg).await else {
        return "config_only";
    };
    if let Some(p) = pid {
        if send_sighup(p).unwrap_or(false) {
            // Also hit HTTP sync when advertised so state is guaranteed consistent synchronously.
            if status.get("accountsSync").and_then(|v| v.as_bool()) != Some(true) {
                return "live";
            }
        }
    }
    if status.get("accountsSync").and_then(|v| v.as_bool()) == Some(true) {
        if let Ok(client) = build_http_client(Some(Duration::from_secs(5)), false) {
            let mut req = client.post(format!("http://127.0.0.1:{port}/teamclaude/accounts/sync"));
            if let Some(ref k) = cfg.proxy.api_key {
                req = req.header("x-api-key", k);
            }
            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    return "live";
                }
            }
        }
    }
    "restart_required"
}

fn format_opt_pid(pid: Option<u32>) -> String {
    match pid {
        Some(p) => format!(" (pid {p})"),
        None => String::new(),
    }
}

// ── Server lifecycle commands ────────────────────────────────────────────

async fn cmd_server(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let mut cfg = load_or_create_config(config_path, pool)?;
    if let Some(port_str) = flag_value(args, "--port") {
        cfg.proxy.port = port_str.parse::<u16>()?;
    }
    if let Some(host) = flag_value(args, "--host") {
        cfg.proxy.host = Some(host);
    }

    if has_flag(args, "--daemon") {
        return spawn_daemon_server(pool, config_path, &cfg).await;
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

    // Wait for Ctrl-C / SIGTERM (and handle SIGHUP reload on Unix).
    wait_for_shutdown_signal(config_path, handle.account_manager.clone()).await;
    println!("[{}] 요청 드레인 후 서버를 종료합니다...", pool.display_title());
    handle.shutdown(Duration::from_secs(10)).await;
    Ok(0)
}

async fn spawn_daemon_server(pool: PoolKind, config_path: &Path, cfg: &TeamProxyConfig) -> Result<i32> {
    if let Some((port, pid, _)) = probe_running_server(config_path, cfg).await {
        println!(
            "[{}] 이미 실행 중입니다 (포트 {port}{}).",
            pool.display_title(),
            pid.map(|p| format!(", pid {p}")).unwrap_or_default()
        );
        return Ok(0);
    }
    let exe = std::env::current_exe()?;
    let log_dir = default_log_dir();
    std::fs::create_dir_all(&log_dir)?;
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join(format!("{}.log", pool.pool_key())))?;
    let log_err = log_file.try_clone()?;

    let child_args = vec![
        pool.pool_key().to_string(),
        "server".to_string(),
        "--config".to_string(),
        config_path.to_string_lossy().to_string(),
    ];

    let mut cmd = Command::new(&exe);
    teamproxy_platform::configure_hidden_command(&mut cmd);
    cmd.args(&child_args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()?;

    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if let Some((port, pid, _)) = probe_running_server(config_path, cfg).await {
            println!(
                "[{}] 백그라운드 서버가 시작되었습니다 (포트 {port}{}).",
                pool.display_title(),
                pid.map(|p| format!(", pid {p}")).unwrap_or_default()
            );
            return Ok(0);
        }
    }
    Err(anyhow!("백그라운드 서버가 6초 내에 응답하지 않았습니다."))
}

async fn wait_for_shutdown_signal(
    config_path: &Path,
    am: teamproxy_core::account_manager::AccountManager,
) {
    let mut watcher = teamproxy_platform::SignalWatcher::new();
    loop {
        match watcher.next().await {
            teamproxy_platform::ProcessSignal::Shutdown => break,
            teamproxy_platform::ProcessSignal::Reload => {
                if let Ok(Some(disk)) = load_config(config_path) {
                    am.sync_accounts_from_disk(&disk);
                    eprintln!("[teamproxy] SIGHUP 수신 — 디스크 계정 동기화 완료");
                }
            }
        }
    }
}

async fn cmd_stop(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let cfg = load_config(config_path)?.unwrap_or_else(|| TeamProxyConfig::create_default(pool));
    let Some(state) = read_server_state(config_path) else {
        if probe_running_server(config_path, &cfg).await.is_none() {
            if as_json {
                println!("{}", json!({ "ok": true, "stopped": false, "reason": "not_running" }));
            } else {
                println!("[{}] 실행 중인 서버가 없습니다.", pool.display_title());
            }
            return Ok(0);
        }
        return Err(anyhow!("실행 중인 서버의 상태 파일(.server.json)이 없어 안전하게 중지할 수 없습니다."));
    };

    let identity = ProcessIdentity {
        pid: state.pid,
        start_token: state.start_token,
        command_contains: None,
    };
    let stopped = terminate_verified_process(&identity)?;
    clear_server_state(config_path);
    if as_json {
        println!("{}", json!({ "ok": true, "stopped": stopped, "pid": state.pid }));
    } else if stopped {
        println!("[{}] 서버를 중지했습니다 (pid {}).", pool.display_title(), state.pid);
    } else {
        println!("[{}] 서버가 이미 종료되어 있었습니다.", pool.display_title());
    }
    Ok(0)
}

async fn cmd_restart(pool: PoolKind, config_path: &Path, _args: &[String]) -> Result<i32> {
    let label = ServiceConfig::default_label(pool.pool_key());
    if let Ok(st) = teamproxy_platform::service_status(&label) {
        if st.installed && st.running {
            service_restart(&label)?;
            println!("[{}] OS 서비스를 재시작했습니다 ({label}).", pool.display_title());
            return Ok(0);
        }
    }
    let _ = cmd_stop(pool, config_path, &[]).await?;
    let cfg = load_or_create_config(config_path, pool)?;
    spawn_daemon_server(pool, config_path, &cfg).await
}

// ── `run` & `resume` ─────────────────────────────────────────────────────

/// Normalize `--yolo`/`--no-yolo` and inject pool-native default approval skip flags
/// for interactive/prompt runs while leaving management subcommands untouched.
pub fn apply_default_yolo_args(pool: PoolKind, raw_args: &[String]) -> Vec<String> {
    let mut no_yolo = false;
    let mut explicit_yolo = false;
    let mut args = Vec::with_capacity(raw_args.len() + 1);
    for a in raw_args {
        if a == "--no-yolo" {
            no_yolo = true;
            continue;
        }
        if a == "--yolo" && pool != PoolKind::Cursor {
            explicit_yolo = true;
            continue;
        }
        args.push(a.clone());
    }
    if no_yolo {
        return args;
    }
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "-v" | "-V" | "--version"))
    {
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
    match pool {
        PoolKind::Anthropic => {
            let has_perm = args.iter().any(|a| {
                a == "--dangerously-skip-permissions"
                    || a == "--permission-mode"
                    || a.starts_with("--permission-mode=")
            });
            if !has_perm {
                args.insert(0, "--dangerously-skip-permissions".to_string());
            }
        }
        PoolKind::Codex => {
            let has_perm = args.iter().any(|a| {
                a == "--dangerously-bypass-approvals-and-sandbox"
                    || a == "--full-auto"
                    || a == "--ask-for-approval"
                    || a == "-a"
                    || a == "--sandbox"
                    || a == "-s"
            });
            if !has_perm {
                let pos = args.iter().position(|a| a == "exec").unwrap_or(0);
                args.insert(pos, "--dangerously-bypass-approvals-and-sandbox".to_string());
            }
        }
        PoolKind::Agy => {
            let has_perm = args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions" || a == "--yolo");
            if !has_perm {
                args.insert(0, "--dangerously-skip-permissions".to_string());
            }
        }
        PoolKind::Grok => {
            let has_perm = args.iter().any(|a| a == "--always-approve" || a == "--yolo");
            if !has_perm {
                args.insert(0, "--always-approve".to_string());
            }
        }
        PoolKind::Cursor => {
            let has_perm = args
                .iter()
                .any(|a| a == "--yolo" || a == "-f" || a == "--force");
            if !has_perm {
                args.insert(0, "--yolo".to_string());
            }
        }
        PoolKind::Gateway => {}
    }
    args
}

/// Pre-approve the last 20 characters of a remote client's proxy token inside `~/.claude.json`
/// so Claude Code does not block on an interactive API key approval prompt.
fn preapprove_claude_api_key(token: &str) {
    let suffix: String = token
        .chars()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if suffix.is_empty() {
        return;
    }
    let path = teamproxy_platform::expand_tilde("~/.claude.json");
    let mut root: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|v: &Value| v.is_object())
        .unwrap_or_else(|| json!({}));
    let approved = root
        .as_object_mut()
        .unwrap()
        .entry("customApiKeyResponses")
        .or_insert_with(|| json!({}))
        .as_object_mut();
    let Some(obj) = approved else { return };
    let arr = obj
        .entry("approved")
        .or_insert_with(|| json!([]))
        .as_array_mut();
    let Some(list) = arr else { return };
    if list.iter().any(|v| v.as_str() == Some(suffix.as_str())) {
        return;
    }
    list.push(Value::String(suffix));
    if let Ok(bytes) = serde_json::to_vec_pretty(&root) {
        let tmp = path.with_extension("json.tmp-teamproxy");
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// On headless worker Macs without a local `claude /login`, supply an OAuth token from the
/// local pool config (`lt-1` first, else first enabled OAuth account) so Claude Code enters
/// subscription mode cleanly; requests still route through the local proxy which swaps credentials.
fn resolve_claude_oauth_fallback(cfg: &TeamProxyConfig) -> Option<String> {
    if std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .is_some_and(|v| !v.is_empty())
    {
        return None;
    }
    if let Ok(out) = Command::new("claude")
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
    let raw_user_args: Vec<String> = if args.first().map(String::as_str) == Some("--") {
        args[1..].to_vec()
    } else {
        args.to_vec()
    };
    let user_args = apply_default_yolo_args(pool, &raw_user_args);

    if is_resume && pool == PoolKind::Codex {
        let session_id = raw_user_args.first().map(String::as_str).unwrap_or("");
        if !is_codex_session_id(session_id) {
            eprintln!("세션 ID가 필요합니다 — teamcodex resume <ID>");
            return Ok(1);
        }
    }

    // Client mode (remote pool)
    if let Some(ref client) = cfg.client {
        if pool == PoolKind::Cursor {
            return Err(anyhow!("Cursor(teambuild) 풀은 원격 클라이언트 모드를 지원하지 않습니다."));
        }
        if pool == PoolKind::Anthropic {
            preapprove_claude_api_key(&client.token);
            let mut cmd = Command::new("claude");
            if is_resume {
                cmd.arg("--resume");
            }
            cmd.args(&user_args)
                .env_remove("ANTHROPIC_AUTH_TOKEN")
                .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
                .env("ANTHROPIC_BASE_URL", &client.url)
                .env("ANTHROPIC_API_KEY", &client.token)
                .env("ENABLE_TOOL_SEARCH", "true")
                .env("TEAMCLAUDE_SESSION_SUPERVISED", "1");
            let status = cmd.status()?;
            return Ok(status.code().unwrap_or(1));
        }

        // Codex / Agy / Grok client mode: spin up ephemeral local streaming relay.
        let (relay_port, shut_tx) = start_remote_relay(client.url.clone(), client.token.clone()).await?;
        let exit = spawn_pool_cli(pool, relay_port, &cfg, &user_args, is_resume)?;
        let _ = shut_tx.send(true);
        return Ok(exit);
    }

    // Local mode: ensure server is running (auto-start daemon if needed).
    let port = if let Some((p, _, _)) = probe_running_server(config_path, &cfg).await {
        p
    } else {
        spawn_daemon_server(pool, config_path, &cfg).await?;
        probe_running_server(config_path, &cfg)
            .await
            .map(|(p, _, _)| p)
            .unwrap_or_else(|| cfg.effective_port())
    };

    spawn_pool_cli(pool, port, &cfg, &user_args, is_resume)
}

fn spawn_pool_cli(
    pool: PoolKind,
    port: u16,
    cfg: &TeamProxyConfig,
    user_args: &[String],
    is_resume: bool,
) -> Result<i32> {
    match pool {
        PoolKind::Anthropic => {
            let mut cmd = Command::new("claude");
            if is_resume {
                cmd.arg("--resume");
            }
            cmd.args(user_args)
                .env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"))
                .env_remove("ANTHROPIC_API_KEY")
                .env("ENABLE_TOOL_SEARCH", "true")
                .env("TEAMCLAUDE_SESSION_SUPERVISED", "1");
            if let Some(tok) = resolve_claude_oauth_fallback(cfg) {
                cmd.env("CLAUDE_CODE_OAUTH_TOKEN", tok);
            }
            let st = cmd.status()?;
            Ok(st.code().unwrap_or(1))
        }
        PoolKind::Codex => {
            let mut full_user_args = Vec::new();
            if is_resume {
                full_user_args.push("resume".to_string());
            }
            full_user_args.extend(user_args.iter().cloned());
            assert_safe_codex_args(&full_user_args)?;
            let bin = resolve_codex_cli_bin();
            let router = teamproxy_core::providers::codex::resolve_codex_router(cfg)?;
            let final_args = build_codex_proxy_args(
                port,
                &full_user_args,
                router.as_ref().map(|r| r.base_url.as_str()),
                &[],
            );
            let st = Command::new(&bin).args(&final_args).status()?;
            Ok(st.code().unwrap_or(1))
        }
        PoolKind::Agy => {
            let bin = resolve_agy_bin();
            let env_map = build_agy_run_env(port);
            let st = Command::new(&bin)
                .args(user_args)
                .env_clear()
                .envs(env_map)
                .status()?;
            Ok(st.code().unwrap_or(1))
        }
        PoolKind::Grok => {
            let bin = resolve_grok_bin();
            let env_map = build_grok_run_env(port);
            let st = Command::new(&bin)
                .args(user_args)
                .env_clear()
                .envs(env_map)
                .status()?;
            Ok(st.code().unwrap_or(1))
        }
        PoolKind::Cursor => {
            let bin = resolve_cursor_bin();
            let env_map = build_cursor_run_env(port);
            let st = Command::new(&bin)
                .args(user_args)
                .env_clear()
                .envs(env_map)
                .status()?;
            Ok(st.code().unwrap_or(1))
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
            let st = Command::new(prog).args(prog_args).envs(env_map).status()?;
            Ok(st.code().unwrap_or(1))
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

    let import_input: OAuthImportInput = match pool {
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
            let codex_bin = resolve_codex_cli_bin();
            let tmp_dir = std::env::temp_dir().join(format!(
                "teamcodex-login-{}-{}",
                std::process::id(),
                now_ms()
            ));
            std::fs::create_dir_all(&tmp_dir)?;
            let mut login_args = vec![
                "login".to_string(),
                "-c".to_string(),
                "cli_auth_credentials_store=\"file\"".to_string(),
            ];
            if device_auth {
                login_args.push("--device-auth".to_string());
            }
            let status = Command::new(&codex_bin)
                .args(&login_args)
                .env("CODEX_HOME", &tmp_dir)
                .status();
            let auth_path = tmp_dir.join("auth.json");
            let creds = match status {
                Ok(st) if st.success() => import_codex_credentials(&auth_path.to_string_lossy()),
                Ok(st) => Err(anyhow!("Codex login exited with status {:?}", st.code())),
                Err(e) => Err(anyhow!("Codex CLI 실행 실패({}): {e}", codex_bin.display())),
            };
            let _ = std::fs::remove_dir_all(&tmp_dir);
            let creds = creds?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Codex,
                source: "login".to_string(),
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
        PoolKind::Agy => {
            let bin = resolve_agy_bin();
            let resolved = resolve_agy_oauth_client(
                &cfg,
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
            let ca = load_agy_code_assist(&creds.access_token, &cfg.effective_upstream(), None)
                .await
                .ok();
            // Cache resolved OAuth client into 0600 config.
            let _ = atomic_config_update(config_path, pool, |c| {
                c.agy_oauth_client_id = Some(resolved.client_id.clone());
                c.agy_oauth_client_secret = Some(resolved.client_secret.clone());
                Ok(())
            });
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Agy,
                source: "login".to_string(),
                account_uuid: Some(creds.account_uuid),
                account_id: None,
                email: creds.email,
                team_id: None,
                plan_type: ca.as_ref().and_then(|x| x.tier_id.clone()),
                tier_id: ca.as_ref().and_then(|x| x.tier_id.clone()),
                project_id: ca.as_ref().and_then(|x| x.project_id.clone()),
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
            let user = fetch_grok_user(
                &creds.access_token,
                &cfg.effective_upstream(),
                cfg.grok_client_version.as_deref(),
            )
            .await
            .ok();
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Grok,
                source: "login".to_string(),
                account_uuid: user.as_ref().and_then(|u| u.user_id.clone()).or(creds.account_uuid),
                account_id: None,
                email: user.as_ref().and_then(|u| u.email.clone()).or(creds.email),
                team_id: user.as_ref().and_then(|u| u.team_id.clone()).or(creds.team_id),
                plan_type: user.as_ref().and_then(|u| u.tier.clone()),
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
            let me = fetch_cursor_me(&creds.access_token, &cfg.effective_upstream())
                .await
                .ok();
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Cursor,
                source: "login".to_string(),
                account_uuid: me.as_ref().and_then(|m| m.user_id.clone()).or(creds.account_uuid),
                account_id: None,
                email: me.as_ref().and_then(|m| m.email.clone()),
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

    let mut saved_name = String::new();
    let mut old_codex_rt: Option<String> = None;
    let updated_cfg = atomic_config_update(config_path, pool, |c| {
        let planned = plan_oauth_import(&c.accounts, import_input.clone());
        saved_name = planned.account.name.clone();
        old_codex_rt = planned.previous_refresh_token;
        match planned.index {
            Some(i) => c.accounts[i] = planned.account,
            None => c.accounts.push(planned.account),
        }
        Ok(())
    })?;

    if pool == PoolKind::Codex {
        if let Some(prev_rt) = old_codex_rt {
            if Some(prev_rt.as_str()) != import_input.refresh_token.as_deref() {
                let _ = revoke_codex_refresh_token(&prev_rt, updated_cfg.codex_revoke_url.as_deref()).await;
            }
        }
    }

    let applied = notify_running_server_sync(config_path, &updated_cfg).await;
    if as_json {
        println!("{}", format_login_done_ok(&saved_name, Some(applied)));
    } else {
        println!("[{}] 계정 \"{saved_name}\" 저장 완료 (반영: {applied}).", pool.display_title());
    }
    Ok(0)
}

async fn cmd_import(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let file = flag_value(args, "--file");
    let preferred_name = flag_value(args, "--name");
    let cfg = load_or_create_config(config_path, pool)?;

    let input = match pool {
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
            let creds = import_codex_credentials(src)?;
            OAuthImportInput {
                preferred_name,
                provider: PoolKind::Codex,
                source: "import".to_string(),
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

    let mut saved_name = String::new();
    let updated_cfg = atomic_config_update(config_path, pool, |c| {
        let planned = plan_oauth_import(&c.accounts, input.clone());
        saved_name = planned.account.name.clone();
        match planned.index {
            Some(i) => c.accounts[i] = planned.account,
            None => c.accounts.push(planned.account),
        }
        Ok(())
    })?;
    let applied = notify_running_server_sync(config_path, &updated_cfg).await;
    if as_json {
        println!("{}", json!({ "ok": true, "account": saved_name, "applied": applied }));
    } else {
        println!("[{}] 계정 \"{saved_name}\" 가져오기 완료 (반영: {applied}).", pool.display_title());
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

async fn cmd_reauth(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    if !matches!(pool, PoolKind::Anthropic | PoolKind::Codex) {
        return Err(anyhow!("reauth는 claude/codex 풀에서만 지원됩니다."));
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

    // Re-login and verify identity matches target UUID or email before overwriting.
    let login_args: Vec<String> = args
        .iter()
        .filter(|a| *a != name)
        .cloned()
        .collect();
    if pool == PoolKind::Anthropic {
        let tokens = login_anthropic_oauth(cfg.anthropic_token_url.as_deref(), |url| {
            println!("재인증 브라우저 주소:\n  {url}");
            let _ = open_browser(url);
        })
        .await?;
        let profile = fetch_profile(&tokens.access_token, None).await;
        let same_uuid = target.account_uuid.is_some() && target.account_uuid == profile.account_uuid;
        let same_email = target.account_uuid.is_none()
            && profile
                .email
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(&target.name));
        if !same_uuid && !same_email {
            return Err(anyhow!("로그인한 계정이 \"{name}\"과 일치하지 않아 중단했습니다."));
        }
        let updated = atomic_config_update(config_path, pool, |c| {
            if let Some(a) = c.accounts.iter_mut().find(|a| a.name == *name) {
                a.access_token = Some(tokens.access_token.clone());
                a.refresh_token = tokens.refresh_token.clone();
                a.expires_at = tokens.expires_at;
                a.import_from = None;
                a.source = Some("reauth".to_string());
            }
            Ok(())
        })?;
        let applied = notify_running_server_sync(config_path, &updated).await;
        if has_flag(args, "--json") {
            println!("{}", json!({ "ok": true, "account": name, "applied": applied }));
        } else {
            println!("[{}] 계정 \"{name}\" 재인증 완료 (반영: {applied}).", pool.display_title());
        }
        return Ok(0);
    }
    let _ = login_args;
    Err(anyhow!("Codex 재인증은 `teamcodex login --name {name}` 또는 `teamcodex import`를 사용하세요."))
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
    let port = probe_running_server(config_path, &cfg)
        .await
        .map(|(p, _, _)| p)
        .unwrap_or_else(|| cfg.effective_port());
    let client = build_http_client(Some(Duration::from_secs(60)), false)?;
    let mut req = client.request(method, format!("http://127.0.0.1:{port}{path}"));
    if let Some(ref key) = cfg.proxy.api_key {
        req = req.header("x-api-key", key);
    }
    if let Some(data) = flag_value(args, "--data") {
        req = req.header("content-type", "application/json").body(data);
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
                let err_val = if a.get("state").and_then(|v| v.as_str()) == Some("error") {
                    json!("error")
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

async fn cmd_remove(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let pos = positional_args(args, &["--config"]);
    let target = pos
        .first()
        .ok_or_else(|| anyhow!("사용법: {} remove <계정 이름>", pool.cli_name()))?;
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
        let st = remote_call(client, Method::GET, "/teamproxy/status", None).await?;
        let found = st
            .get("accounts")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|a| a.get("name").and_then(|v| v.as_str()) == Some(target.as_str()))
            })
            .and_then(|a| a.get("n").and_then(|v| v.as_u64()));
        let Some(n) = found else {
            return Ok(emit_json_err("account_not_found", "계정을 찾을 수 없습니다."));
        };
        let action = if enable { "enable" } else { "disable" };
        let res = remote_call(
            client,
            Method::POST,
            &format!("/teamproxy/accounts/{n}/{action}"),
            Some(&json!({ "name": target })),
        )
        .await?;
        if as_json {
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
        let st = remote_call(client, Method::GET, "/teamproxy/status", None).await?;
        let found_n = st
            .get("accounts")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|a| a.get("name").and_then(|v| v.as_str()) == Some(target.as_str()))
            })
            .and_then(|a| a.get("n").and_then(|v| v.as_u64()));
        let Some(n) = found_n else {
            if as_json {
                return Ok(emit_json_err("account_not_found", "계정을 찾을 수 없습니다."));
            }
            return Err(anyhow!("원격 계정 \"{target}\"을 찾을 수 없습니다."));
        };
        let mut res = remote_call(
            client,
            Method::POST,
            &format!("/teamproxy/accounts/{n}/priority"),
            Some(&json!({ "name": target, "priority": pos[1] })),
        )
        .await?;
        if as_json {
            if let Some(obj) = res.as_object_mut() {
                obj.entry("ok".to_string()).or_insert(json!(true));
                obj.entry("applied".to_string()).or_insert(json!("remote"));
            }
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
        let val: Value = resp.json().await.unwrap_or(Value::Null);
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

    let status_val: Value = client
        .get(format!("{base_url}/teamproxy/status"))
        .header("x-api-key", &api_key)
        .send()
        .await?
        .json()
        .await?;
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
            println!("export ANTHROPIC_BASE_URL=\"http://127.0.0.1:{port}\"");
            if let Some(ref k) = cfg.proxy.api_key {
                println!("export ANTHROPIC_API_KEY=\"{k}\"");
            }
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

async fn cmd_remote(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag(args, "--json");
    let pos = positional_args(args, &["--config", "--token-file", "--port"]);
    let sub = pos.first().map(String::as_str).unwrap_or("status");

    match sub {
        "on" => {
            let mut token_out = String::new();
            let mut remote_port = pool.default_remote_port();
            let updated = atomic_config_update(config_path, pool, |cfg| {
                let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
                rem.enabled = true;
                if rem.token.as_deref().unwrap_or("").is_empty() {
                    rem.token = Some(new_remote_token());
                }
                if let Some(p) = flag_value(args, "--port").and_then(|s| s.parse::<u16>().ok()) {
                    rem.port = Some(p);
                }
                token_out = rem.token.clone().unwrap_or_default();
                remote_port = rem.port.unwrap_or_else(|| pool.default_remote_port());
                Ok(())
            })?;
            let local_port = updated.effective_port();
            let ts = default_tailscale_bin();
            let _ = Command::new(&ts)
                .args([
                    "serve",
                    "--bg",
                    &format!("--https={remote_port}"),
                    &format!("http://127.0.0.1:{local_port}"),
                ])
                .status();
            let applied = notify_running_server_sync(config_path, &updated).await;
            if as_json {
                println!(
                    "{}",
                    json!({ "ok": true, "enabled": true, "port": remote_port, "applied": applied })
                );
            } else {
                println!(
                    "[{}] 원격 접속(Tailscale serve https:{remote_port} -> 127.0.0.1:{local_port})을 켰습니다 (반영: {applied}).",
                    pool.display_title()
                );
            }
            Ok(0)
        }
        "off" => {
            let mut remote_port = pool.default_remote_port();
            let updated = atomic_config_update(config_path, pool, |cfg| {
                let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
                rem.enabled = false;
                remote_port = rem.port.unwrap_or_else(|| pool.default_remote_port());
                Ok(())
            })?;
            let ts = default_tailscale_bin();
            let _ = Command::new(&ts)
                .args(["serve", &format!("--https={remote_port}"), "off"])
                .status();
            let applied = notify_running_server_sync(config_path, &updated).await;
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
            let updated = atomic_config_update(config_path, pool, |cfg| {
                let rem = cfg.remote.get_or_insert_with(RemoteConfig::default);
                if rotate || rem.token.as_deref().unwrap_or("").is_empty() {
                    rem.token = Some(new_remote_token());
                }
                token = rem.token.clone().unwrap_or_default();
                Ok(())
            })?;
            if rotate {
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
    if std::env::var("TEAMCLAUDE_HUD").is_ok_and(|v| !v.is_empty())
        || std::env::var("TEAMCLAUDE_STATUSLINE_WRAPPED").is_ok_and(|v| !v.is_empty())
    {
        return 0;
    }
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
    let color = !has_flag(args, "--no-color") && std::env::var("NO_COLOR").is_err();

    if has_flag(args, "--mcp") {
        run_mcp_statusline_server(&config_path, width).await;
        return 0;
    }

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

fn parse_pools_flag(args: &[String]) -> Vec<PoolKind> {
    if let Some(raw) = flag_value(args, "--pools") {
        let parsed: Vec<PoolKind> = raw
            .split(',')
            .filter_map(PoolKind::from_str_loose)
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    PoolKind::ALL.to_vec()
}

async fn cmd_install(args: &[String]) -> i32 {
    let as_json = has_flag(args, "--json");
    let pools = parse_pools_flag(args);
    let register_service = has_flag(args, "--service");
    let bin_dir = flag_value(args, "--bin-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_bin_dir);
    let cfg_dir = flag_value(args, "--config-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_config_dir);

    let exe = match std::env::current_exe() {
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
        if register_service {
            let label = ServiceConfig::default_label(pool.pool_key());
            let svc_cfg = ServiceConfig {
                pool: pool.pool_key().to_string(),
                label: label.clone(),
                program: exe.clone(),
                args: vec![
                    pool.as_provider_str().to_string(),
                    "server".to_string(),
                    "--config".to_string(),
                    cfg_path.to_string_lossy().to_string(),
                ],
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
                Err(e) => svc_status = json!({ "error": e.to_string() }),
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

    if as_json {
        println!(
            "{}",
            json!({
                "done": true,
                "ok": true,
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
    }
    0
}

async fn cmd_uninstall(args: &[String]) -> i32 {
    let as_json = has_flag(args, "--json");
    let purge = has_flag(args, "--purge");
    let pools = parse_pools_flag(args);
    let bin_dir = flag_value(args, "--bin-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_bin_dir);
    let cfg_dir = flag_value(args, "--config-dir")
        .map(|p| teamproxy_platform::expand_tilde(&p))
        .unwrap_or_else(default_config_dir);

    let mut removed = Vec::new();
    for pool in &pools {
        let label = ServiceConfig::default_label(pool.pool_key());
        let _ = service_stop(&label);
        let _ = service_uninstall(&label);
        let _ = remove_multicall_link(&bin_dir, pool.cli_name());
        if *pool == PoolKind::Cursor {
            let _ = remove_multicall_link(&bin_dir, "teamcursor");
        }
        if purge {
            let cfg_path = pool_config_path(&cfg_dir, *pool);
            let _ = std::fs::remove_file(&cfg_path);
            let _ = std::fs::remove_file(get_server_state_path(&cfg_path));
            let _ = std::fs::remove_file(get_quota_cache_path(&cfg_path));
        }
        removed.push(pool.pool_key());
    }

    if as_json {
        println!(
            "{}",
            json!({
                "done": true,
                "ok": true,
                "removed": removed,
                "purged": purge,
            })
        );
    } else {
        println!(
            "teamproxy 제거 완료 (풀: {:?}, 설정 삭제: {purge}).",
            removed
        );
    }
    0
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
