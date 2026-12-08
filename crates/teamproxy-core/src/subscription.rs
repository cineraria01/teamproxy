//! Pure Codex subscription cancellation metadata validation and status snapshots.

use anyhow::{anyhow, Result};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionCancellation {
    pub status: String, // "scheduled" | "ended"
    pub recorded_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionSnapshot {
    pub state: String,
    pub ends_at: Option<String>,
    pub recorded_at: Option<String>,
    pub ended_at: Option<String>,
    pub evidence: Option<String>,
}

fn parse_iso(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn parse_iso_ms(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

pub fn normalize_subscription_cancellation(
    value: Option<&SubscriptionCancellation>,
) -> Option<SubscriptionCancellation> {
    let v = value?;
    if v.status != "scheduled" && v.status != "ended" {
        return None;
    }
    let recorded_at = parse_iso(Some(&v.recorded_at))?;
    let ends_at = parse_iso(v.ends_at.as_deref());
    if v.status == "ended" {
        let ended_at = parse_iso(v.ended_at.as_deref())?;
        let evidence = v.evidence.as_deref()?;
        if evidence != "auth-failure-after-cancellation" {
            return None;
        }
        Some(SubscriptionCancellation {
            status: "ended".to_string(),
            recorded_at,
            ends_at,
            ended_at: Some(ended_at),
            evidence: Some(evidence.to_string()),
        })
    } else {
        Some(SubscriptionCancellation {
            status: "scheduled".to_string(),
            recorded_at,
            ends_at,
            ended_at: None,
            evidence: None,
        })
    }
}

/// Convert `YYYY-MM-DD` (with optional local offset in minutes) to the UTC midnight ISO string
/// immediately following that last usable day.
pub fn cancellation_ends_at(value: &str, offset_minutes: Option<i64>) -> Result<String> {
    let date = NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .map_err(|_| anyhow!("--ends-on requires a valid YYYY-MM-DD date"))?;
    let next_day = date
        .succ_opt()
        .ok_or_else(|| anyhow!("--ends-on date out of range"))?;
    let naive_midnight = next_day
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow!("invalid midnight"))?;
    let utc_dt = Utc.from_utc_datetime(&naive_midnight);
    let adjusted_ms = match offset_minutes {
        Some(off) => utc_dt.timestamp_millis() - off * 60_000,
        None => utc_dt.timestamp_millis(),
    };
    let dt = Utc
        .timestamp_millis_opt(adjusted_ms)
        .single()
        .ok_or_else(|| anyhow!("invalid timestamp"))?;
    Ok(dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

pub fn apply_subscription_cancellation(
    ends_at: Option<&str>,
    now_ms: i64,
) -> Result<SubscriptionCancellation> {
    let normalized_end = match ends_at {
        Some(raw) => Some(
            parse_iso(Some(raw))
                .ok_or_else(|| anyhow!("Invalid subscription end timestamp"))?,
        ),
        None => None,
    };
    let now_iso = Utc
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    Ok(SubscriptionCancellation {
        status: "scheduled".to_string(),
        recorded_at: now_iso,
        ends_at: normalized_end,
        ended_at: None,
        evidence: None,
    })
}

pub fn cancellation_is_due(cancellation: Option<&SubscriptionCancellation>, now_ms: i64) -> bool {
    let Some(c) = normalize_subscription_cancellation(cancellation) else {
        return false;
    };
    if c.status == "ended" {
        return true;
    }
    match c.ends_at.as_deref().and_then(parse_iso_ms) {
        None => true,
        Some(end_ms) => end_ms <= now_ms,
    }
}

pub fn subscription_snapshot(
    cancellation: Option<&SubscriptionCancellation>,
    now_ms: i64,
) -> SubscriptionSnapshot {
    let Some(c) = normalize_subscription_cancellation(cancellation) else {
        return SubscriptionSnapshot {
            state: "active".to_string(),
            ends_at: None,
            recorded_at: None,
            ended_at: None,
            evidence: None,
        };
    };
    let state = if c.status == "ended" {
        "ended"
    } else if c
        .ends_at
        .as_deref()
        .and_then(parse_iso_ms)
        .is_some_and(|ms| ms <= now_ms)
    {
        "end-date-reached"
    } else {
        "cancellation-scheduled"
    };
    SubscriptionSnapshot {
        state: state.to_string(),
        ends_at: c.ends_at,
        recorded_at: Some(c.recorded_at),
        ended_at: c.ended_at,
        evidence: c.evidence,
    }
}

pub fn selector_matches(name: &str, email: Option<&str>, selector: &str) -> bool {
    let needle = selector.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return false;
    }
    let check = |candidate: &str| {
        let lower = candidate.trim().to_ascii_lowercase();
        lower == needle || lower.split('@').next() == Some(needle.as_str())
    };
    check(name) || email.is_some_and(check)
}
