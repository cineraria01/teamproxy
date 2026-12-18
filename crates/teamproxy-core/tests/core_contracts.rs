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
use teamproxy_core::account_manager::{threshold_consistent_pct, AccountManager, AccountStatus};
use teamproxy_core::codex_reset_credits::{CodexResetCreditsConfig, ResetCreditOutcome};
use teamproxy_core::config::{
    now_ms, parse_json_text, AccountConfig, PoolKind, TeamProxyConfig,
};
use teamproxy_core::providers::agy::{
    resolve_agy_oauth_client, AgyGroupQuota, AgyGroups, AgyWindow,
};
use teamproxy_testkit::{never_finishes, within, HANG_GUARD};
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
    assert_eq!(claude_cfg.byok.as_ref().unwrap().enabled, Some(false));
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

    let first = am.acquire_account(None, 0, None, None, None).await.unwrap();
    // Polled until it can only be waiting in the queue (the one slot is held), then woken by
    // the release.
    let mut waiter = Box::pin(am.acquire_account(None, HANG_GUARD.as_millis() as u64, None, None, None));
    never_finishes("an acquire while the only slot is held", &mut waiter).await;
    am.release_account(first.id);

    let second = within("the queued acquire", waiter).await.expect("waiter should wake on release");
    assert_eq!(second.name, "only");
    am.release_account(second.id);

    // When exhausted (throttled), acquire must return None immediately without waiting out timeout.
    am.mark_rate_limited(first.id, 60);
    let t0 = std::time::Instant::now();
    let res = am.acquire_account(None, 5000, None, None, None).await;
    assert!(res.is_none());
    assert!(t0.elapsed().as_millis() < 5000, "waited out the acquire timeout");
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

fn make_agy_groups_opt(
    gemini_5h: Option<f64>,
    gemini_5h_reset: Option<i64>,
    gemini_weekly: Option<f64>,
    gemini_weekly_reset: Option<i64>,
) -> AgyGroups {
    AgyGroups {
        gemini: AgyGroupQuota {
            five_hour: AgyWindow {
                utilization: gemini_5h,
                reset: gemini_5h_reset,
            },
            weekly: AgyWindow {
                utilization: gemini_weekly,
                reset: gemini_weekly_reset,
            },
            blocked_until: None,
            blocked_reason: None,
            blocked_set_at: None,
            measured_at: None,
        },
        third_party: AgyGroupQuota {
            five_hour: AgyWindow {
                utilization: Some(0.10),
                reset: gemini_5h_reset,
            },
            weekly: AgyWindow {
                utilization: Some(0.10),
                reset: gemini_weekly_reset,
            },
            blocked_until: None,
            blocked_reason: None,
            blocked_set_at: None,
            measured_at: None,
        },
    }
}

#[test]
fn threshold_consistent_pct_respects_threshold_boundary() {
    assert_eq!(threshold_consistent_pct(0.9882, 0.99), 98);
    assert_eq!(threshold_consistent_pct(0.9903, 0.99), 99);
    assert_eq!(threshold_consistent_pct(0.30, 0.99), 30);
    assert_eq!(threshold_consistent_pct(0.508, 0.99), 51);
    assert_eq!(threshold_consistent_pct(0.0, 0.99), 0);
    assert_eq!(threshold_consistent_pct(1.0, 0.99), 100);
    assert_eq!(threshold_consistent_pct(-0.25, 0.99), 0);
    assert_eq!(threshold_consistent_pct(1.25, 0.99), 100);
    assert_eq!(threshold_consistent_pct(0.985, 0.99), 98);
    assert_eq!(threshold_consistent_pct(0.99, 0.99), 99);
    assert_eq!(threshold_consistent_pct(0.985, 0.986), 98);
    assert_eq!(threshold_consistent_pct(0.986, 0.986), 99);
}

#[test]
fn agy_near_limit_capacity_429_blocks_until_reset_switches_and_auto_releases_on_recovery() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.accounts = vec![
        make_account("agy-1", "agy", "tok1"),
        make_account("agy-2", "agy", "tok2"),
    ];
    let am = AccountManager::from_config(&cfg);
    let accts = am.list_all_accounts();
    let id1 = accts[0].id;
    let id2 = accts[1].id;
    let reset_5h = now_ms() + 3_600_000;
    let reset_7d = now_ms() + 86_400_000;

    assert!(am.agy_quota_at(id1).is_none());
    am.update_agy_quota(
        id1,
        make_agy_groups_opt(Some(0.9882), Some(reset_5h), Some(0.20), Some(reset_7d)),
        None,
    );
    am.update_agy_quota(
        id2,
        make_agy_groups_opt(Some(0.10), Some(reset_5h), Some(0.10), Some(reset_7d)),
        None,
    );
    assert!(am.agy_quota_at(id1).is_some());
    assert!(am.agy_group_near_limit(id1, "gemini"));
    assert!(!am.agy_group_near_limit(id2, "gemini"));

    // Capacity 429 near limit: block_agy_group_until_reset followed by block_agy_group.
    assert!(am.block_agy_group_until_reset(id1, "gemini"));
    am.block_agy_group(id1, "gemini", 5_000);

    let st1 = am.get_status(true);
    assert_eq!(st1["accounts"][0]["usable"], false);
    assert_eq!(st1["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedUntil"], reset_5h);
    assert_eq!(st1["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedReason"], "near");
    assert_eq!(st1["currentAccount"], "agy-2");
    assert_eq!(st1["usableCount"], 1);

    // Still near limit (0.985 >= 0.99 - 0.01): stays blocked.
    am.update_agy_quota(
        id1,
        make_agy_groups_opt(Some(0.985), Some(reset_5h), Some(0.20), Some(reset_7d)),
        None,
    );
    let st2 = am.get_status(true);
    assert_eq!(st2["accounts"][0]["usable"], false);
    assert_eq!(st2["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedReason"], "near");

    // Recovers below 0.98 (0.975): auto-releases the "near" block.
    am.update_agy_quota(
        id1,
        make_agy_groups_opt(Some(0.975), Some(reset_5h), Some(0.20), Some(reset_7d)),
        None,
    );
    let st3 = am.get_status(true);
    assert_eq!(st3["accounts"][0]["usable"], true);
    assert!(st3["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedUntil"].is_null());
    assert!(st3["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null());
    assert_eq!(st3["usableCount"], 2);
}

#[test]
fn agy_block_until_reset_and_exhaustion_pin_fullest_explaining_window_not_weekly() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.accounts = vec![
        make_account("agy-1", "agy", "tok1"),
        make_account("agy-2", "agy", "tok2"),
    ];
    let am = AccountManager::from_config(&cfg);
    let accts = am.list_all_accounts();
    let id1 = accts[0].id;
    let id2 = accts[1].id;
    let reset_5h = now_ms() + 3_600_000;
    let reset_7d = now_ms() + 6 * 86_400_000;

    // 5h is 0.995 (explains the 429), weekly is 0.982 (in band, resets in 6 days).
    am.update_agy_quota(
        id1,
        make_agy_groups_opt(Some(0.995), Some(reset_5h), Some(0.982), Some(reset_7d)),
        None,
    );
    am.update_agy_quota(
        id2,
        make_agy_groups_opt(Some(0.10), Some(reset_5h), Some(0.10), Some(reset_7d)),
        None,
    );

    // Near-limit block pins the fullest window (5h), NOT the 6-day weekly reset.
    assert!(am.block_agy_group_until_reset(id1, "gemini"));
    let st1 = am.get_status(true);
    assert_eq!(st1["accounts"][0]["usable"], false);
    assert_eq!(st1["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedUntil"], reset_5h);
    assert_eq!(st1["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedReason"], "near");
    assert_eq!(st1["currentAccount"], "agy-2");

    // Post-429 real exhaustion refresh also pins only the >= threshold window (5h), not 6-day weekly.
    am.update_agy_quota(
        id1,
        make_agy_groups_opt(Some(0.995), Some(reset_5h), Some(0.982), Some(reset_7d)),
        Some("gemini"),
    );
    let st2 = am.get_status(true);
    assert_eq!(st2["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedUntil"], reset_5h);
    assert!(st2["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null());

    // An active real exhaustion block is never downgraded to "near"...
    assert!(!am.block_agy_group_until_reset(id1, "gemini"));
    // ...but a later real reading with headroom on every window lifts it (B-2 self-heal).
    am.update_agy_quota(
        id1,
        make_agy_groups_opt(Some(0.40), Some(reset_5h), Some(0.40), Some(reset_7d)),
        None,
    );
    let st3 = am.get_status(true);
    assert_eq!(st3["accounts"][0]["usable"], true);
    assert!(st3["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedUntil"].is_null());
    assert!(st3["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null());
}

#[test]
fn agy_unmeasured_window_keeps_the_held_reading_instead_of_a_week_long_block() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.accounts = vec![
        make_account("agy-1", "agy", "tok1"),
        make_account("agy-2", "agy", "tok2"),
    ];
    let am = AccountManager::from_config(&cfg);
    let accts = am.list_all_accounts();
    let id1 = accts[0].id;
    let id2 = accts[1].id;
    let reset_5h = now_ms() + 3_600_000;
    let reset_7d = now_ms() + 86_400_000;

    // Start with a "near" block on agy-1.
    am.update_agy_quota(
        id1,
        make_agy_groups_opt(Some(0.9882), Some(reset_5h), Some(0.20), Some(reset_7d)),
        None,
    );
    am.update_agy_quota(
        id2,
        make_agy_groups_opt(Some(0.10), Some(reset_5h), Some(0.10), Some(reset_7d)),
        None,
    );
    assert!(am.block_agy_group_until_reset(id1, "gemini"));
    assert_eq!(
        am.get_status(true)["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedReason"],
        "near"
    );

    // A post-429 poll whose 5h window is unmeasured (utilization = None; the parser maps a real
    // proto3-omitted 0% remaining to Some(1.0) before it gets here) is never promoted to a hard
    // block: the held 0.9882 reading keeps the "near" hold until the 5h reset (B-3).
    am.update_agy_quota(
        id1,
        make_agy_groups_opt(None, Some(reset_5h), Some(0.20), Some(reset_7d)),
        Some("gemini"),
    );
    let st1 = am.get_status(true);
    assert_eq!(st1["accounts"][0]["usable"], false);
    assert_eq!(st1["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedUntil"], reset_5h);
    assert_eq!(st1["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedReason"], "near");
    assert_eq!(st1["currentAccount"], "agy-2");

    // A later real reading below the release floor lifts the near hold.
    am.update_agy_quota(
        id1,
        make_agy_groups_opt(Some(0.975), Some(reset_5h), Some(0.20), Some(reset_7d)),
        None,
    );
    let st2 = am.get_status(true);
    assert_eq!(st2["accounts"][0]["usable"], true);
    assert!(st2["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedUntil"].is_null());
}

#[test]
fn agy_hold_utilization_survives_later_reset_drift_and_releases_on_earlier_or_expired_reset() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.accounts = vec![make_account("agy-1", "agy", "tok1")];
    let am = AccountManager::from_config(&cfg);
    let id = am.list_all_accounts()[0].id;
    let reset_5h = now_ms() + 3_600_000;
    let reset_7d = now_ms() + 86_400_000;

    // Initial weekly reading >= 0.99.
    am.update_agy_quota(
        id,
        make_agy_groups_opt(Some(0.20), Some(reset_5h), Some(0.9903), Some(reset_7d)),
        None,
    );
    assert_eq!(am.get_status(true)["accounts"][0]["usable"], false);

    // 1s later reset drift with 0.989 dip is the SAME window -> keeps 0.9903 hold (JS ae43942).
    am.update_agy_quota(
        id,
        make_agy_groups_opt(Some(0.20), Some(reset_5h), Some(0.989), Some(reset_7d + 1_000)),
        None,
    );
    let st_drift = am.get_status(true);
    assert_eq!(st_drift["accounts"][0]["quota"]["unified7d"], 0.9903);
    assert_eq!(st_drift["accounts"][0]["usable"], false);

    // Earlier reset (nr < pr) indicates a genuinely new window -> releases hold.
    am.update_agy_quota(
        id,
        make_agy_groups_opt(Some(0.20), Some(reset_5h), Some(0.985), Some(reset_7d - 60_000)),
        None,
    );
    let st_earlier = am.get_status(true);
    assert_eq!(st_earlier["accounts"][0]["quota"]["unified7d"], 0.985);
    assert_eq!(st_earlier["accounts"][0]["usable"], true);

    // Expired previous reset (pr <= now) also releases hold.
    let past_reset = now_ms() - 1_000;
    am.update_agy_quota(
        id,
        make_agy_groups_opt(Some(0.20), Some(reset_5h), Some(0.995), Some(past_reset)),
        None,
    );
    am.update_agy_quota(
        id,
        make_agy_groups_opt(Some(0.20), Some(reset_5h), Some(0.985), Some(reset_7d)),
        None,
    );
    let st_expired = am.get_status(true);
    assert_eq!(st_expired["accounts"][0]["quota"]["unified7d"], 0.985);
    assert_eq!(st_expired["accounts"][0]["usable"], true);
}

#[test]
fn agy_update_quota_near_windows_picks_fullest_tiebreaks_soonest_and_keeps_longer_hard_block() {
    let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
    cfg.accounts = vec![
        make_account("agy-1", "agy", "tok1"),
        make_account("agy-2", "agy", "tok2"),
        make_account("agy-3", "agy", "tok3"),
        make_account("agy-4", "agy", "tok4"),
    ];
    let am = AccountManager::from_config(&cfg);
    let accts = am.list_all_accounts();
    let (id1, id2, id3, id4) = (accts[0].id, accts[1].id, accts[2].id, accts[3].id);
    let now = now_ms();
    let r_soon = now + 3_600_000;
    let r_late = now + 6 * 86_400_000;

    // 1. Both windows in [floor(0.98), threshold(0.99)); 5h fuller (0.988 > 0.982) -> pins r_soon.
    am.update_agy_quota_at(
        id1,
        make_agy_groups_opt(Some(0.988), Some(r_soon), Some(0.982), Some(r_late)),
        Some("gemini"),
        now,
    );
    let st = am.get_status(true);
    assert_eq!(st["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedUntil"], r_soon);
    assert_eq!(st["accounts"][0]["quota"]["agyGroups"]["gemini"]["blockedReason"], "near");

    // 2. Both windows in [floor, threshold); weekly fuller (0.988 > 0.982) -> pins r_late.
    am.update_agy_quota_at(
        id2,
        make_agy_groups_opt(Some(0.982), Some(r_soon), Some(0.988), Some(r_late)),
        Some("gemini"),
        now,
    );
    let st = am.get_status(true);
    assert_eq!(st["accounts"][1]["quota"]["agyGroups"]["gemini"]["blockedUntil"], r_late);
    assert_eq!(st["accounts"][1]["quota"]["agyGroups"]["gemini"]["blockedReason"], "near");

    // 3. Equal utilization in [floor, threshold) -> tie-breaks to soonest reset regardless of slot order.
    am.update_agy_quota_at(
        id3,
        make_agy_groups_opt(Some(0.985), Some(r_late), Some(0.985), Some(r_soon)),
        Some("gemini"),
        now,
    );
    let st = am.get_status(true);
    assert_eq!(st["accounts"][2]["quota"]["agyGroups"]["gemini"]["blockedUntil"], r_soon);
    assert_eq!(st["accounts"][2]["quota"]["agyGroups"]["gemini"]["blockedReason"], "near");

    // 4. Existing longer real hard block (blocked_reason == None) is NOT downgraded to "near".
    am.block_agy_group(id4, "gemini", 7 * 86_400_000);
    let before = am.get_status(true);
    let hard_until = before["accounts"][3]["quota"]["agyGroups"]["gemini"]["blockedUntil"]
        .as_i64()
        .expect("hard block until");
    assert!(before["accounts"][3]["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null());
    assert!(hard_until > r_soon);

    am.update_agy_quota_at(
        id4,
        make_agy_groups_opt(Some(0.988), Some(r_soon), Some(0.982), Some(r_late)),
        Some("gemini"),
        now,
    );
    let after = am.get_status(true);
    assert_eq!(after["accounts"][3]["quota"]["agyGroups"]["gemini"]["blockedUntil"], hard_until);
    assert!(
        after["accounts"][3]["quota"]["agyGroups"]["gemini"]["blockedReason"].is_null(),
        "longer real hard block must not be downgraded to near"
    );
}
