//! CLI subcommands for `teamcodex dot …` (`status`, `on`, `off`, `check`, `setup`, `prompt`,
//! `subs`, `restart-tunnel`, `reset-owner`, and the optional stdio entrypoint `mcp-serve`).

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use crate::commands::{
    flag_value_before_sep, has_flag_before_double_dash, json_error_line, local_proxy_key,
    positional_args,
};
use crate::statusline::probe_running_server;
use teamproxy_core::config::{load_or_create_config, redact_log_line, PoolKind, TeamProxyConfig};
use teamproxy_core::dot_bridge::{
    default_dot_dir, resolve_dot_dir, serve_mcp_io, DotTransportMode, BOOTSTRAP_PROMPT_KO,
    CHATGPT_CONNECTORS_URL, CHATGPT_HOME_URL, PLATFORM_API_KEYS_URL, PLATFORM_TUNNELS_URL,
};
use teamproxy_core::gemini_mcp::EGO_INSTALL_URL;
use teamproxy_core::tls::build_http_client;
use teamproxy_server::dot_adapter::{DotConfigPatch, DotController, DotStatusSnapshot};

/// Optional stdio MCP entrypoint (`teamcodex dot mcp-serve [--dot-dir <dir>]`).
pub async fn cmd_dot_mcp_serve(args: &[String]) -> i32 {
    let dot_dir = flag_value_before_sep(args, "--dot-dir")
        .map(|raw| teamproxy_platform::expand_tilde(&raw))
        .unwrap_or_else(default_dot_dir);
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    match serve_mcp_io(dot_dir, stdin, stdout).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!(
                "[teamcodex dot mcp-serve] 오류: {}",
                redact_log_line(&e.to_string())
            );
            1
        }
    }
}

/// Entry point for `teamcodex dot ...` user commands.
pub async fn cmd_dot(pool: PoolKind, config_path: &Path, args: &[String]) -> Result<i32> {
    let as_json = has_flag_before_double_dash(args, "--json");
    if pool != PoolKind::Codex {
        let msg = "ChatGPT Dot 연동(dot)은 Codex 풀(teamcodex) 전용 명령입니다.";
        if as_json {
            println!("{}", json_error_line("pool_mismatch", msg));
            return Ok(1);
        }
        bail!("{msg}");
    }

    let pos = positional_args(
        args,
        &[
            "--config",
            "--dot-dir",
            "--mode",
            "--transport",
            "--ego-profile",
            "--tunnel-id",
            "--org-id",
            "--api-key",
            "--model",
            "--effort",
            "--health-port",
            "--auto-tunnel",
            "--timeout-secs",
        ],
    );
    let sub = pos.first().map(String::as_str).unwrap_or("status");
    if sub == "mcp-serve" {
        return Ok(cmd_dot_mcp_serve(args).await);
    }

    let cfg = load_or_create_config(config_path, pool)?;
    let explicit_dot_dir = flag_value_before_sep(args, "--dot-dir")
        .map(|raw| teamproxy_platform::expand_tilde(&raw));
    let allow_live_server = explicit_dot_dir.is_none();
    let dot_dir =
        explicit_dot_dir.unwrap_or_else(|| resolve_dot_dir(Some(&cfg), Some(config_path)));

    match sub {
        "status" => {
            let (snap, server_live) =
                fetch_or_local_status(config_path, &cfg, &dot_dir, allow_live_server).await;
            emit_dot_status(&snap, server_live, as_json);
            Ok(0)
        }
        "on" | "enable" => {
            let (snap, server_live) =
                toggle_live_or_local(config_path, &cfg, &dot_dir, true, allow_live_server).await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "serverLive": server_live,
                        "status": snap,
                    }))?
                );
            } else {
                println!(
                    "ChatGPT Dot 연동을 켰습니다 (일반 Codex 계정·API는 사용하지 않습니다 · {}).",
                    if server_live {
                        "실행 중인 teamcodex 서버에 즉시 반영됨"
                    } else {
                        "설정 저장됨"
                    }
                );
                print_status_summary(&snap);
            }
            Ok(0)
        }
        "off" | "disable" => {
            let (snap, server_live) =
                toggle_live_or_local(config_path, &cfg, &dot_dir, false, allow_live_server).await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "serverLive": server_live,
                        "status": snap,
                    }))?
                );
            } else {
                println!(
                    "ChatGPT Dot 연동을 껐습니다 (기존 Codex 계정 풀로 복귀 · {}).",
                    if server_live {
                        "실행 중인 teamcodex 서버에 즉시 반영됨"
                    } else {
                        "설정 저장됨"
                    }
                );
            }
            Ok(0)
        }
        "check" | "probe" | "scan" => {
            let res = probe_ego_live_or_local(config_path, &cfg, &dot_dir, allow_live_server).await;
            match res {
                Ok((snap, server_live)) => {
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "serverLive": server_live,
                                "status": snap,
                            }))?
                        );
                    } else {
                        println!(
                            "EGO 브라우저 ChatGPT Dot 연결 확인 완료: {} ({})",
                            snap.ego_status
                                .masked_email
                                .as_deref()
                                .unwrap_or("로그인 확인됨"),
                            snap.ego_status.plan.as_deref().unwrap_or("활성")
                        );
                        print_status_summary(&snap);
                    }
                    Ok(0)
                }
                Err(e) => {
                    let msg = redact_log_line(&e.to_string());
                    if as_json {
                        println!("{}", json_error_line("dot_ego_not_ready", &msg));
                        Ok(1)
                    } else {
                        bail!("{msg}");
                    }
                }
            }
        }
        "setup" => {
            let patch = parse_setup_patch(args)?;
            let (snap, server_live) =
                patch_live_or_local(config_path, &cfg, &dot_dir, patch, allow_live_server).await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "serverLive": server_live,
                        "status": snap,
                    }))?
                );
            } else {
                println!("ChatGPT Dot 연동 설정을 저장했습니다.");
                print_status_summary(&snap);
            }
            Ok(0)
        }
        "prompt" => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "promptKo": BOOTSTRAP_PROMPT_KO,
                        "chatgptConnectorsUrl": CHATGPT_CONNECTORS_URL,
                    }))?
                );
            } else {
                println!("# (고급 공식 터널 모드 전용) 개인 ChatGPT Dot 대화에 아래 프롬프트를 1회 붙여넣으세요:\n");
                println!("{BOOTSTRAP_PROMPT_KO}");
            }
            Ok(0)
        }
        "subs" => {
            let (snap, _) =
                fetch_or_local_status(config_path, &cfg, &dot_dir, allow_live_server).await;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "activeSubscriptions": snap.active_subscriptions,
                        "subscriptionRefreshBefore": snap.subscription_refresh_before,
                        "subscriptions": snap.subscriptions,
                    }))?
                );
            } else if snap.subscriptions.is_empty() {
                println!("등록된 MCP Events 구독이 없습니다 (기본 EGO 브라우저 직결 모드에서는 구독 설정이 필요 없습니다).");
            } else {
                println!(
                    "활성 구독: {}개 (전체 {}개)",
                    snap.active_subscriptions,
                    snap.subscriptions.len()
                );
                for s in &snap.subscriptions {
                    println!(
                        "  - {} · host={} · 만료={} · 상태={} · 누적전달={}회",
                        s.id,
                        s.callback_host.as_deref().unwrap_or("-"),
                        s.refresh_before.as_deref().unwrap_or("무기한"),
                        if s.expired { "만료됨" } else { "활성" },
                        s.delivered
                    );
                }
            }
            Ok(0)
        }
        "restart-tunnel" => {
            let (snap, live) = post_simple_live_or_local(
                config_path,
                &cfg,
                &dot_dir,
                "/teamproxy/dot/tunnel/restart",
                allow_live_server,
            )
            .await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "serverLive": live,
                        "status": snap,
                    }))?
                );
            } else if live {
                println!("실행 중인 teamcodex 서버의 순수 Rust 내장 터널 재연결을 요청했습니다.");
            } else {
                println!("teamcodex 서버가 꺼져 있습니다 (`teamcodex server` 기동 시 자동 연결됩니다).");
            }
            Ok(0)
        }
        "reset-owner" => {
            let (snap, live) = post_simple_live_or_local(
                config_path,
                &cfg,
                &dot_dir,
                "/teamproxy/dot/reset-owner",
                allow_live_server,
            )
            .await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "serverLive": live,
                        "status": snap,
                    }))?
                );
            } else {
                println!("ChatGPT 소유자 계정 핀(openai/subject)을 초기화했습니다.");
            }
            Ok(0)
        }
        other => bail!(
            "알 수 없는 `teamcodex dot` 하위 명령입니다: {other} (지원: status, on, off, check, setup, prompt, subs, restart-tunnel, reset-owner)"
        ),
    }
}

fn parse_setup_patch(args: &[String]) -> Result<DotConfigPatch> {
    let mut patch = DotConfigPatch::default();
    if has_flag_before_double_dash(args, "--on") {
        patch.enabled = Some(true);
    } else if has_flag_before_double_dash(args, "--off") {
        patch.enabled = Some(false);
    }
    if let Some(raw_mode) =
        flag_value_before_sep(args, "--mode").or_else(|| flag_value_before_sep(args, "--transport"))
    {
        patch.transport = Some(DotTransportMode::parse(&raw_mode)?);
    }
    patch.ego_profile_id = flag_value_before_sep(args, "--ego-profile");
    patch.tunnel_id = flag_value_before_sep(args, "--tunnel-id");
    patch.organization_id = flag_value_before_sep(args, "--org-id");
    patch.default_dot_model = flag_value_before_sep(args, "--model");
    patch.default_effort = flag_value_before_sep(args, "--effort");
    if let Some(hp) = flag_value_before_sep(args, "--health-port") {
        patch.tunnel_health_port = Some(
            hp.parse::<u16>()
                .map_err(|_| anyhow!("--health-port 값이 올바른 포트 번호가 아닙니다: {hp}"))?,
        );
    }
    if let Some(ts) = flag_value_before_sep(args, "--timeout-secs") {
        patch.turn_timeout_secs = Some(
            ts.parse::<u64>()
                .map_err(|_| anyhow!("--timeout-secs 값이 올바른 초 단위가 아닙니다: {ts}"))?,
        );
    }
    if let Some(auto) = flag_value_before_sep(args, "--auto-tunnel") {
        patch.auto_start_tunnel = Some(match auto.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" => true,
            "off" | "false" | "0" => false,
            _ => bail!("--auto-tunnel 값은 on 또는 off여야 합니다."),
        });
    }
    if has_flag_before_double_dash(args, "--clear-api-key") {
        patch.clear_api_key = true;
    } else if has_flag_before_double_dash(args, "--api-key-stdin") {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        let trimmed = buf.trim().to_string();
        if trimmed.is_empty() {
            bail!("표준 입력으로 전달된 런타임 API 키가 비어 있습니다.");
        }
        patch.api_key = Some(trimmed);
    } else if let Some(k) = flag_value_before_sep(args, "--api-key") {
        patch.api_key = Some(k);
    }
    Ok(patch)
}

async fn live_server_call(
    config_path: &Path,
    cfg: &TeamProxyConfig,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
    allow_live_server: bool,
    timeout_secs: u64,
) -> Option<Result<DotStatusSnapshot>> {
    if !allow_live_server {
        return None;
    }
    let (port, verified_pid, _) = probe_running_server(config_path, cfg).await?;
    verified_pid?;
    let client = build_http_client(Some(Duration::from_secs(timeout_secs)), false).ok()?;
    let url = format!("http://127.0.0.1:{port}{path}");
    let mut req = client
        .request(method, &url)
        .header("Host", format!("127.0.0.1:{port}"));
    if let Some(key) = local_proxy_key(cfg, verified_pid) {
        req = req.header("x-api-key", key);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.ok()?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    if status.is_success() {
        let snap: DotStatusSnapshot = serde_json::from_value(val.get("status")?.clone()).ok()?;
        Some(Ok(snap))
    } else {
        let msg = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Dot 제어 요청 실패");
        Some(Err(anyhow!("{msg}")))
    }
}

async fn fetch_or_local_status(
    config_path: &Path,
    cfg: &TeamProxyConfig,
    dot_dir: &Path,
    allow_live_server: bool,
) -> (DotStatusSnapshot, bool) {
    if let Some(Ok(snap)) = live_server_call(
        config_path,
        cfg,
        reqwest::Method::GET,
        "/teamproxy/dot/status",
        None,
        allow_live_server,
        5,
    )
    .await
    {
        return (snap, true);
    }
    let ctrl = DotController::for_dot_dir(dot_dir.to_path_buf());
    (ctrl.status_snapshot(), false)
}

async fn probe_ego_live_or_local(
    config_path: &Path,
    cfg: &TeamProxyConfig,
    dot_dir: &Path,
    allow_live_server: bool,
) -> Result<(DotStatusSnapshot, bool)> {
    if let Some(res) = live_server_call(
        config_path,
        cfg,
        reqwest::Method::POST,
        "/teamproxy/dot/ego/probe",
        Some(json!({})),
        allow_live_server,
        50,
    )
    .await
    {
        return res.map(|s| (s, true));
    }
    let ctrl = DotController::for_dot_dir(dot_dir.to_path_buf());
    Ok((ctrl.probe_ego().await?, false))
}

async fn toggle_live_or_local(
    config_path: &Path,
    cfg: &TeamProxyConfig,
    dot_dir: &Path,
    enabled: bool,
    allow_live_server: bool,
) -> Result<(DotStatusSnapshot, bool)> {
    if let Some(res) = live_server_call(
        config_path,
        cfg,
        reqwest::Method::POST,
        "/teamproxy/dot/toggle",
        Some(json!({ "enabled": enabled })),
        allow_live_server,
        5,
    )
    .await
    {
        return res.map(|s| (s, true));
    }
    let ctrl = DotController::for_dot_dir(dot_dir.to_path_buf());
    Ok((ctrl.set_enabled(enabled)?, false))
}

async fn patch_live_or_local(
    config_path: &Path,
    cfg: &TeamProxyConfig,
    dot_dir: &Path,
    patch: DotConfigPatch,
    allow_live_server: bool,
) -> Result<(DotStatusSnapshot, bool)> {
    let body = json!({
        "enabled": patch.enabled,
        "transport": patch.transport,
        "egoProfileId": patch.ego_profile_id,
        "tunnelId": patch.tunnel_id,
        "organizationId": patch.organization_id,
        "apiKey": patch.api_key,
        "clearApiKey": patch.clear_api_key,
        "defaultDotModel": patch.default_dot_model,
        "defaultEffort": patch.default_effort,
        "autoStartTunnel": patch.auto_start_tunnel,
        "tunnelHealthPort": patch.tunnel_health_port,
        "turnTimeoutSecs": patch.turn_timeout_secs,
    });
    if let Some(res) = live_server_call(
        config_path,
        cfg,
        reqwest::Method::POST,
        "/teamproxy/dot/config",
        Some(body),
        allow_live_server,
        5,
    )
    .await
    {
        return res.map(|s| (s, true));
    }
    let ctrl = DotController::for_dot_dir(dot_dir.to_path_buf());
    Ok((ctrl.apply_patch(patch)?, false))
}

async fn post_simple_live_or_local(
    config_path: &Path,
    cfg: &TeamProxyConfig,
    dot_dir: &Path,
    path: &str,
    allow_live_server: bool,
) -> Result<(DotStatusSnapshot, bool)> {
    if let Some(res) = live_server_call(
        config_path,
        cfg,
        reqwest::Method::POST,
        path,
        Some(json!({})),
        allow_live_server,
        5,
    )
    .await
    {
        return res.map(|s| (s, true));
    }
    let ctrl = DotController::for_dot_dir(dot_dir.to_path_buf());
    let snap = if path.ends_with("/reset-owner") {
        ctrl.reset_owner_pin()?
    } else {
        ctrl.status_snapshot()
    };
    Ok((snap, false))
}

fn emit_dot_status(snap: &DotStatusSnapshot, server_live: bool, as_json: bool) {
    if as_json {
        let out = json!({
            "ok": true,
            "serverLive": server_live,
            "status": snap,
            "urls": {
                "egoInstall": EGO_INSTALL_URL,
                "chatgptHome": CHATGPT_HOME_URL,
                "platformTunnels": PLATFORM_TUNNELS_URL,
                "platformApiKeys": PLATFORM_API_KEYS_URL,
                "chatgptConnectors": CHATGPT_CONNECTORS_URL,
            },
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return;
    }
    println!(
        "ChatGPT Dot 연동 모드: {}",
        if snap.enabled {
            "켜짐 (일반 Codex 계정·API 미사용)"
        } else {
            "꺼짐 (기존 Codex 계정 풀 사용)"
        }
    );
    print_status_summary(snap);
}

fn print_status_summary(snap: &DotStatusSnapshot) {
    match snap.transport {
        DotTransportMode::Ego => {
            println!("  연결 방식: EGO 브라우저 직결 (무설정 · 터널/API 키/프롬프트 불필요)");
            println!(
                "  연동 준비 상태: {}",
                if snap.ready {
                    "준비 완료 (체크 즉시 Dot으로 동작)"
                } else {
                    snap.not_ready_reason_ko
                        .as_deref()
                        .unwrap_or("EGO 브라우저 확인 대기")
                }
            );
            let ego_desc = match (&snap.ego_path, snap.ego_status.ready) {
                (Some(_), true) => format!(
                    "연결 확인됨 · {} ({} · 프로필: {})",
                    snap.ego_status.masked_email.as_deref().unwrap_or("ChatGPT"),
                    snap.ego_status.plan.as_deref().unwrap_or("활성"),
                    snap.ego_status.profile_name.as_deref().unwrap_or("기본"),
                ),
                (Some(path), false) => {
                    format!("설치됨 ({path}) · 첫 요청 또는 `teamcodex dot check` 시 자동 연결")
                }
                (None, _) => "미설치 (`ego-browser` 설치 후 ChatGPT 로그인 필요)".to_string(),
            };
            println!("  EGO ChatGPT Dot: {ego_desc}");
            if let Some(ref err) = snap.ego_status.last_error {
                println!("  최근 EGO 오류: {err}");
            }
        }
        DotTransportMode::Tunnel => {
            println!(
                "  연결 방식: 공식 Secure MCP Tunnel (100% 순수 Rust 내장 · 외부 tunnel-client 설치 불필요)"
            );
            println!(
                "  연동 준비 상태: {}",
                if snap.ready {
                    "준비 완료"
                } else {
                    snap.not_ready_reason_ko
                        .as_deref()
                        .unwrap_or("설정 또는 구독 대기 중")
                }
            );
            println!(
                "  Tunnel ID: {} · 런타임 API 키: {}",
                snap.tunnel_id.as_deref().unwrap_or("(미설정)"),
                if snap.has_api_key {
                    "저장됨 (0600)"
                } else {
                    "(미설정)"
                }
            );
            println!(
                "  순수 Rust 내장 터널: {} (처리 명령 {}건)",
                if snap.tunnel_connected {
                    "연결됨"
                } else if snap.tunnel_running {
                    "연결 중"
                } else {
                    "대기/중지"
                },
                snap.tunnel_handled_commands
            );
            if let Some(ref err) = snap.tunnel_last_error {
                println!("  터널 최근 오류: {err}");
            }
            println!(
                "  활성 이벤트 구독: {}개 · 갱신 기한: {}",
                snap.active_subscriptions,
                snap.subscription_refresh_before
                    .as_deref()
                    .unwrap_or("(없음)")
            );
        }
    }
    println!(
        "  기본 서브레인: {} (강도: {})",
        snap.default_dot_model, snap.default_effort
    );
    println!("  상태 폴더: {}", snap.dot_dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use teamproxy_core::dot_bridge::{has_runtime_api_key, is_dot_enabled_in, load_dot_config};

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[tokio::test]
    async fn cli_dot_defaults_to_zero_setup_ego_and_supports_embedded_tunnel_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("codex.json");
        let dot_dir = tmp.path().join("codex.dot");
        let dir_str = dot_dir.to_string_lossy().to_string();

        // Non-Codex pools are refused cleanly.
        assert!(cmd_dot(PoolKind::Anthropic, &cfg_path, &s(&["status"]))
            .await
            .is_err());
        assert_eq!(
            cmd_dot(PoolKind::Anthropic, &cfg_path, &s(&["status", "--json"]))
                .await
                .unwrap(),
            1
        );

        // Zero-setup `teamcodex dot on` enables `DotTransportMode::Ego` with zero tunnel settings.
        assert_eq!(
            cmd_dot(PoolKind::Codex, &cfg_path, &s(&["on", "--dot-dir", &dir_str, "--json"]))
                .await
                .unwrap(),
            0
        );
        let default_cfg = load_dot_config(&dot_dir).unwrap();
        assert!(default_cfg.enabled);
        assert_eq!(default_cfg.transport, DotTransportMode::Ego);

        // Switching to headless embedded tunnel mode works too.
        let code = cmd_dot(
            PoolKind::Codex,
            &cfg_path,
            &s(&[
                "setup",
                "--dot-dir",
                &dir_str,
                "--mode",
                "tunnel",
                "--tunnel-id",
                "tunnel_cli_01",
                "--api-key",
                "sk-runtime-cli-secret",
                "--model",
                "dot-terra",
                "--effort",
                "persistent",
                "--on",
                "--json",
            ]),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert!(is_dot_enabled_in(&dot_dir));
        assert!(has_runtime_api_key(&dot_dir));
        let loaded = load_dot_config(&dot_dir).unwrap();
        assert_eq!(loaded.transport, DotTransportMode::Tunnel);
        assert_eq!(loaded.tunnel_id.as_deref(), Some("tunnel_cli_01"));
        assert_eq!(loaded.default_dot_model, "gpt-6.1-terra");
        assert_eq!(loaded.default_effort, "max");

        let off_code = cmd_dot(
            PoolKind::Codex,
            &cfg_path,
            &s(&["off", "--dot-dir", &dir_str, "--json"]),
        )
        .await
        .unwrap();
        assert_eq!(off_code, 0);
        assert!(!is_dot_enabled_in(&dot_dir));
    }
}
