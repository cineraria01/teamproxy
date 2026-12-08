//! Machine-readable JSON output helpers (`docs/install/APP-INSTALL.md`):
//! `--json` account views, email masking, and line-JSON login events.

use crate::config::AccountConfig;
use chrono::{TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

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

/// Machine-readable account entry for `<pool> accounts --json` and `<pool> status --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    pub n: usize,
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
}

/// Build config-ordered `AccountView` entries enriched with optional live `/teamclaude/status` data.
pub fn account_views(config_accounts: &[AccountConfig], live_status: Option<&Value>) -> Vec<AccountView> {
    let mut live_by_name: HashMap<&str, &Value> = HashMap::new();
    if let Some(arr) = live_status
        .and_then(|s| s.get("accounts"))
        .and_then(|v| v.as_array())
    {
        for item in arr {
            if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                live_by_name.insert(name, item);
            }
        }
    }

    config_accounts
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let n = i + 1;
            let live = live_by_name.get(c.name.as_str()).copied();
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
                five_hour_window: q
                    .and_then(|qv| qv.get("sessionWindowStated"))
                    .and_then(|v| v.as_bool()),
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
                    .or_else(|| {
                        if c.subscription_disabled == Some(true) {
                            Some("subscription-disabled".to_string())
                        } else {
                            None
                        }
                    }),
                claude_gpt,
            }
        })
        .collect()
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
    fn masks_emails() {
        assert_eq!(mask_email(Some("alice@gmail.com")).as_deref(), Some("a***@gmail.com"));
        assert_eq!(mask_email(Some("invalid")), None);
        assert_eq!(mask_email(None), None);
    }
}
