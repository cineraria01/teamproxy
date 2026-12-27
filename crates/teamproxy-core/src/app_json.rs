//! Machine-readable JSON output helpers (`docs/install/APP-INSTALL.md`):
//! `--json` account views, email masking, and line-JSON login events.

use crate::account_manager::session_window_live;
use crate::config::{now_ms, AccountConfig};
use crate::providers::gateway::effective_route_prefixes;
use crate::subscription::normalize_subscription_cancellation;
use chrono::{TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// `a***@gmail.com` — never expose raw email addresses in app JSON output.
pub fn mask_email(email: Option<&str>) -> Option<String> {
    let raw = email?;
    let (local, domain) = raw.split_once('@')?;
    let first = local.chars().next().map(|c| c.to_string()).unwrap_or_default();
    Some(format!("{first}***@{domain}"))
}

fn pct(util: Option<f64>) -> Option<f64> {
    let v = util?;
    if !v.is_finite() {
        return None;
    }
    Some((v * 1000.0).round() / 10.0)
}

fn iso_from_ms(ms: Option<i64>) -> Option<String> {
    let m = ms?;
    if m <= 0 {
        return None;
    }
    Utc.timestamp_millis_opt(m)
        .single()
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowView {
    pub used_pct: Option<f64>,
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeGptView {
    pub five_hour: WindowView,
    pub seven_day: WindowView,
}

/// Whether a Claude account entry's `quota` JSON describes a 5h window that exists now: the
/// server's `sessionWindowStated` answer, checked against the reading itself because servers up
/// to 2.0.44 (and the `.quota.json` cache) keep `true` after the window is gone.
pub fn claude_session_window(quota: &Value, now: i64) -> bool {
    quota.get("sessionWindowStated").and_then(|v| v.as_bool()) != Some(false)
        && session_window_live(
            quota.get("unified5h").and_then(|v| v.as_f64()),
            quota.get("unified5hReset").and_then(|v| v.as_i64()),
            now,
        )
}

/// Machine-readable account entry for `<pool> accounts --json` and `<pool> status --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    pub n: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub account_type: String, // "oauth" | "api"
    pub provider: Option<String>,
    pub plan: Option<String>,
    pub email: Option<String>,
    pub enabled: bool,
    pub usable: Option<bool>,
    pub priority: Option<i64>,
    pub order: Option<usize>,
    pub rank: Option<usize>,
    pub five_hour: Option<WindowView>,
    pub five_hour_window: Option<bool>,
    pub seven_day: Option<WindowView>,
    pub quota_updated_at: Option<String>,
    pub quota_stale: Option<bool>,
    pub rate_limited_until: Option<String>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_gpt: Option<ClaudeGptView>,
    /// Live concurrency slots (`inflight` of `maxConcurrent`; `saturated` is the server's
    /// `inflight >= maxConcurrent` verdict). Absent without a live server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inflight: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saturated: Option<bool>,
    /// The only paths a gateway account takes (`routePrefixes`); absent = any path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_prefixes: Vec<String>,
}

/// Build config-ordered `AccountView` entries enriched with optional live `/teamclaude/status` data.
pub fn account_views(config_accounts: &[AccountConfig], live_status: Option<&Value>) -> Vec<AccountView> {
    let live_items: &[Value] = live_status
        .and_then(|s| s.get("accounts"))
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let find_live = |c: &AccountConfig| -> Option<&Value> {
        crate::config::find_index_by_identity(
            live_items,
            |l| {
                (
                    l.get("id").and_then(|v| v.as_str()),
                    l.get("accountUuid").and_then(|v| v.as_str()),
                    l.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                )
            },
            Some(c.id.as_str()),
            c.account_uuid.as_deref(),
            &c.name,
        )
        .map(|idx| &live_items[idx])
    };

    let now = now_ms();
    config_accounts
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let n = i + 1;
            let live = find_live(c);
            let q = live.and_then(|l| l.get("quota"));

            let five_hour = q.map(|qv| WindowView {
                used_pct: pct(qv.get("unified5h").and_then(|v| v.as_f64())),
                resets_at: iso_from_ms(qv.get("unified5hReset").and_then(|v| v.as_i64())),
            });
            let seven_day = q.map(|qv| WindowView {
                used_pct: pct(qv.get("unified7d").and_then(|v| v.as_f64())),
                resets_at: iso_from_ms(qv.get("unified7dReset").and_then(|v| v.as_i64())),
            });
            let claude_gpt = q
                .and_then(|qv| qv.get("agyGroups"))
                .and_then(|g| g.get("3p"))
                .map(|g3| ClaudeGptView {
                    five_hour: WindowView {
                        used_pct: pct(g3
                            .get("fiveHour")
                            .and_then(|w| w.get("utilization"))
                            .and_then(|v| v.as_f64())),
                        resets_at: iso_from_ms(
                            g3.get("fiveHour")
                                .and_then(|w| w.get("reset"))
                                .and_then(|v| v.as_i64()),
                        ),
                    },
                    seven_day: WindowView {
                        used_pct: pct(g3
                            .get("weekly")
                            .and_then(|w| w.get("utilization"))
                            .and_then(|v| v.as_f64())),
                        resets_at: iso_from_ms(
                            g3.get("weekly")
                                .and_then(|w| w.get("reset"))
                                .and_then(|v| v.as_i64()),
                        ),
                    },
                });

            AccountView {
                n,
                id: c.id.clone(),
                name: c.name.clone(),
                account_type: if c.account_type == "apikey" {
                    "api".to_string()
                } else {
                    "oauth".to_string()
                },
                provider: c.provider.clone().or_else(|| {
                    live.and_then(|l| l.get("provider"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                }),
                plan: live
                    .and_then(|l| l.get("planType"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| c.plan_type.clone())
                    .or_else(|| c.tier_id.clone()),
                email: mask_email(c.email.as_deref()),
                enabled: c.enabled != Some(false),
                usable: live.and_then(|l| l.get("usable")).and_then(|v| v.as_bool()),
                priority: c.priority,
                order: live
                    .and_then(|l| l.get("order"))
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize),
                rank: live
                    .and_then(|l| l.get("rank"))
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize),
                five_hour,
                // Only Claude logins are stated; everyone else stays `null`.
                five_hour_window: q
                    .filter(|qv| qv.get("sessionWindowStated").is_some_and(|v| v.is_boolean()))
                    .map(|qv| claude_session_window(qv, now)),
                seven_day,
                quota_updated_at: iso_from_ms(q.and_then(|qv| qv.get("updatedAt")).and_then(|v| v.as_i64())),
                quota_stale: live
                    .and_then(|l| l.get("quotaStale"))
                    .and_then(|v| v.as_bool()),
                rate_limited_until: live
                    .and_then(|l| l.get("rateLimitedUntil"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                error: live
                    .and_then(|l| l.get("errorReason"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| offline_subscription_error_reason(c).map(str::to_string)),
                claude_gpt,
                inflight: live.and_then(|l| l.get("inflight")).and_then(|v| v.as_u64()),
                max_concurrent: live.and_then(|l| l.get("maxConcurrent")).and_then(|v| v.as_u64()),
                saturated: live.and_then(|l| l.get("saturated")).and_then(|v| v.as_bool()),
                route_prefixes: effective_route_prefixes(c.route_prefixes.as_deref()),
            }
        })
        .collect()
}

/// Error reason implied by the config alone (no live server reason): the account manager parks
/// an Anthropic organization that denied access (`subscriptionDisabled`) and a Codex
/// subscription recorded as `ended` until those flags change. A cancellation that is only
/// scheduled stays usable (the server turns it into `ended` only on a terminal auth failure).
pub fn offline_subscription_error_reason(account: &AccountConfig) -> Option<&'static str> {
    if account.subscription_disabled == Some(true) {
        return Some("subscription-disabled");
    }
    normalize_subscription_cancellation(account.subscription_cancellation.as_ref())
        .filter(|c| c.status == "ended")
        .map(|_| "subscription-ended")
}

/// Korean description of an account `errorReason` code (server `/teamclaude/status`,
/// `accounts --json` `error`): what happened, what to do, and whether re-login fixes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorReasonInfo {
    pub summary: &'static str,
    pub action: &'static str,
    pub needs_reauth: bool,
}

impl ErrorReasonInfo {
    /// `"<summary> — <action> (<code>)"`, keeping the raw code for support/search.
    pub fn display(&self, reason: &str) -> String {
        format!("{} — {} ({})", self.summary, self.action, reason.trim())
    }
}

/// The one table of account error reasons for the CLI and the GUI. Unknown codes get a generic
/// description (callers keep the raw code visible through [`ErrorReasonInfo::display`]).
pub fn describe_error_reason_ko(reason: &str) -> ErrorReasonInfo {
    let (summary, action, needs_reauth) = match reason.trim() {
        "auth-revoked" => ("인증이 취소되었습니다", "재인증(재로그인)이 필요합니다", true),
        "refresh-failed" => ("토큰 갱신에 실패했습니다", "재인증이 필요할 수 있습니다", true),
        "usage-auth" => (
            "사용량 조회 인증이 계속 거부되었습니다",
            "재인증이 필요할 수 있습니다",
            true,
        ),
        "subscription-disabled" => (
            "조직 구독 접근이 거부되었습니다",
            "조직 관리자에게 구독·접근 권한을 확인하세요",
            false,
        ),
        "subscription-ended" => (
            "구독이 종료되었습니다",
            "구독을 다시 시작하거나 이 계정을 끄세요",
            false,
        ),
        _ => ("계정 오류가 발생했습니다", "서버 로그를 확인하세요", false),
    };
    ErrorReasonInfo { summary, action, needs_reauth }
}

/// Emit one NDJSON event line for `<pool> login --json`.
pub fn format_login_auth_url(
    url: &str,
    user_code: Option<&str>,
    browser_opened: Option<bool>,
) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("event".to_string(), json!("auth_url"));
    obj.insert("url".to_string(), json!(url));
    if let Some(code) = user_code {
        obj.insert("user_code".to_string(), json!(code));
    }
    if let Some(opened) = browser_opened {
        obj.insert("browser_opened".to_string(), json!(opened));
    }
    Value::Object(obj).to_string()
}

pub fn format_login_waiting() -> String {
    json!({ "event": "waiting" }).to_string()
}

pub fn format_login_need_code() -> String {
    json!({ "event": "need_code" }).to_string()
}

pub fn format_login_done_ok(account: &str, applied: Option<&str>) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("done".to_string(), json!(true));
    obj.insert("ok".to_string(), json!(true));
    obj.insert("account".to_string(), json!(account));
    if let Some(a) = applied {
        obj.insert("applied".to_string(), json!(a));
    }
    Value::Object(obj).to_string()
}

pub fn format_login_done_err(error: &str, message: &str) -> String {
    json!({
        "done": true,
        "ok": false,
        "error": error,
        "message": message
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_reasons_have_korean_descriptions_and_reauth_flags() {
        let unknown = describe_error_reason_ko("no-such-code");
        for (code, reauth) in [
            ("auth-revoked", true),
            ("refresh-failed", true),
            ("usage-auth", true),
            ("subscription-disabled", false),
            ("subscription-ended", false),
        ] {
            let info = describe_error_reason_ko(code);
            assert_ne!(info, unknown, "{code} must be described");
            assert_eq!(info.needs_reauth, reauth, "{code}");
            assert!(!info.summary.is_empty() && !info.action.is_empty());
        }
        let msg = describe_error_reason_ko("auth-revoked").display("auth-revoked");
        assert!(msg.contains("재인증") && msg.ends_with("(auth-revoked)"), "{msg}");
        assert_eq!(describe_error_reason_ko(" auth-revoked "), describe_error_reason_ko("auth-revoked"));
        assert!(!unknown.needs_reauth);
        assert!(unknown.display("weird").ends_with("(weird)"));
    }

    fn ended_cancellation() -> crate::subscription::SubscriptionCancellation {
        crate::subscription::SubscriptionCancellation {
            status: "ended".into(),
            recorded_at: "2026-01-01T00:00:00.000Z".into(),
            ends_at: Some("2026-02-01T00:00:00.000Z".into()),
            ended_at: Some("2026-02-02T00:00:00.000Z".into()),
            evidence: Some("auth-failure-after-cancellation".into()),
        }
    }

    #[test]
    fn offline_views_report_ended_codex_subscription() {
        let ended = AccountConfig {
            name: "c".into(),
            subscription_cancellation: Some(ended_cancellation()),
            ..Default::default()
        };
        let scheduled = AccountConfig {
            name: "s".into(),
            subscription_cancellation: Some(crate::subscription::SubscriptionCancellation {
                status: "scheduled".into(),
                ended_at: None,
                evidence: None,
                ..ended_cancellation()
            }),
            ..Default::default()
        };
        let disabled = AccountConfig {
            name: "d".into(),
            subscription_disabled: Some(true),
            ..Default::default()
        };
        let views = account_views(&[ended.clone(), scheduled, disabled], None);
        assert_eq!(views[0].error.as_deref(), Some("subscription-ended"));
        assert_eq!(views[1].error, None);
        assert_eq!(views[2].error.as_deref(), Some("subscription-disabled"));
        // A live server's own reason wins over the config flags.
        let live = json!({ "accounts": [{ "name": "c", "errorReason": "auth-revoked" }] });
        assert_eq!(account_views(&[ended], Some(&live))[0].error.as_deref(), Some("auth-revoked"));
    }

    #[test]
    fn live_views_carry_concurrency_slots_and_saturation() {
        let cfg = [
            AccountConfig { name: "full".into(), ..Default::default() },
            AccountConfig { name: "free".into(), ..Default::default() },
        ];
        let live = json!({ "accounts": [
            { "name": "full", "inflight": 1, "maxConcurrent": 1, "saturated": true },
            { "name": "free", "inflight": 0, "maxConcurrent": 2, "saturated": false },
        ] });
        let views = account_views(&cfg, Some(&live));
        assert_eq!((views[0].inflight, views[0].max_concurrent, views[0].saturated), (Some(1), Some(1), Some(true)));
        assert_eq!(views[1].saturated, Some(false));
        let out = serde_json::to_value(&views).unwrap();
        assert_eq!(out[0]["saturated"], true);
        assert_eq!(out[0]["maxConcurrent"], 1);
        // Offline (no live server): the slot fields are simply absent.
        let offline = serde_json::to_value(account_views(&cfg, None)).unwrap();
        assert!(offline[0].get("saturated").is_none() && offline[0].get("inflight").is_none());
    }

    #[test]
    fn masks_emails() {
        assert_eq!(mask_email(Some("alice@gmail.com")).as_deref(), Some("a***@gmail.com"));
        assert_eq!(mask_email(Some("invalid")), None);
        assert_eq!(mask_email(None), None);
    }

    #[test]
    fn live_views_match_renamed_account_by_stable_id() {
        let cfg = [AccountConfig {
            id: "acc_stable_1".into(),
            name: "gw-renamed".into(),
            account_type: "apikey".into(),
            ..Default::default()
        }];
        let live = json!({
            "accounts": [{
                "id": "acc_stable_1",
                "name": "opengateway-1",
                "usable": true,
                "order": 1,
                "inflight": 2,
                "maxConcurrent": 5,
                "saturated": false
            }]
        });
        let views = account_views(&cfg, Some(&live));
        assert_eq!(views[0].id, "acc_stable_1");
        assert_eq!(views[0].name, "gw-renamed");
        assert_eq!(views[0].usable, Some(true));
        assert_eq!(views[0].order, Some(1));
        assert_eq!(views[0].inflight, Some(2));
    }
}
