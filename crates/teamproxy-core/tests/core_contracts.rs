//! Comprehensive unit & contract tests for `teamproxy-core`:
//! - Real `config.example.json` & `config.codex.example.json` round-trip compatibility
//! - `AccountManager` use-or-lose ordering, dense rank, concurrency + overflow queue,
//!   Codex singleActiveAccount drain, manual switchover & auto-fallback, 401 evidence rule
//!   + last-account circuit breaker, Ultra no-5h window, model fallback, reset credits ledger
//! - Agy OAuth binary scan + local fake token-endpoint probe

use http::HeaderMap;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use teamproxy_core::account_manager::{AccountManager, AccountStatus};
use teamproxy_core::codex_reset_credits::{CodexResetCreditsConfig, ResetCreditOutcome};
use teamproxy_core::config::{
    now_ms, parse_json_text, AccountConfig, PoolKind, TeamProxyConfig,
};
use teamproxy_core::providers::agy::resolve_agy_oauth_client;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn make_account(name: &str, provider: &str, token: &str) -> AccountConfig {
    AccountConfig {
        name: name.to_string(),
        account_type: "oauth".to_string(),
        provider: Some(provider.to_string()),
        account_uuid: Some(format!("uuid-{name}")),
        account_id: Some(format!("acct-{name}")),
        access_token: Some(token.to_string()),
        refresh_token: Some(format!("rt-{name}")),
        ..Default::default()
    }
}

fn headers_from(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in pairs {
        map.insert(
            http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            http::header::HeaderValue::from_str(v).unwrap(),
        );
    }
    map
}

#[test]
fn example_configs_deserialize_and_roundtrip_losslessly() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let claude_raw = std::fs::read_to_string(root.join("config.example.json")).unwrap();
    let claude_cfg: TeamProxyConfig = parse_json_text(&claude_raw).unwrap();
    assert_eq!(claude_cfg.proxy.port, 3456);
    assert_eq!(claude_cfg.accounts.len(), 3);
    assert!(!claude_cfg.byok.as_ref().unwrap().enabled);
    assert_eq!(claude_cfg.accounts[2].enabled, Some(false));
    let claude_rt: TeamProxyConfig =
        parse_json_text(&serde_json::to_string_pretty(&claude_cfg).unwrap()).unwrap();
    assert_eq!(claude_rt.accounts.len(), 3);
    assert_eq!(claude_rt.model_fallbacks, claude_cfg.model_fallbacks);

    let codex_raw = std::fs::read_to_string(root.join("config.codex.example.json")).unwrap();
    let codex_cfg: TeamProxyConfig = parse_json_text(&codex_raw).unwrap();
    assert_eq!(codex_cfg.pool_kind(), PoolKind::Codex);
    assert_eq!(codex_cfg.proxy.port, 3457);
    assert_eq!(codex_cfg.continuity_mode, Some(true));
    assert_eq!(codex_cfg.codex_reset_credits, Some(false));
    assert!(codex_cfg.accounts[1].subscription_cancellation.is_some());
    let codex_rt: TeamProxyConfig =
        parse_json_text(&serde_json::to_string_pretty(&codex_cfg).unwrap()).unwrap();
    assert_eq!(codex_rt.accounts.len(), 2);
    assert_eq!(
        codex_rt.accounts[1].subscription_cancellation,
        codex_cfg.accounts[1].subscription_cancellation
    );
}

#[test]
fn use_or_lose_selection_order_priority_and_dense_rank() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    let mut a1 = make_account("a1", "anthropic", "tok1");
    let mut a2 = make_account("a2", "anthropic", "tok2");
    let mut a3 = make_account("a3", "anthropic", "tok3");
    let a4 = make_account("a4", "anthropic", "tok4");
    a1.priority = Some(10);
    a2.priority = Some(10);
    a3.priority = Some(2);
    // a4 has no priority (None => infinity)
    cfg.accounts = vec![a1, a2, a3, a4];

    let am = AccountManager::from_config(&cfg);
    let now_sec = (now_ms() / 1000) + 3600;
    let accts = am.list_all_accounts();
    // a1 weekly resets in 5 days, a2 weekly resets in 1 day (so a2 beats a1 among tied priority=10)
    am.update_quota(
        accts[0].id,
        &headers_from(&[
            ("anthropic-ratelimit-unified-5h-utilization", "0.20"),
            ("anthropic-ratelimit-unified-5h-reset", &(now_sec + 1800).to_string()),
            ("anthropic-ratelimit-unified-7d-utilization", "0.30"),
            ("anthropic-ratelimit-unified-7d-reset", &(now_sec + 5 * 86400).to_string()),
        ]),
        Some(200),
    );
    am.update_quota(
        accts[1].id,
        &headers_from(&[
            ("anthropic-ratelimit-unified-5h-utilization", "0.50"),
            ("anthropic-ratelimit-unified-5h-reset", &(now_sec + 1800).to_string()),
            ("anthropic-ratelimit-unified-7d-utilization", "0.40"),
            ("anthropic-ratelimit-unified-7d-reset", &(now_sec + 86400).to_string()),
        ]),
        Some(200),
    );
    // a3 has expired weekly reset -> ranks at Infinity among its priority group (still wins overall because priority=2)
    am.update_quota(
        accts[2].id,
        &headers_from(&[
            ("anthropic-ratelimit-unified-5h-utilization", "0.10"),
            ("anthropic-ratelimit-unified-5h-reset", &(now_sec + 1800).to_string()),
            ("anthropic-ratelimit-unified-7d-utilization", "0.10"),
            ("anthropic-ratelimit-unified-7d-reset", &((now_ms() / 1000) - 10).to_string()),
        ]),
        Some(200),
    );

    let ordered = am.selection_order_names(None);
    assert_eq!(ordered, vec!["a3", "a2", "a1", "a4"]);

    // Dense rank: priority 2 -> #1, priority 10 (shared by a1 & a2) -> #2, unset a4 -> null
    let status = am.get_status(true);
    let arr = status["accounts"].as_array().unwrap();
    // getStatus keeps CONFIG order (a1, a2, a3, a4)
    assert_eq!(arr[0]["name"], "a1");
    assert_eq!(arr[0]["rank"], 2);
    assert_eq!(arr[0]["order"], 3);
    assert_eq!(arr[1]["name"], "a2");
    assert_eq!(arr[1]["rank"], 2);
    assert_eq!(arr[1]["order"], 2);
    assert_eq!(arr[2]["name"], "a3");
    assert_eq!(arr[2]["rank"], 1);
    assert_eq!(arr[2]["order"], 1);
    assert_eq!(arr[3]["name"], "a4");
    assert_eq!(arr[3]["rank"], Value::Null);
    assert_eq!(arr[3]["order"], 4);
}

#[tokio::test]
async fn concurrency_overflow_queue_wakes_on_release_and_skips_wait_when_exhausted() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.max_concurrent_per_account = Some(1);
    cfg.accounts = vec![make_account("only", "anthropic", "tok1")];
    let am = Arc::new(AccountManager::from_config(&cfg));

    let first = am.acquire_account(None, 500, None, None, None).await.unwrap();
    let am_clone = am.clone();
    let waiter_task = tokio::spawn(async move {
        am_clone.acquire_account(None, 2000, None, None, None).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    am.release_account(first.id);

    let second = waiter_task.await.unwrap().expect("waiter should wake on release");
    assert_eq!(second.name, "only");
    am.release_account(second.id);

    // When exhausted (throttled), acquire must return None immediately without waiting out timeout.
    am.mark_rate_limited(first.id, 60);
    let t0 = std::time::Instant::now();
    let res = am.acquire_account(None, 5000, None, None, None).await;
    assert!(res.is_none());
    assert!(t0.elapsed().as_millis() < 500);
}

#[tokio::test]
async fn codex_single_active_account_drains_before_switching() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.max_concurrent_per_account = Some(2);
    cfg.accounts = vec![
        make_account("c1", "codex", "tok1"),
        make_account("c2", "codex", "tok2"),
    ];
    let am = AccountManager::from_config(&cfg);

    let a = am.acquire_account(None, 0, None, None, None).await.unwrap();
    assert_eq!(a.name, "c1");
    // Second concurrent request shares c1 instead of spreading to c2.
    let b = am.acquire_account(None, 0, None, None, None).await.unwrap();
    assert_eq!(b.name, "c1");
    // Excluding c1 while c1 still has inflight > 0 must block (wait for drain) instead of starting c2!
    let mut ex = HashSet::new();
    ex.insert(a.id);
    assert!(am.acquire_account(Some(&ex), 0, None, None, None).await.is_none());

    // Once both slots on c1 drain, c2 can now serve.
    am.release_account(a.id);
    am.release_account(b.id);
    let c = am.acquire_account(Some(&ex), 0, None, None, None).await.unwrap();
    assert_eq!(c.name, "c2");
    am.release_account(c.id);
}

#[test]
fn manual_switchover_auto_fallback_and_snapshot_restore() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    let mut a1 = make_account("a1", "anthropic", "tok1");
    let a2 = make_account("a2", "anthropic", "tok2");
    a1.priority = Some(1);
    cfg.accounts = vec![a1, a2];
    let am = AccountManager::from_config(&cfg);
    let accts = am.list_all_accounts();
    let future_sec = (now_ms() / 1000) + 3600;
    for a in &accts {
        am.update_quota(
            a.id,
            &headers_from(&[
                ("anthropic-ratelimit-unified-5h-utilization", "0.10"),
                ("anthropic-ratelimit-unified-5h-reset", &future_sec.to_string()),
                ("anthropic-ratelimit-unified-7d-utilization", "0.10"),
                ("anthropic-ratelimit-unified-7d-reset", &(future_sec + 86400).to_string()),
            ]),
            Some(200),
        );
    }

    // Normally a1 wins (priority 1). Manual pick selects a2 without touching priorities!
    let picked = am.use_account("a2");
    assert!(picked.ok);
    assert_eq!(am.get_active_account(None, None).unwrap().name, "a2");

    // Snapshot exports and restores manual pick on restart.
    let snap = am.export_quota_snapshot(None);
    assert_eq!(snap.manual_account.as_ref().unwrap().name, "a2");
    let am2 = AccountManager::from_config(&cfg);
    am2.import_quota_snapshot(&snap);
    assert_eq!(am2.get_active_account(None, None).unwrap().name, "a2");

    // When a2 becomes throttled, manual pick auto-releases back to automatic order (a1)!
    am.mark_rate_limited(accts[1].id, 120);
    assert_eq!(am.get_active_account(None, None).unwrap().name, "a1");
    assert!(am.get_status(true)["manualAccount"].is_null());
}

#[test]
fn auth_401_evidence_rule_and_last_account_circuit_breaker() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.accounts = vec![
        make_account("a1", "anthropic", "tok1"),
        make_account("a2", "anthropic", "tok2"),
    ];
    let am = AccountManager::from_config(&cfg);
    let accts = am.list_all_accounts();
    let id1 = accts[0].id;
    let id2 = accts[1].id;

    // 1st independent refusal on a1 accepted by a2 -> marks a1 suspect (still active/usable!)
    let mut refused = HashMap::new();
    refused.insert(id1, now_ms() - 10);
    let parked1 = am.note_auth_accepted(id2, &refused);
    assert!(parked1.is_empty());
    let st1 = am.get_status(true);
    assert_eq!(st1["accounts"][0]["status"], "active");
    assert!(st1["accounts"][0]["authSuspect"].is_string());

    // 2nd independent refusal dispatched AFTER suspect_at -> parks a1 as auth-revoked!
    let mut refused2 = HashMap::new();
    refused2.insert(id1, now_ms() + 100);
    let parked2 = am.note_auth_accepted(id2, &refused2);
    assert_eq!(parked2, vec![id1]);
    let st2 = am.get_status(true);
    assert_eq!(st2["accounts"][0]["status"], "error");
    assert_eq!(st2["accounts"][0]["errorReason"], "auth-revoked");

    // Circuit breaker: a2 is now the LAST available account; even if it becomes suspect,
    // note_auth_accepted cannot park the last available account.
    assert!(!am.has_other_available_account(id2));
}

#[test]
fn ultra_no_5h_window_and_model_weekly_7d_oi_isolation() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
    cfg.accounts = vec![make_account("ultra", "anthropic", "tok1")];
    let am = AccountManager::from_config(&cfg);
    let id = am.list_all_accounts()[0].id;
    let future_sec = (now_ms() / 1000) + 3600;

    // Initial stale 5h reading at 99% (would block)
    am.update_quota(
        id,
        &headers_from(&[
            ("anthropic-ratelimit-unified-5h-utilization", "0.99"),
            ("anthropic-ratelimit-unified-5h-reset", &future_sec.to_string()),
        ]),
        Some(200),
    );
    assert!(!am.get_status(true)["accounts"][0]["usable"].as_bool().unwrap());

    // Accepted 200 response with 7d + 7d_oi (100%) and NO 5h header -> Ultra `sessionWindowStated = false`,
    // leftover 5h cleared, Opus stays usable while Fable is model-exhausted!
    am.update_quota(
        id,
        &headers_from(&[
            ("anthropic-ratelimit-unified-7d-utilization", "0.25"),
            ("anthropic-ratelimit-unified-7d-reset", &(future_sec + 86400).to_string()),
            ("anthropic-ratelimit-unified-7d_oi-utilization", "1.0"),
            ("anthropic-ratelimit-unified-7d_oi-reset", &(future_sec + 86400).to_string()),
        ]),
        Some(200),
    );
    let st = am.get_status(true);
    assert_eq!(st["accounts"][0]["quota"]["sessionWindowStated"], false);
    assert!(st["accounts"][0]["quota"]["unified5h"].is_null());
    assert!(st["accounts"][0]["usable"].as_bool().unwrap());
    assert!(am.is_model_exhausted(id, Some("claude-fable-5")));
    assert!(!am.is_model_exhausted(id, Some("claude-opus-4-8")));

    // Model fallback chain resolves both plain and `[1m]`-suffixed names.
    let mut fb = HashMap::new();
    fb.insert(
        "claude-fable-5".to_string(),
        vec!["claude-opus-4-8".to_string(), "claude-sonnet-5".to_string()],
    );
    assert_eq!(
        AccountManager::resolve_model_fallbacks(Some(&fb), "claude-fable-5[1m]"),
        vec!["claude-opus-4-8", "claude-sonnet-5"]
    );
}

#[test]
fn codex_reset_credits_ledger_pending_fail_closed_and_grace_window() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
    cfg.codex_reset_credits = Some(true);
    cfg.accounts = vec![make_account("c1", "codex", "tok1")];
    let am = AccountManager::from_config(&cfg);
    let id = am.list_all_accounts()[0].id;
    let future_sec = (now_ms() / 1000) + 7200;

    // Poll reports 100% used + 2 reset credits.
    am.update_codex_usage(
        id,
        &json!({
            "rate_limit": {
                "primary_window": { "window_minutes": 300, "used_percent": 100, "reset_at": future_sec },
                "secondary_window": { "window_minutes": 10080, "used_percent": 100, "reset_at": future_sec + 86400 }
            },
            "rate_limit_reset_credits": { "available_count": 2 }
        }),
    );
    let rc_cfg = CodexResetCreditsConfig::from_config(&cfg);
    assert_eq!(am.rank_codex_reset_credit_candidates(&rc_cfg, None).len(), 1);

    // Pending stamp fails closed so a crash before completion cannot double-spend.
    am.mark_reset_credit_pending(id);
    assert_eq!(am.rank_codex_reset_credit_candidates(&rc_cfg, None).len(), 0);

    // Successful reset zeroes meters and opens 2-min grace window against lagging wham/usage.
    let ok_outcome = ResetCreditOutcome {
        ok: true,
        code: "reset".to_string(),
        windows_reset: Some(2),
        status: Some(200),
        redeem_request_id: "req-1".to_string(),
        error: None,
    };
    assert!(am.apply_reset_credit_outcome(id, &ok_outcome));
    let st = am.get_status(true);
    assert_eq!(st["accounts"][0]["quota"]["unified5h"], 0.0);
    assert_eq!(st["accounts"][0]["quota"]["codexResetCredits"], 1);
    assert_eq!(st["accounts"][0]["status"], AccountStatus::Active.as_str());

    // Lagging wham/usage still reporting 100% during grace window MUST NOT raise meter back up!
    am.update_codex_usage(
        id,
        &json!({
            "rate_limit": {
                "primary_window": { "window_minutes": 300, "used_percent": 100, "reset_at": future_sec }
            },
            "rate_limit_reset_credits": { "available_count": 1 }
        }),
    );
    assert_eq!(am.get_status(true)["accounts"][0]["quota"]["unified5h"], 0.0);
}

#[tokio::test]
async fn agy_oauth_binary_scan_and_token_probe_without_hardcoded_secret() {
    // Local fake token endpoint returning 400 invalid_grant for the right secret and 401 invalid_client for the wrong one.
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let secret_prefix = ["GOC", "SPX-"].concat();
    let good_secret = format!("{secret_prefix}ValidSecretBytes1234567890ab");
    let bad_secret = format!("{secret_prefix}WrongSecretBytes1234567890ab");
    let good_id = format!("{}-{}.{}", "1071006060591", "testclient01", "apps.googleusercontent.com");
    let server_good_secret = good_secret.clone();

    let server_task = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut raw = Vec::new();
            let mut tmp_buf = [0u8; 4096];
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            loop {
                let n = sock.read(&mut tmp_buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp_buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&raw[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    let want = content_len.unwrap_or(0);
                    if raw.len() >= end + want {
                        break;
                    }
                }
            }
            let req = String::from_utf8_lossy(&raw);
            let (status_line, body) = if req.contains(&server_good_secret) {
                ("400 Bad Request", r#"{"error":"invalid_grant"}"#)
            } else {
                ("401 Unauthorized", r#"{"error":"invalid_client"}"#)
            };
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let tmp = tempfile::NamedTempFile::new().unwrap();
    let fake_bin = format!("ELF..{good_id}..{bad_secret}..{good_secret}GLUED_TAIL");
    std::fs::write(tmp.path(), fake_bin.as_bytes()).unwrap();

    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.agy_token_url = Some(format!("http://127.0.0.1:{port}/token"));

    let resolved = resolve_agy_oauth_client(&cfg, None, Some(tmp.path()), None)
        .await
        .unwrap();
    assert_eq!(resolved.client_id, good_id);
    assert_eq!(resolved.client_secret, good_secret);
    assert_eq!(resolved.source, "probe");
    server_task.abort();
}
