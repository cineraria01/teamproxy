//! Codex rate-limit reset credits ("Full reset" grants) — endpoint resolution,
//! eligibility guards, durable ledger transitions, and redemption API call.

use crate::config::{PoolKind, TeamProxyConfig};
use crate::tls::build_http_client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use url::Url;
use uuid::Uuid;

pub const DEFAULT_CODEX_RESET_CREDITS_COOLDOWN_MS: u64 = 30 * 60 * 1000;
pub const DEFAULT_CODEX_RESET_CREDITS_TIMEOUT_MS: u64 = 10_000;
pub const CODEX_RESET_CREDIT_GRACE_MS: i64 = 120_000;
pub const CODEX_RESET_CREDIT_PENDING_TTL_MS: i64 = 15 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexResetCreditsConfig {
    pub enabled: bool,
    pub policy: String, // "fleet" | "account"
    pub cooldown_ms: u64,
    pub reserve: usize,
    pub timeout_ms: u64,
}

impl CodexResetCreditsConfig {
    pub fn from_config(config: &TeamProxyConfig) -> Self {
        let is_codex = config.pool_kind() == PoolKind::Codex;
        Self {
            enabled: is_codex && config.codex_reset_credits == Some(true),
            policy: if config.codex_reset_credits_policy.as_deref() == Some("account") {
                "account".to_string()
            } else {
                "fleet".to_string()
            },
            cooldown_ms: config
                .codex_reset_credits_cooldown_ms
                .unwrap_or(DEFAULT_CODEX_RESET_CREDITS_COOLDOWN_MS),
            reserve: config.codex_reset_credits_reserve.unwrap_or(0),
            timeout_ms: config
                .codex_reset_credits_timeout_ms
                .filter(|&v| v > 0)
                .unwrap_or(DEFAULT_CODEX_RESET_CREDITS_TIMEOUT_MS),
        }
    }
}

/// `<upstream minus trailing /codex>/wham/rate-limit-reset-credits[/consume]`.
pub fn codex_reset_credits_endpoint(upstream: &str, consume: bool) -> Option<String> {
    let mut url = Url::parse(upstream).ok()?;
    let base = url
        .path()
        .trim_end_matches('/')
        .strip_suffix("/codex")
        .unwrap_or_else(|| url.path().trim_end_matches('/'))
        .trim_end_matches('/');
    let suffix = if consume { "/consume" } else { "" };
    url.set_path(&format!("{base}/wham/rate-limit-reset-credits{suffix}"));
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

pub fn parse_codex_reset_credits_available(payload: &Value) -> Option<i64> {
    let v = payload
        .get("rate_limit_reset_credits")?
        .get("available_count")?
        .as_i64()?;
    (v >= 0).then_some(v)
}

pub fn within_codex_reset_credit_grace(reset_at: Option<i64>, now_ms: i64) -> bool {
    let Some(r) = reset_at else {
        return false;
    };
    r <= now_ms && now_ms - r < CODEX_RESET_CREDIT_GRACE_MS
}

pub fn is_codex_reset_credit_pending(
    last_outcome: Option<&str>,
    last_at: Option<i64>,
    credits_at: Option<i64>,
    now_ms: i64,
) -> bool {
    if last_outcome != Some("pending") {
        return false;
    }
    let stamped_at = last_at.unwrap_or(0);
    let polled_at = credits_at.unwrap_or(0);
    if polled_at > stamped_at {
        return false;
    }
    now_ms - stamped_at < CODEX_RESET_CREDIT_PENDING_TTL_MS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetCreditOutcome {
    pub ok: bool,
    pub code: String,
    pub windows_reset: Option<i64>,
    pub status: Option<u16>,
    pub redeem_request_id: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetCreditOutcomeKind {
    Reset,
    SpentNoReset,
    Indeterminate,
    NoSpend,
}

pub fn classify_reset_credit_outcome(outcome: &ResetCreditOutcome) -> ResetCreditOutcomeKind {
    match outcome.code.as_str() {
        "reset" => {
            if outcome.windows_reset == Some(0) {
                ResetCreditOutcomeKind::SpentNoReset
            } else {
                ResetCreditOutcomeKind::Reset
            }
        }
        "nothing_to_reset" | "no_credit" | "already_redeemed" | "token_refresh_failed" | "skipped" => {
            ResetCreditOutcomeKind::NoSpend
        }
        code if code.starts_with("http_4") && code.len() == 8 => ResetCreditOutcomeKind::NoSpend,
        _ => ResetCreditOutcomeKind::Indeterminate,
    }
}

/// Execute `POST /wham/rate-limit-reset-credits/consume` for one Codex account.
pub async fn consume_codex_reset_credit(
    access_token: &str,
    account_id: Option<&str>,
    upstream: &str,
    timeout_ms: u64,
    credit_id: Option<&str>,
) -> ResetCreditOutcome {
    let redeem_request_id = Uuid::new_v4().to_string();
    let Some(endpoint) = codex_reset_credits_endpoint(upstream, true) else {
        return ResetCreditOutcome {
            ok: false,
            code: "error".to_string(),
            windows_reset: None,
            status: None,
            redeem_request_id,
            error: Some("invalid upstream URL".to_string()),
        };
    };
    let client = match build_http_client(Some(Duration::from_millis(timeout_ms)), false) {
        Ok(c) => c,
        Err(err) => {
            return ResetCreditOutcome {
                ok: false,
                code: "error".to_string(),
                windows_reset: None,
                status: None,
                redeem_request_id,
                error: Some(err.to_string()),
            };
        }
    };
    let body = match credit_id {
        Some(cid) => json!({ "redeem_request_id": redeem_request_id, "credit_id": cid }),
        None => json!({ "redeem_request_id": redeem_request_id }),
    };
    let mut req = client
        .post(&endpoint)
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {access_token}"))
        .json(&body);
    if let Some(aid) = account_id {
        req = req.header("chatgpt-account-id", aid);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            let code = if err.is_timeout() { "timeout" } else { "error" };
            return ResetCreditOutcome {
                ok: false,
                code: code.to_string(),
                windows_reset: None,
                status: None,
                redeem_request_id,
                error: Some(err.to_string()),
            };
        }
    };
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return ResetCreditOutcome {
            ok: false,
            code: format!("http_{status}"),
            windows_reset: None,
            status: Some(status),
            redeem_request_id,
            error: Some(text.chars().take(200).collect()),
        };
    }
    let payload: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(err) => {
            return ResetCreditOutcome {
                ok: false,
                code: "invalid_response".to_string(),
                windows_reset: None,
                status: Some(status),
                redeem_request_id,
                error: Some(format!("unparseable body: {err}")),
            };
        }
    };
    let code = payload
        .get("code")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let known = matches!(
        code,
        "reset" | "nothing_to_reset" | "no_credit" | "already_redeemed"
    );
    let windows_reset = payload.get("windows_reset").and_then(|v| v.as_i64());
    ResetCreditOutcome {
        ok: code == "reset",
        code: if known {
            code.to_string()
        } else {
            "unknown".to_string()
        },
        windows_reset,
        status: Some(status),
        redeem_request_id,
        error: if known {
            None
        } else {
            Some(format!("unexpected code {code:?}"))
        },
    }
}
