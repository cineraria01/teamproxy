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

/// Convert `YYYY-MM-DD` (the last usable day) to the ISO instant of the following midnight:
/// with `offset_minutes` (minutes east of UTC) that midnight is in that fixed offset, without it
/// in the machine's local time zone — matching `cancellationEndsAt` in `src/subscription.js`,
/// whose no-offset branch is `new Date(year, month - 1, day + 1)` (local midnight).
pub fn cancellation_ends_at(value: &str, offset_minutes: Option<i64>) -> Result<String> {
    cancellation_ends_at_in(value, offset_minutes, &chrono::Local)
}

fn cancellation_ends_at_in<Tz: TimeZone>(
    value: &str,
    offset_minutes: Option<i64>,
    local: &Tz,
) -> Result<String> {
    let date = NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .map_err(|_| anyhow!("--ends-on requires a valid YYYY-MM-DD date"))?;
    let next_day = date
        .succ_opt()
        .ok_or_else(|| anyhow!("--ends-on date out of range"))?;
    let naive_midnight = next_day
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow!("invalid midnight"))?;
    let end_ms = match offset_minutes {
        Some(off) => Utc.from_utc_datetime(&naive_midnight).timestamp_millis() - off * 60_000,
        None => {
            // A midnight skipped by a DST jump resolves forward like JS `Date` does.
            let local_dt = local
                .from_local_datetime(&naive_midnight)
                .earliest()
                .or_else(|| {
                    local
                        .from_local_datetime(&(naive_midnight + chrono::Duration::hours(1)))
                        .earliest()
                })
                .ok_or_else(|| anyhow!("--ends-on midnight does not exist in the local time zone"))?;
            local_dt.timestamp_millis()
        }
    };
    let dt = Utc
        .timestamp_millis_opt(end_ms)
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn ends_on_without_offset_is_next_local_midnight() {
        let kst = FixedOffset::east_opt(9 * 3600).unwrap();
        let pst = FixedOffset::west_opt(8 * 3600).unwrap();
        // Last usable day 2026-12-31 → local midnight of 2027-01-01.
        assert_eq!(
            cancellation_ends_at_in("2026-12-31", None, &kst).unwrap(),
            "2026-12-31T15:00:00.000Z"
        );
        assert_eq!(
            cancellation_ends_at_in("2026-12-31", None, &pst).unwrap(),
            "2027-01-01T08:00:00.000Z"
        );
        // An explicit offset (minutes east of UTC) wins over the local zone.
        assert_eq!(
            cancellation_ends_at_in("2026-12-31", Some(540), &pst).unwrap(),
            "2026-12-31T15:00:00.000Z"
        );
        assert_eq!(
            cancellation_ends_at_in("2026-12-31", Some(0), &kst).unwrap(),
            "2027-01-01T00:00:00.000Z"
        );
        // The public entry uses the machine's local zone.
        let expected = chrono::Local
            .from_local_datetime(
                &NaiveDate::from_ymd_opt(2027, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap(),
            )
            .earliest()
            .unwrap()
            .with_timezone(&Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        assert_eq!(cancellation_ends_at("2026-12-31", None).unwrap(), expected);
        assert!(cancellation_ends_at("2026-02-30", None).is_err());
    }
}
