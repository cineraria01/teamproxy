//! Gemini web usage domain types, parsers (`UsagePageQuery` and `VxUbXb`), pre-send limit
//! evaluation, and Korean display formatters.
//!
//! Never hardcodes the `UsagePageQuery` signature (measured from the page preload JSON or islands
//! JS bundle), and never stores or surfaces raw emails, cookies, tokens, or free-form upstream
//! error/reason strings.

use std::fmt::{self, Write as _};
use std::sync::LazyLock;

use chrono::{DateTime, Local};
use regex::Regex;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};

use super::accounts::AccountMode;
use super::protocol::{
    mode_category_label, mode_category_name, strip_xssi_prefix, thinking_level_name, Effort,
};

/// How long cached Gemini web usage measurements stay fresh (30 minutes).
pub const GEMINI_USAGE_STALE_MS: i64 = 30 * 60 * 1000;
/// Allowlisted prefix for Gemini web islands JS bundles.
pub const ISLANDS_ASSET_PREFIX: &str = "https://www.gstatic.com/bg3/boq-bard-web/islands/assets/";
/// GraphQL `executeQuery` path suffix under `PageContext::rpc_prefix`.
pub const EXECUTE_QUERY_SUFFIX: &str = "/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery";
/// batchexecute RPC id returning per-mode quota / budget warning state (`_.Vyc`).
pub const VXUBXB_RPC_ID: &str = "VxUbXb";

const MAX_USAGE_PCT_BPS: u32 = 10_000;

static ISLANDS_BUNDLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"https://www\.gstatic\.com/bg3/boq-bard-web/islands/assets/islands-[A-Za-z0-9_-]{1,80}\.js",
    )
    .expect("islands bundle regex")
});

static PRELOAD_ID_THEN_SIG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\\?["']id\\?["']\s*:\s*\\?["']usage:0\\?["'](?:[^{}]|\{[^{}]*\}){0,256}?\\?["']querySignature\\?["']\s*:\s*\\?["']((?:[A-Za-z0-9+/=_-]|\\+u003[dD]|\\+u002[bBfF]|\\+/){24,160})\\?["']"#,
    )
    .expect("preload id-then-sig regex")
});

static PRELOAD_SIG_THEN_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\\?["']querySignature\\?["']\s*:\s*\\?["']((?:[A-Za-z0-9+/=_-]|\\+u003[dD]|\\+u002[bBfF]|\\+/){24,160})\\?["'](?:[^{}]|\{[^{}]*\}){0,256}?\\?["']id\\?["']\s*:\s*\\?["']usage:0\\?["']"#,
    )
    .expect("preload sig-then-id regex")
});

static BUNDLE_ID_THEN_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:["'`]id["'`]|\bid\b)\s*:\s*["'`]((?:[A-Za-z0-9+/=_-]|\\+u003[dD]|\\+u002[bBfF]|\\+/){24,160})["'`](?:[^{}]|\{[^{}]*\}){0,256}?(?:["'`]name["'`]|\bname\b)\s*:\s*["'`]UsagePageQuery["'`]"#,
    )
    .expect("bundle id-then-name regex")
});

static BUNDLE_NAME_THEN_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:["'`]name["'`]|\bname\b)\s*:\s*["'`]UsagePageQuery["'`](?:[^{}]|\{[^{}]*\}){0,256}?(?:["'`]id["'`]|\bid\b)\s*:\s*["'`]((?:[A-Za-z0-9+/=_-]|\\+u003[dD]|\\+u002[bBfF]|\\+/){24,160})["'`]"#,
    )
    .expect("bundle name-then-id regex")
});

/// Percentage used stored in hundredths of a percent (`0..=10_000`, where `100` = `1.00%` and
/// `10_000` = `100.00%`). Serializes as a decimal percent (`0.0..=100.0`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct UsagePct(u32);

impl UsagePct {
    pub const ZERO: Self = Self(0);
    pub const FULL: Self = Self(MAX_USAGE_PCT_BPS);

    /// Convert a `0.0..=1.0` ratio (as returned by Gemini web `percentageUsed`) into a
    /// [`UsagePct`]. Returns `None` for negative or non-finite values.
    pub fn from_ratio(ratio: f64) -> Option<Self> {
        if !ratio.is_finite() || ratio < 0.0 {
            return None;
        }
        let bps = (ratio.clamp(0.0, 1.0) * f64::from(MAX_USAGE_PCT_BPS)).round() as u32;
        Some(Self(bps.min(MAX_USAGE_PCT_BPS)))
    }

    /// Convert a `0.0..=100.0` percentage into a [`UsagePct`]. Returns `None` for negative or
    /// non-finite values.
    pub fn from_percent(pct: f64) -> Option<Self> {
        if !pct.is_finite() || pct < 0.0 {
            return None;
        }
        let bps = (pct.clamp(0.0, 100.0) * 100.0).round() as u32;
        Some(Self(bps.min(MAX_USAGE_PCT_BPS)))
    }

    pub const fn from_bps(bps: u32) -> Self {
        if bps > MAX_USAGE_PCT_BPS {
            Self(MAX_USAGE_PCT_BPS)
        } else {
            Self(bps)
        }
    }

    pub const fn bps(self) -> u32 {
        self.0
    }

    pub fn as_f32(self) -> f32 {
        self.0 as f32 / 100.0
    }

    pub fn as_f64(self) -> f64 {
        f64::from(self.0) / 100.0
    }

    pub const fn rounded_whole(self) -> u8 {
        ((self.0 + 50) / 100) as u8
    }

    pub const fn is_exhausted(self) -> bool {
        self.0 >= MAX_USAGE_PCT_BPS
    }
}

impl Serialize for UsagePct {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.as_f64())
    }
}

struct UsagePctVisitor;

impl Visitor<'_> for UsagePctVisitor {
    type Value = UsagePct;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a finite non-negative usage percentage number")
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        UsagePct::from_percent(v).ok_or_else(|| E::custom("usage percentage must be finite and >= 0"))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        UsagePct::from_percent(v as f64).ok_or_else(|| E::custom("usage percentage must be finite and >= 0"))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        if v < 0 {
            return Err(E::custom("usage percentage must be >= 0"));
        }
        UsagePct::from_percent(v as f64).ok_or_else(|| E::custom("usage percentage must be finite and >= 0"))
    }
}

impl<'de> Deserialize<'de> for UsagePct {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UsagePctVisitor)
    }
}

/// Which quota bucket was exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaScope {
    Query,
    Agent,
}

impl QuotaScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Agent => "agent",
        }
    }

    pub fn label_ko(self) -> &'static str {
        match self {
            Self::Query => "일반 쿼리",
            Self::Agent => "에이전트(Remy)",
        }
    }
}

/// One rolling Gemini web usage window (5-hour or weekly).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    pub percent_used: UsagePct,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_credits: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
}

/// One disabled mode entry reported by `VxUbXb` (free-form reason strings are never kept).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisabledModeInfo {
    pub mode_category: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_thinking_levels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refill_at_ms: Option<i64>,
}

/// Budget warning level from `VxUbXb` (`[3]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetWarningLevel {
    #[default]
    Unspecified,
    Low,
    Exhausted,
}

/// Persisted and public usage snapshot for one registered Gemini web account.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<UsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly: Option<UsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_remaining: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_modes: Vec<DisabledModeInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refill_at_ms: Option<i64>,
    #[serde(default)]
    pub budget_warning: BudgetWarningLevel,
    #[serde(default)]
    pub fetched_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_limited_until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_limited_scope: Option<QuotaScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_recorded_at_ms: Option<i64>,
    /// When a post-send quota error without any reset time was seen on this account. While set
    /// (and not yet recovered, see [`Self::has_unresolved_limit`]) auto-selection tries the
    /// account only after the healthy ones. Never blocks pre-send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved_limit_at_ms: Option<i64>,
    /// The cause found in the same EGO run's usage reading when the mark was set.
    #[serde(
        default,
        deserialize_with = "de_unresolved_signal",
        skip_serializing_if = "Option::is_none"
    )]
    pub unresolved_limit_signal: Option<UnresolvedLimitSignal>,
}

/// Cause of a post-send quota error that carried no reset time, read from the same run's usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedLimitSignal {
    /// `BOUNDED_CAP_DAILY` read `0` left.
    DailyZero,
    /// The 5-hour window was used up.
    FiveHour,
    /// The weekly window was used up.
    Weekly,
    /// This `VxUbXb` mode category was disabled for the account's host.
    Mode(String),
    /// None of the above was measured in that run.
    Unknown,
}

/// A signal written by a newer build that this one does not know reads as `Unknown`, so the
/// registry never fails to load over it.
fn de_unresolved_signal<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<UnresolvedLimitSignal>, D::Error> {
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.map(|v| serde_json::from_value(v).unwrap_or(UnresolvedLimitSignal::Unknown)))
}

fn mode_host_matches(m: &DisabledModeInfo, account_mode: AccountMode) -> bool {
    match account_mode {
        AccountMode::Agent => m.hosts.iter().any(|h| h == "agent"),
        AccountMode::Chat => m.hosts.is_empty() || m.hosts.iter().any(|h| h == "chat"),
    }
}

impl UnresolvedLimitSignal {
    /// The cause read from one run's own usage: `query_ok` / `mode_quota_ok` say which parts of
    /// `fresh` were measured in that run (the rest may be older values and is ignored).
    pub fn from_same_run(
        fresh: &AccountUsage,
        query_ok: bool,
        mode_quota_ok: bool,
        account_mode: AccountMode,
    ) -> Self {
        let used_up = |w: &Option<UsageWindow>| w.as_ref().is_some_and(|w| w.percent_used.is_exhausted());
        if query_ok && used_up(&fresh.five_hour) {
            return Self::FiveHour;
        }
        if query_ok && used_up(&fresh.weekly) {
            return Self::Weekly;
        }
        if mode_quota_ok {
            if let Some(m) = fresh
                .disabled_modes
                .iter()
                .find(|m| mode_host_matches(m, account_mode))
            {
                return Self::Mode(m.mode_category.clone());
            }
        }
        if query_ok && fresh.daily_remaining == Some(0) {
            return Self::DailyZero;
        }
        Self::Unknown
    }

    /// [`Self::from_same_run`] when the per-mode check already holds the asked mode back: only a
    /// cause that concerns the whole account is left to mark.
    pub fn account_wide_from_same_run(fresh: &AccountUsage, query_ok: bool) -> Option<Self> {
        // The host is irrelevant: no mode is looked at.
        match Self::from_same_run(fresh, query_ok, false, AccountMode::Chat) {
            Self::Unknown => None,
            signal => Some(signal),
        }
    }
}

/// What a quota limit covers ([`AccountUsage::limit_reach`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitReach {
    /// The whole account, until this time.
    Account(i64),
    /// Only this locked mode category.
    Mode(String),
}

/// Parsed output of `UsagePageQuery`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedUsagePage {
    pub five_hour: Option<UsageWindow>,
    pub weekly: Option<UsageWindow>,
    pub daily_remaining: Option<u64>,
    pub subscription_tier: Option<String>,
}

/// Parsed output of `VxUbXb`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedModeQuota {
    pub disabled_modes: Vec<DisabledModeInfo>,
    pub refill_at_ms: Option<i64>,
    pub budget_warning: BudgetWarningLevel,
}

fn is_url_start_boundary(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(c) => matches!(
            c,
            '"' | '\'' | '`' | ' ' | '\t' | '\r' | '\n' | '=' | '(' | '[' | '{' | ',' | ';' | '>'
        ),
    }
}

fn is_url_end_boundary(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        None
        | Some(
            '"' | '\'' | '`' | ' ' | '\t' | '\r' | '\n' | '>' | ')' | ']' | '}' | ',' | ';',
        ) => true,
        Some('\\') => matches!(chars.next(), Some('"' | '\'' | 'u')),
        _ => false,
    }
}

/// Extract the allowlisted Gemini web islands JS bundle URL from page HTML.
/// Rejects path traversal, query parameters, fragments, or control characters.
pub fn parse_islands_bundle_url(html: &str) -> Option<String> {
    for m in ISLANDS_BUNDLE_RE.find_iter(html) {
        let prev = html[..m.start()].chars().next_back();
        if !is_url_start_boundary(prev) {
            continue;
        }
        if !is_url_end_boundary(&html[m.end()..]) {
            continue;
        }
        let url = m.as_str();
        if !url.starts_with(ISLANDS_ASSET_PREFIX)
            || url.contains("..")
            || url.chars().any(char::is_control)
        {
            continue;
        }
        return Some(url.to_string());
    }
    None
}

fn normalize_and_validate_signature(raw: &str) -> Option<String> {
    let mut normalized = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let mut slashes = 0;
            while i + slashes < bytes.len() && bytes[i + slashes] == b'\\' {
                slashes += 1;
            }
            let after = &raw[i + slashes..];
            if after.len() >= 5 && after[..5].eq_ignore_ascii_case("u003d") {
                normalized.push('=');
                i += slashes + 5;
                continue;
            }
            if after.len() >= 5 && after[..5].eq_ignore_ascii_case("u002b") {
                normalized.push('+');
                i += slashes + 5;
                continue;
            }
            if after.len() >= 5 && after[..5].eq_ignore_ascii_case("u002f") {
                normalized.push('/');
                i += slashes + 5;
                continue;
            }
            if after.starts_with('/') {
                normalized.push('/');
                i += slashes + 1;
                continue;
            }
            return None;
        }
        normalized.push(bytes[i] as char);
        i += 1;
    }
    if !(24..=80).contains(&normalized.len()) {
        return None;
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
    {
        return None;
    }
    Some(normalized)
}

/// Measure the `UsagePageQuery` GraphQL query signature from preload JSON or the islands JS bundle.
/// Never falls back to a hardcoded signature.
pub fn parse_usage_query_signature_from_text(text: &str) -> Option<String> {
    for re in [
        &*PRELOAD_ID_THEN_SIG_RE,
        &*PRELOAD_SIG_THEN_ID_RE,
        &*BUNDLE_ID_THEN_NAME_RE,
        &*BUNDLE_NAME_THEN_ID_RE,
    ] {
        for caps in re.captures_iter(text) {
            if let Some(sig) = caps
                .get(1)
                .and_then(|m| normalize_and_validate_signature(m.as_str()))
            {
                return Some(sig);
            }
        }
    }
    None
}

/// Request JSON body for `UsagePageQuery` (`executeQuery`).
pub fn usage_query_body(query_signature: &str) -> Value {
    json!({
        "querySignature": query_signature,
        "variables": {
            "includeUsageLimits": true,
            "g1Request": { "entrypoints": [] },
            "workspaceRequest": { "recommendationsForSurfaceRequests": [] }
        }
    })
}

fn parse_optional_u64(v: Option<&Value>) -> Result<Option<u64>, ()> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_u64().map(Some).ok_or(()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                trimmed.parse::<u64>().map(Some).map_err(|_| ())
            }
        }
        _ => Err(()),
    }
}

fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn parse_window_refresh_at(pool: &Value) -> Result<Option<i64>, String> {
    let Some(gxu) = pool.get("gxu") else {
        return Ok(None);
    };
    if gxu.is_null() {
        return Ok(None);
    }
    let Some(raw) = gxu.get("windowRefreshesAt") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(s) = raw.as_str() else {
        return Err("사용량을 읽지 못함(windowRefreshesAt 시각 형식 오류)".to_string());
    };
    parse_rfc3339_ms(s)
        .map(Some)
        .ok_or_else(|| "사용량을 읽지 못함(windowRefreshesAt 시각 형식 오류)".to_string())
}

/// Parse a `UsagePageQuery` GraphQL response body.
pub fn parse_usage_query_response(body: &str) -> Result<ParsedUsagePage, String> {
    let cleaned = strip_xssi_prefix(body).trim();
    let parsed: Value = serde_json::from_str(cleaned)
        .map_err(|_| "사용량을 읽지 못함(JSON 응답 형식 오류)".to_string())?;
    let root = match &parsed {
        Value::Object(_) => &parsed,
        Value::Array(items) => items
            .first()
            .filter(|v| v.is_object())
            .ok_or_else(|| "사용량을 읽지 못함(JSON 응답 형식 오류)".to_string())?,
        _ => return Err("사용량을 읽지 못함(JSON 응답 형식 오류)".to_string()),
    };
    if root
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errs| !errs.is_empty())
    {
        return Err("사용량을 읽지 못함(웹 쿼리 오류)".to_string());
    }
    let info = root
        .pointer("/data/viewer/if_can_see_usage_limits/rpcs/getUsageInfo")
        .filter(|v| v.is_object())
        .ok_or_else(|| "사용량을 읽지 못함(getUsageInfo 필드 없음)".to_string())?;
    let pools = info
        .get("pools")
        .and_then(Value::as_array)
        .ok_or_else(|| "사용량을 읽지 못함(getUsageInfo 필드 없음)".to_string())?;

    let mut five_hour = None;
    let mut weekly = None;
    let mut daily_remaining = None;

    for pool in pools {
        let Some(pool_type) = pool.get("poolType").and_then(Value::as_str) else {
            continue;
        };
        match pool_type {
            "GXU_FIVE_HOURLY" | "GXU_WEEKLY" => {
                let raw_pct = pool
                    .get("percentageUsed")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| "사용량을 읽지 못함(percentageUsed 형식 오류)".to_string())?;
                let percent_used = UsagePct::from_ratio(raw_pct)
                    .ok_or_else(|| "사용량을 읽지 못함(percentageUsed 범위 오류)".to_string())?;
                let remaining_credits = parse_optional_u64(pool.get("remainingCredits"))
                    .map_err(|()| "사용량을 읽지 못함(remainingCredits 형식 오류)".to_string())?;
                let reset_at_ms = parse_window_refresh_at(pool)?;
                let window = UsageWindow {
                    percent_used,
                    remaining_credits,
                    reset_at_ms,
                };
                if pool_type == "GXU_FIVE_HOURLY" {
                    five_hour = Some(window);
                } else {
                    weekly = Some(window);
                }
            }
            "BOUNDED_CAP_DAILY" => {
                let rem = parse_optional_u64(pool.get("remainingCredits"))
                    .map_err(|()| "사용량을 읽지 못함(일일 남음 형식 오류)".to_string())?
                    .ok_or_else(|| "사용량을 읽지 못함(일일 남음 값 없음)".to_string())?;
                daily_remaining = Some(rem);
            }
            _ => {}
        }
    }

    if five_hour.is_none() && weekly.is_none() && daily_remaining.is_none() {
        return Err("사용량을 읽지 못함(사용량 풀 항목 없음)".to_string());
    }

    let subscription_tier = info
        .get("subscriptionTier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 120 && !s.chars().any(char::is_control))
        .map(str::to_string);

    Ok(ParsedUsagePage {
        five_hour,
        weekly,
        daily_remaining,
        subscription_tier,
    })
}

fn parse_proto_timestamp_ms(v: Option<&Value>) -> Option<i64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => parse_rfc3339_ms(s),
        Some(Value::Array(pair)) => {
            let secs = pair.first().and_then(|x| {
                x.as_i64()
                    .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            })?;
            if secs <= 0 {
                return None;
            }
            let nanos = pair
                .get(1)
                .and_then(|x| {
                    x.as_i64()
                        .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                })
                .filter(|&n| (0..1_000_000_000).contains(&n))
                .unwrap_or(0);
            secs.checked_mul(1_000)?.checked_add(nanos / 1_000_000)
        }
        _ => None,
    }
}

fn parse_disabled_modes(items: &[Value]) -> Vec<DisabledModeInfo> {
    let mut out = Vec::new();
    for item in items {
        let Some(arr) = item.as_array() else {
            continue;
        };
        let Some(cat_num) = arr.first().and_then(Value::as_i64) else {
            continue;
        };
        if cat_num <= 0 {
            continue;
        }
        let mode_category = mode_category_name(cat_num)
            .map(str::to_string)
            .unwrap_or_else(|| format!("MODE_CATEGORY_{cat_num}"));

        let mut disabled_thinking_levels = Vec::new();
        if let Some(levels) = arr.get(1).and_then(Value::as_array) {
            for lvl in levels {
                let Some(name) = lvl.as_i64().and_then(thinking_level_name) else {
                    continue;
                };
                if !disabled_thinking_levels.iter().any(|s| s == name) {
                    disabled_thinking_levels.push(name.to_string());
                }
            }
        }

        let mut hosts = Vec::new();
        if let Some(host_vals) = arr.get(3).and_then(Value::as_array) {
            for h in host_vals {
                let Some(name) = (match h.as_i64() {
                    Some(1) => Some("chat"),
                    Some(2) => Some("agent"),
                    _ => None,
                }) else {
                    continue;
                };
                if !hosts.iter().any(|s| s == name) {
                    hosts.push(name.to_string());
                }
            }
        }

        let refill_at_ms = parse_proto_timestamp_ms(arr.get(4));
        out.push(DisabledModeInfo {
            mode_category,
            disabled_thinking_levels,
            hosts,
            refill_at_ms,
        });
    }
    out
}

fn parse_budget_warning(v: Option<&Value>) -> BudgetWarningLevel {
    match v.and_then(Value::as_i64) {
        None | Some(0) => BudgetWarningLevel::Unspecified,
        Some(3) => BudgetWarningLevel::Exhausted,
        Some(n) if n > 0 => BudgetWarningLevel::Low,
        _ => BudgetWarningLevel::Unspecified,
    }
}

/// Parse the `VxUbXb` batchexecute response (`_.Vyc` layout). Never stores free-form text such
/// as `disabledReasonText`.
pub fn parse_vxubxb_response(body: &str) -> Result<ParsedModeQuota, String> {
    let err = || "모드 한도(VxUbXb) 응답 형식이 올바르지 않습니다".to_string();
    let mut found: Option<Vec<Value>> = None;
    for line in strip_xssi_prefix(body).lines() {
        let line = line.trim();
        if !line.starts_with('[') {
            continue;
        }
        let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        for entry in rows {
            let Some(e) = entry.as_array() else {
                continue;
            };
            if e.len() < 3
                || e[0].as_str() != Some("wrb.fr")
                || e[1].as_str() != Some(VXUBXB_RPC_ID)
            {
                continue;
            }
            let inner = e[2]
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            if let Some(Value::Array(arr)) = inner {
                found = Some(arr);
            } else {
                return Err(err());
            }
        }
    }
    let arr = found.ok_or_else(err)?;
    let disabled_modes = arr
        .first()
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .map(parse_disabled_modes)
        .unwrap_or_default();
    let budget_warning = parse_budget_warning(arr.get(3));
    let refill_at_ms = parse_proto_timestamp_ms(arr.get(4));
    Ok(ParsedModeQuota {
        disabled_modes,
        refill_at_ms,
        budget_warning,
    })
}

impl AccountUsage {
    /// Apply a freshly parsed `UsagePageQuery` result. Call [`Self::clear_quota_hit_if_healthy`]
    /// once `VxUbXb` (`mode_quota_ok`) has also been checked.
    pub fn apply_query_ok(&mut self, parsed: ParsedUsagePage, now_ms: i64) {
        self.five_hour = parsed.five_hour;
        self.weekly = parsed.weekly;
        self.daily_remaining = parsed.daily_remaining;
        self.subscription_tier = parsed.subscription_tier;
        self.fetched_at_ms = now_ms;
        self.last_error = None;
    }

    /// Clear recorded quota-hit markers only when both `UsagePageQuery` and `VxUbXb`
    /// (`mode_quota_ok`) succeeded and the snapshot shows no exhausted windows, no exhausted
    /// budget warning, and no disabled modes.
    pub fn clear_quota_hit_if_healthy(&mut self, mode_quota_ok: bool) {
        if !mode_quota_ok {
            return;
        }
        let five_exhausted = self
            .five_hour
            .as_ref()
            .is_some_and(|w| w.percent_used.is_exhausted());
        let weekly_exhausted = self
            .weekly
            .as_ref()
            .is_some_and(|w| w.percent_used.is_exhausted());
        if !five_exhausted
            && !weekly_exhausted
            && self.budget_warning != BudgetWarningLevel::Exhausted
            && self.disabled_modes.is_empty()
        {
            self.clear_quota_hit();
        }
    }

    /// Record a usage fetch failure while preserving prior measurements and `fetched_at_ms`.
    pub fn apply_query_err(&mut self, err: String) {
        self.last_error = Some(err);
    }

    /// Apply a freshly parsed `VxUbXb` mode quota result.
    pub fn apply_mode_quota(&mut self, parsed: ParsedModeQuota) {
        self.disabled_modes = parsed.disabled_modes;
        self.refill_at_ms = parsed.refill_at_ms;
        self.budget_warning = parsed.budget_warning;
    }

    /// Record a live quota-limit hit observed during a turn or control call.
    /// Only blocks pre-send when a concrete reset timestamp (`Some(ts)`) is known.
    pub fn record_quota_hit(&mut self, scope: QuotaScope, reset_at_ms: Option<i64>) {
        self.record_quota_hit_at(scope, reset_at_ms, crate::config::now_ms());
    }

    /// Record a live quota-limit hit with an explicit observation timestamp (`recorded_at_ms`).
    /// Passing `None` clears the pre-send block so an unknown reset never stalls the account.
    pub fn record_quota_hit_at(
        &mut self,
        scope: QuotaScope,
        reset_at_ms: Option<i64>,
        recorded_at_ms: i64,
    ) {
        if let Some(ts) = reset_at_ms {
            self.quota_limited_until_ms = Some(ts);
            self.quota_limited_scope = Some(scope);
            self.quota_recorded_at_ms = Some(recorded_at_ms);
        } else {
            self.clear_quota_hit();
        }
    }

    /// Clear a previously recorded quota-limit hit.
    pub fn clear_quota_hit(&mut self) {
        self.quota_limited_until_ms = None;
        self.quota_limited_scope = None;
        self.quota_recorded_at_ms = None;
    }

    /// Mark a post-send quota error that carried no reset time, observed at `at_ms`.
    pub fn mark_unresolved_limit(&mut self, signal: UnresolvedLimitSignal, at_ms: i64) {
        self.unresolved_limit_at_ms = Some(at_ms);
        self.unresolved_limit_signal = Some(signal);
    }

    /// Drop the unresolved-limit mark (successful turn, user toggle/priority change, or a
    /// measured recovery).
    pub fn clear_unresolved_limit(&mut self) {
        self.unresolved_limit_at_ms = None;
        self.unresolved_limit_signal = None;
    }

    /// Whether a reading taken after the mark (`at < fetched_at <= now_ms`) shows the marked
    /// signal recovered: daily credits above zero, that window no longer used up, or that mode no
    /// longer disabled. A locked mode also recovers once its reported refill time has passed. An
    /// `Unknown` cause never recovers by measurement.
    fn unresolved_limit_recovered(&self, at_ms: i64, now_ms: i64) -> bool {
        if let Some(UnresolvedLimitSignal::Mode(cat)) = &self.unresolved_limit_signal {
            let refilled = self
                .disabled_modes
                .iter()
                .filter(|m| &m.mode_category == cat)
                .filter_map(|m| m.refill_at_ms.or(self.refill_at_ms))
                .any(|t| at_ms < t && t <= now_ms);
            if refilled {
                return true;
            }
        }
        if self.fetched_at_ms <= at_ms || self.fetched_at_ms > now_ms {
            return false;
        }
        let not_used_up = |w: &Option<UsageWindow>| w.as_ref().is_some_and(|w| !w.percent_used.is_exhausted());
        match self
            .unresolved_limit_signal
            .as_ref()
            .unwrap_or(&UnresolvedLimitSignal::Unknown)
        {
            UnresolvedLimitSignal::DailyZero => self.daily_remaining.is_some_and(|n| n > 0),
            UnresolvedLimitSignal::FiveHour => not_used_up(&self.five_hour),
            UnresolvedLimitSignal::Weekly => not_used_up(&self.weekly),
            UnresolvedLimitSignal::Mode(cat) => {
                !self.disabled_modes.iter().any(|m| &m.mode_category == cat)
            }
            UnresolvedLimitSignal::Unknown => false,
        }
    }

    /// Whether this account still carries an unresolved post-send limit at `now_ms`.
    pub fn has_unresolved_limit(&self, now_ms: i64) -> bool {
        self.unresolved_limit_at_ms
            .is_some_and(|at| !self.unresolved_limit_recovered(at, now_ms))
    }

    /// Drop the mark once a later reading shows its signal recovered.
    pub fn settle_unresolved_limit(&mut self, now_ms: i64) {
        if self.unresolved_limit_at_ms.is_some() && !self.has_unresolved_limit(now_ms) {
            self.clear_unresolved_limit();
        }
    }

    /// Best known future reset timestamp derived strictly from observed exhaustion signals for
    /// `scope` at `now_ms`:
    /// 1. host-matching `disabled_modes` with future `refill_at_ms` (earliest),
    /// 2. top-level future `refill_at_ms`,
    /// 3. 100%-exhausted `five_hour` / `weekly` windows with future `reset_at_ms` (`.max()` if both).
    ///
    /// Never guesses a reset timestamp from non-exhausted windows or prior `quota_limited_until_ms`.
    pub fn resolve_reset_at_ms(&self, scope: QuotaScope, now_ms: i64) -> Option<i64> {
        let mode_min = self
            .disabled_modes
            .iter()
            .filter(|m| match scope {
                QuotaScope::Agent => m.hosts.iter().any(|h| h == "agent"),
                QuotaScope::Query => m.hosts.is_empty() || m.hosts.iter().any(|h| h == "chat"),
            })
            .filter_map(|m| m.refill_at_ms.filter(|&t| t > now_ms))
            .min();
        if mode_min.is_some() {
            return mode_min;
        }
        if let Some(t) = self.refill_at_ms.filter(|&t| t > now_ms) {
            return Some(t);
        }
        let five_exhausted_reset = self
            .five_hour
            .as_ref()
            .filter(|w| w.percent_used.is_exhausted())
            .and_then(|w| w.reset_at_ms.filter(|&t| t > now_ms));
        let weekly_exhausted_reset = self
            .weekly
            .as_ref()
            .filter(|w| w.percent_used.is_exhausted())
            .and_then(|w| w.reset_at_ms.filter(|&t| t > now_ms));
        match (five_exhausted_reset, weekly_exhausted_reset) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(t), None) | (None, Some(t)) => Some(t),
            (None, None) => None,
        }
    }

    /// What a quota limit on this account covers — the one place that tells the whole account from
    /// a single locked mode, for a limit just hit and for a recorded one read back
    /// ([`Self::settle_recorded_limit`]).
    ///
    /// `ends_at_ms` is the time the web (or the record) gave, if any. A time at which only a
    /// locked mode refills is that mode's; any other is the whole account's. Without one, the
    /// account's own used-up windows or spent budget come first, then a locked mode of `scope`'s
    /// host. `None` = nothing tells.
    pub fn limit_reach(
        &self,
        scope: QuotaScope,
        ends_at_ms: Option<i64>,
        now_ms: i64,
    ) -> Option<LimitReach> {
        let stated = ends_at_ms.filter(|&t| t > now_ms);
        let mode = stated
            .or_else(|| self.resolve_reset_at_ms(scope, now_ms))
            .and_then(|t| self.locked_mode_ending_at(t, now_ms));
        match (stated, mode) {
            (Some(until), None) => Some(LimitReach::Account(until)),
            (_, mode) => {
                let account = self.account_resets(now_ms).max();
                account.map(LimitReach::Account).or(mode.map(LimitReach::Mode))
            }
        }
    }

    /// Category of the locked mode a limit ending at `at_ms` belongs to; `None` when the account
    /// itself is used up until then.
    fn locked_mode_ending_at(&self, at_ms: i64, now_ms: i64) -> Option<String> {
        if self.account_resets(now_ms).any(|t| t == at_ms) {
            return None;
        }
        self.disabled_modes
            .iter()
            .find(|m| m.refill_at_ms.or(self.refill_at_ms) == Some(at_ms))
            .or_else(|| self.disabled_modes.first().filter(|_| self.refill_at_ms == Some(at_ms)))
            .map(|m| m.mode_category.clone())
    }

    /// Drop a recorded whole-account limit that [`Self::limit_reach`] tells is one locked mode's
    /// (2.0.45 recorded those too): the mode check alone holds that mode back.
    pub fn settle_recorded_limit(&mut self, now_ms: i64) {
        let Some(until) = self.quota_limited_until_ms.filter(|&t| t > now_ms) else {
            return;
        };
        let scope = self.quota_limited_scope.unwrap_or(QuotaScope::Query);
        if let Some(LimitReach::Mode(_)) = self.limit_reach(scope, Some(until), now_ms) {
            self.clear_quota_hit();
        }
    }

    /// The future times until which the whole account is used up: 100% 5-hour / weekly windows
    /// and the spent budget. Empty when at most single modes are locked — those hold back only
    /// their own mode ([`Self::active_pre_send_limit`]).
    fn account_resets(&self, now_ms: i64) -> impl Iterator<Item = i64> {
        let used_up = |w: &Option<UsageWindow>| {
            w.as_ref()
                .filter(|w| w.percent_used.is_exhausted())
                .and_then(|w| w.reset_at_ms)
        };
        // With modes locked and budget left, `refill_at_ms` is about those modes.
        let budget = self
            .refill_at_ms
            .filter(|_| self.budget_warning == BudgetWarningLevel::Exhausted || self.disabled_modes.is_empty());
        [used_up(&self.five_hour), used_up(&self.weekly), budget]
            .into_iter()
            .flatten()
            .filter(move |&t| t > now_ms)
    }

    /// Check whether this account is currently known to be quota-limited before sending a turn.
    pub fn active_pre_send_limit(
        &self,
        account_mode: AccountMode,
        requested_mode_category: Option<&str>,
        effort: Effort,
        now_ms: i64,
    ) -> Option<(QuotaScope, Option<i64>)> {
        let five_lim = self
            .five_hour
            .as_ref()
            .filter(|w| w.percent_used.is_exhausted())
            .and_then(|w| w.reset_at_ms.filter(|&t| t > now_ms));
        let weekly_lim = self
            .weekly
            .as_ref()
            .filter(|w| w.percent_used.is_exhausted())
            .and_then(|w| w.reset_at_ms.filter(|&t| t > now_ms));
        match (five_lim, weekly_lim) {
            (Some(a), Some(b)) => return Some((QuotaScope::Query, Some(a.max(b)))),
            (Some(t), None) | (None, Some(t)) => return Some((QuotaScope::Query, Some(t))),
            (None, None) => {}
        }

        if self.budget_warning == BudgetWarningLevel::Exhausted {
            if let Some(reset) = self.refill_at_ms.filter(|&t| t > now_ms) {
                return Some((QuotaScope::Query, Some(reset)));
            }
        }

        let requested_level = effort.web_level().map(|(name, _)| name);
        for m in &self.disabled_modes {
            if !mode_host_matches(m, account_mode) {
                continue;
            }
            let Some(reset_ts) = m
                .refill_at_ms
                .filter(|&t| t > now_ms)
                .or_else(|| self.refill_at_ms.filter(|&t| t > now_ms))
            else {
                continue;
            };
            let cat_match = match requested_mode_category {
                Some(cat) => m.mode_category == cat,
                None => matches!(
                    m.mode_category.as_str(),
                    "" | "MODE_CATEGORY_AUTO" | "MODE_CATEGORY_UNSPECIFIED"
                ),
            };
            if !cat_match {
                continue;
            }
            let level_blocked = if m.disabled_thinking_levels.is_empty() {
                true
            } else {
                requested_level
                    .is_some_and(|lvl| m.disabled_thinking_levels.iter().any(|d| d == lvl))
            };
            if level_blocked {
                let scope = if account_mode == AccountMode::Agent {
                    QuotaScope::Agent
                } else {
                    QuotaScope::Query
                };
                return Some((scope, Some(reset_ts)));
            }
        }

        if let Some(until) = self.quota_limited_until_ms.filter(|&t| t > now_ms) {
            let scope = self.quota_limited_scope.unwrap_or(QuotaScope::Query);
            if !(scope == QuotaScope::Agent && account_mode == AccountMode::Chat) {
                return Some((scope, Some(until)));
            }
        }

        None
    }

    pub fn is_stale(&self, now_ms: i64) -> bool {
        self.fetched_at_ms <= 0 || now_ms.saturating_sub(self.fetched_at_ms) >= GEMINI_USAGE_STALE_MS
    }

    pub fn has_measurements(&self) -> bool {
        self.five_hour.is_some() || self.weekly.is_some() || self.daily_remaining.is_some()
    }

    /// Restore only the portions of [`AccountUsage`] that failed to refresh (`!query_ok` and/or
    /// `!mode_quota_ok`). When `mode_quota_ok` is `true`, `prev`'s `disabled_modes`, `refill_at_ms`,
    /// and `budget_warning` are never revived.
    pub fn merge_from_previous_parts(
        &mut self,
        prev: &AccountUsage,
        query_ok: bool,
        mode_quota_ok: bool,
    ) {
        if !query_ok {
            self.five_hour = prev.five_hour.clone();
            self.weekly = prev.weekly.clone();
            self.daily_remaining = prev.daily_remaining;
            if self.subscription_tier.is_none() {
                self.subscription_tier = prev.subscription_tier.clone();
            }
            if prev.fetched_at_ms > 0 {
                self.fetched_at_ms = prev.fetched_at_ms;
            }
        }
        if !mode_quota_ok {
            self.disabled_modes = prev.disabled_modes.clone();
            self.refill_at_ms = prev.refill_at_ms;
            self.budget_warning = prev.budget_warning;
        }
        if !(query_ok && mode_quota_ok) && self.quota_limited_until_ms.is_none() {
            self.quota_limited_until_ms = prev.quota_limited_until_ms;
            self.quota_limited_scope = prev.quota_limited_scope;
            self.quota_recorded_at_ms = prev.quota_recorded_at_ms;
        }
    }

    /// Keep `stored`'s unresolved-limit mark unless this update sets its own (newer) one. The
    /// mark is not a measurement, so only the registry copy on disk (never a turn-start
    /// snapshot, which may predate a user toggle) is carried over.
    pub fn carry_unresolved_limit_from(&mut self, stored: &AccountUsage) {
        if self.unresolved_limit_at_ms.is_none() {
            self.unresolved_limit_at_ms = stored.unresolved_limit_at_ms;
            self.unresolved_limit_signal = stored.unresolved_limit_signal.clone();
        }
    }

    /// When this refresh carries an error and no measurements, restore prior measurements and
    /// their `fetched_at_ms` timestamp from `prev`.
    pub fn merge_from_previous(&mut self, prev: &AccountUsage) {
        if !self.has_measurements() && self.last_error.is_some() {
            self.merge_from_previous_parts(prev, false, false);
        }
    }
}

fn format_pct_ko(pct: UsagePct) -> String {
    let bps = pct.bps();
    if bps.is_multiple_of(100) {
        format!("{}%", bps / 100)
    } else if bps.is_multiple_of(10) {
        format!("{}.{}%", bps / 100, (bps % 100) / 10)
    } else {
        format!("{}.{:02}%", bps / 100, bps % 100)
    }
}

fn format_thinking_level_short(name: &str) -> String {
    match name {
        "THINKING_LEVEL_STANDARD" => "low".to_string(),
        "THINKING_LEVEL_MEDIUM" => "medium".to_string(),
        "THINKING_LEVEL_EXTENDED" => "high".to_string(),
        "THINKING_LEVEL_DEEP_THINK" => "Deep Think".to_string(),
        other => other
            .strip_prefix("THINKING_LEVEL_")
            .unwrap_or(other)
            .to_ascii_lowercase()
            .replace('_', " "),
    }
}

/// Format a reset timestamp in local time (`MM-DD HH:MM`) with a Korean relative suffix.
pub fn format_reset_time_ko(reset_at_ms: i64, now_ms: i64) -> String {
    let diff_ms = reset_at_ms.saturating_sub(now_ms);
    let tail = if diff_ms <= 0 {
        "곧 초기화".to_string()
    } else {
        let total_mins = (diff_ms / 60_000).max(1);
        let days = total_mins / (60 * 24);
        let hours = (total_mins % (60 * 24)) / 60;
        let mins = total_mins % 60;
        if days > 0 {
            format!("{days}일 {hours}시간 뒤")
        } else if hours > 0 {
            format!("{hours}시간 {mins}분 뒤")
        } else {
            format!("{mins}분 뒤")
        }
    };
    match DateTime::from_timestamp_millis(reset_at_ms) {
        Some(dt) => {
            let local = dt.with_timezone(&Local).format("%m-%d %H:%M");
            format!("{local} ({tail})")
        }
        None => tail,
    }
}

/// Format remaining time until reset using the exact same Korean phrasing as the GUI pool cards.
pub fn format_reset_remaining_ko(reset_at_ms: i64, now_ms: i64) -> String {
    let diff_ms = reset_at_ms.saturating_sub(now_ms);
    if diff_ms <= 0 {
        return "곧 초기화".to_string();
    }
    let total_mins = (diff_ms / 60_000).max(1);
    let days = total_mins / (60 * 24);
    let hours = (total_mins % (60 * 24)) / 60;
    let mins = total_mins % 60;
    if days > 0 {
        format!("{days}일 {hours}시간 후 초기화")
    } else if hours > 0 {
        format!("{hours}시간 {mins}분 후 초기화")
    } else {
        format!("{mins}분 후 초기화")
    }
}

/// Format a short Korean quota-reached badge with optional reset time.
pub fn format_quota_reached_ko(scope: QuotaScope, reset_at_ms: Option<i64>, now_ms: i64) -> String {
    let prefix = match scope {
        QuotaScope::Query => "한도 도달",
        QuotaScope::Agent => "에이전트(Remy) 한도 도달",
    };
    match reset_at_ms {
        Some(ts) => format!("{prefix} · {}", format_reset_time_ko(ts, now_ms)),
        None => prefix.to_string(),
    }
}

/// Summarize currently disabled modes (tier label, thinking levels, and refill time) on one line,
/// filtering out entries whose effective refill timestamp has already expired (`<= now_ms`).
pub fn format_disabled_modes_ko(
    modes: &[DisabledModeInfo],
    fallback_refill_ms: Option<i64>,
    now_ms: i64,
) -> Option<String> {
    if modes.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(modes.len());
    for m in modes {
        let effective_refill = m.refill_at_ms.or(fallback_refill_ms);
        if effective_refill.is_some_and(|ts| ts <= now_ms) {
            continue;
        }
        let mut item = mode_category_label(&m.mode_category)
            .unwrap_or_else(|| m.mode_category.clone());
        if !m.disabled_thinking_levels.is_empty() {
            let lvls: Vec<String> = m
                .disabled_thinking_levels
                .iter()
                .map(String::as_str)
                .map(format_thinking_level_short)
                .collect();
            let _ = write!(item, "({})", lvls.join("/"));
        }
        let has_agent = m.hosts.iter().any(|h| h == "agent");
        let has_chat = m.hosts.iter().any(|h| h == "chat");
        if has_agent && !has_chat {
            item.push_str("[에이전트]");
        } else if has_chat && !has_agent {
            item.push_str("[채팅]");
        }
        if let Some(ts) = effective_refill {
            let _ = write!(item, " {}", format_reset_time_ko(ts, now_ms));
        }
        parts.push(item);
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!("잠긴 모드: {}", parts.join(", ")))
}

/// Format a concise Korean notice when `VxUbXb` reports [`BudgetWarningLevel::Exhausted`] with
/// a future `refill_at_ms`. Returns `None` once expired or not exhausted.
pub fn format_budget_exhausted_ko(usage: &AccountUsage, now_ms: i64) -> Option<String> {
    if usage.budget_warning != BudgetWarningLevel::Exhausted {
        return None;
    }
    let ts = usage.refill_at_ms.filter(|&t| t > now_ms)?;
    Some(format!("전체 한도 도달 · {}", format_reset_time_ko(ts, now_ms)))
}

/// Korean notice for an account that auto-selection currently tries after the healthy ones
/// (unresolved post-send limit, see [`AccountUsage::has_unresolved_limit`]): when it was seen,
/// its cause, and how the user brings it back. `None` once resolved.
pub fn format_unresolved_limit_ko(usage: &AccountUsage, now_ms: i64) -> Option<String> {
    if !usage.has_unresolved_limit(now_ms) {
        return None;
    }
    let at = usage.unresolved_limit_at_ms?;
    let when = DateTime::from_timestamp_millis(at)
        .map(|dt| dt.with_timezone(&Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "시각 미상".to_string());
    let cause = match usage
        .unresolved_limit_signal
        .as_ref()
        .unwrap_or(&UnresolvedLimitSignal::Unknown)
    {
        UnresolvedLimitSignal::DailyZero => "일일 남음 0회".to_string(),
        UnresolvedLimitSignal::FiveHour => "5시간 한도 소진".to_string(),
        UnresolvedLimitSignal::Weekly => "주간 한도 소진".to_string(),
        UnresolvedLimitSignal::Mode(cat) => format!(
            "{} 모드 잠김",
            mode_category_label(cat).unwrap_or_else(|| cat.clone())
        ),
        UnresolvedLimitSignal::Unknown => "원인 미확인(시각 없는 한도·429)".to_string(),
    };
    Some(format!(
        "자동 선택에서 뒤로 밀림 · {when} · {cause} · 끄고 켜면 풀림"
    ))
}

/// Concise one-line Korean usage summary for CLI `accounts list` / `accounts usage`.
pub fn format_usage_summary_ko(usage: &AccountUsage, now_ms: i64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(w) = &usage.five_hour {
        let mut s = format!("5시간 {}", format_pct_ko(w.percent_used));
        if let Some(ts) = w.reset_at_ms {
            let _ = write!(s, " ({})", format_reset_remaining_ko(ts, now_ms));
        }
        parts.push(s);
    }
    if let Some(w) = &usage.weekly {
        let mut s = format!("주간 {}", format_pct_ko(w.percent_used));
        if let Some(ts) = w.reset_at_ms {
            let _ = write!(s, " ({})", format_reset_remaining_ko(ts, now_ms));
        }
        parts.push(s);
    }
    if let Some(rem) = usage.daily_remaining {
        parts.push(format!("일일 남음 {rem}회"));
    }
    if let Some(disabled) = format_disabled_modes_ko(&usage.disabled_modes, usage.refill_at_ms, now_ms)
    {
        parts.push(disabled);
    } else if let Some(exhausted) = format_budget_exhausted_ko(usage, now_ms) {
        parts.push(exhausted);
    }
    if let Some(until) = usage.quota_limited_until_ms.filter(|&t| t > now_ms) {
        let scope = usage.quota_limited_scope.unwrap_or(QuotaScope::Query);
        parts.push(format_quota_reached_ko(scope, Some(until), now_ms));
    }
    if let Some(mark) = format_unresolved_limit_ko(usage, now_ms) {
        parts.push(mark);
    }
    if let Some(dt) = (usage.fetched_at_ms > 0)
        .then(|| DateTime::from_timestamp_millis(usage.fetched_at_ms))
        .flatten()
    {
        let local = dt.with_timezone(&Local).format("%m-%d %H:%M");
        parts.push(format!("확인 {local}"));
    }
    if let Some(err) = usage.last_error.as_deref().filter(|s| !s.trim().is_empty()) {
        parts.push(format!("오류: {err}"));
    }
    if parts.is_empty() {
        "사용량 미확인".to_string()
    } else {
        parts.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_pct_conversions_and_json_roundtrip() {
        assert_eq!(UsagePct::from_ratio(0.01), Some(UsagePct::from_bps(100)));
        assert_eq!(UsagePct::from_ratio(7.2813e-4), Some(UsagePct::from_bps(7)));
        assert_eq!(UsagePct::from_ratio(1.0), Some(UsagePct::FULL));
        assert_eq!(UsagePct::from_ratio(1.5), Some(UsagePct::FULL));
        assert_eq!(UsagePct::from_ratio(-0.01), None);
        assert_eq!(UsagePct::from_ratio(f64::NAN), None);
        assert_eq!(UsagePct::from_ratio(f64::INFINITY), None);

        let p = UsagePct::from_ratio(7.2813e-4).unwrap();
        assert!((p.as_f64() - 0.07).abs() < 1e-9);
        assert!((p.as_f32() - 0.07).abs() < 1e-6);
        assert_eq!(p.rounded_whole(), 0);
        assert!(!p.is_exhausted());

        assert_eq!(UsagePct::from_bps(49).rounded_whole(), 0);
        assert_eq!(UsagePct::from_bps(50).rounded_whole(), 1);
        assert_eq!(UsagePct::FULL.rounded_whole(), 100);
        assert!(UsagePct::FULL.is_exhausted());

        let json_str = serde_json::to_string(&p).unwrap();
        assert_eq!(json_str, "0.07");
        let back: UsagePct = serde_json::from_str(&json_str).unwrap();
        assert_eq!(back, p);

        assert_eq!(serde_json::from_str::<UsagePct>("50").unwrap(), UsagePct::from_bps(5_000));
        assert!(serde_json::from_str::<UsagePct>("-1").is_err());
        assert!(serde_json::from_str::<UsagePct>("-0.5").is_err());
        assert!(serde_json::from_str::<UsagePct>("\"10\"").is_err());
    }

    #[test]
    fn parse_usage_query_response_handles_all_pools_and_errors() {
        let body = r#")]}'
[{"data":{"viewer":{"if_can_see_usage_limits":{"rpcs":{"getUsageInfo":{
    "subscriptionTier":"AI_ULTRA",
    "pools":[
        {"poolType":"GXU_FIVE_HOURLY","percentageUsed":0.01,"remainingCredits":"990","gxu":{"windowRefreshesAt":"2026-12-16T05:00:00Z"}},
        {"poolType":"GXU_WEEKLY","percentageUsed":7.2813E-4,"remainingCredits":24982,"gxu":{"windowRefreshesAt":"2026-12-22T00:00:00Z"}},
        {"poolType":"BOUNDED_CAP_DAILY","remainingCredits":"42"}
    ]
}}}}}}]"#;
        let parsed = parse_usage_query_response(body).unwrap();
        assert_eq!(parsed.subscription_tier.as_deref(), Some("AI_ULTRA"));
        let fh = parsed.five_hour.unwrap();
        assert_eq!(fh.percent_used, UsagePct::from_bps(100));
        assert_eq!(fh.remaining_credits, Some(990));
        assert_eq!(
            fh.reset_at_ms,
            Some(DateTime::parse_from_rfc3339("2026-12-16T05:00:00Z").unwrap().timestamp_millis())
        );
        let wk = parsed.weekly.unwrap();
        assert_eq!(wk.percent_used, UsagePct::from_bps(7));
        assert_eq!(wk.remaining_credits, Some(24_982));
        assert_eq!(parsed.daily_remaining, Some(42));

        // Direct object root without array wrapper also works.
        let obj_body = r#"{"data":{"viewer":{"if_can_see_usage_limits":{"rpcs":{"getUsageInfo":{"pools":[{"poolType":"BOUNDED_CAP_DAILY","remainingCredits":7}]}}}}}}"#;
        assert_eq!(parse_usage_query_response(obj_body).unwrap().daily_remaining, Some(7));

        // GraphQL errors fail explicitly without leaking upstream error text.
        let err_body = r#"{"errors":[{"message":"secret-leak"}],"data":null}"#;
        let err = parse_usage_query_response(err_body).unwrap_err();
        assert!(err.starts_with("사용량을 읽지 못함("), "{err}");
        assert!(!err.contains("secret-leak"), "{err}");

        // Missing getUsageInfo, negative percentageUsed, invalid timestamp, empty pools -> explicit failure.
        let bad_ts = json!({
            "data": {
                "viewer": {
                    "if_can_see_usage_limits": {
                        "rpcs": {
                            "getUsageInfo": {
                                "pools": [{
                                    "poolType": "GXU_FIVE_HOURLY",
                                    "percentageUsed": 0.1,
                                    "gxu": { "windowRefreshesAt": "not-a-date" }
                                }]
                            }
                        }
                    }
                }
            }
        })
        .to_string();
        for bad in [
            "not json",
            "[]",
            r#"{"data":{}}"#,
            r#"{"data":{"viewer":{"if_can_see_usage_limits":{"rpcs":{"getUsageInfo":{"pools":[]}}}}}}"#,
            r#"{"data":{"viewer":{"if_can_see_usage_limits":{"rpcs":{"getUsageInfo":{"pools":[{"poolType":"GXU_FIVE_HOURLY","percentageUsed":-0.1}]}}}}}}"#,
            bad_ts.as_str(),
            r#"{"data":{"viewer":{"if_can_see_usage_limits":{"rpcs":{"getUsageInfo":{"pools":[{"poolType":"BOUNDED_CAP_DAILY"}]}}}}}}"#,
        ] {
            let e = parse_usage_query_response(bad).unwrap_err();
            assert!(e.starts_with("사용량을 읽지 못함("), "{bad} -> {e}");
        }
        let bad_ts_err = parse_usage_query_response(&bad_ts).unwrap_err();
        assert!(bad_ts_err.contains("windowRefreshesAt"), "{bad_ts_err}");

        let req_body = usage_query_body("sig-123");
        assert_eq!(req_body["querySignature"], "sig-123");
        assert_eq!(req_body["variables"]["includeUsageLimits"], true);
    }

    #[test]
    fn parse_usage_query_signature_from_bundle_and_preload() {
        let sig = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789+/==";
        let bundle1 = format!(
            r#"const q1={{id:"OTHER_SIGNATURE_00000000000000000000",metadata:{{}},name:"OtherQuery"}};const q2={{id:`{sig}`,metadata:{{}},name:`UsagePageQuery`}};"#
        );
        assert_eq!(parse_usage_query_signature_from_text(&bundle1).as_deref(), Some(sig));

        let bundle2 = format!(
            r#"var x={{name:'UsagePageQuery',metadata:{{foo:1}},id:'{sig}'}};"#
        );
        assert_eq!(parse_usage_query_signature_from_text(&bundle2).as_deref(), Some(sig));

        let preload = r#"{"preload":[{"id":"usage:0","querySignature":"AbCdEfGhIjKlMnOpQrStUvWxYz012345\u003d\u003d"}]}"#;
        assert_eq!(
            parse_usage_query_signature_from_text(preload).as_deref(),
            Some("AbCdEfGhIjKlMnOpQrStUvWxYz012345==")
        );

        let escaped_preload = r#"\"id\":\"usage:0\",\"querySignature\":\"AbCdEfGhIjKlMnOpQrStUvWxYz012345\\u003d\\u003d\""#;
        assert_eq!(
            parse_usage_query_signature_from_text(escaped_preload).as_deref(),
            Some("AbCdEfGhIjKlMnOpQrStUvWxYz012345==")
        );

        assert_eq!(parse_usage_query_signature_from_text("<html>no query</html>"), None);
        assert_eq!(
            parse_usage_query_signature_from_text(r#"{id:"short",name:"UsagePageQuery"}"#),
            None
        );
    }

    #[test]
    fn parse_usage_query_signature_decodes_plus_slash_and_escaped_slash_like_js() {
        let expected = "AbCdEfGhIjKlMnOpQrStUv+Wx/Yz/012345==";
        let preload_escapes = r#"{"preload":[{"id":"usage:0","querySignature":"AbCdEfGhIjKlMnOpQrStUv\u002bWx\u002fYz\/012345\u003d\u003D"}]}"#;
        assert_eq!(
            parse_usage_query_signature_from_text(preload_escapes).as_deref(),
            Some(expected)
        );

        let preload_sig_first = r#"{\"querySignature\":\"AbCdEfGhIjKlMnOpQrStUv\\u002BWx\\u002FYz\\/012345\\u003d\\u003d\",\"id\":\"usage:0\"}"#;
        assert_eq!(
            parse_usage_query_signature_from_text(preload_sig_first).as_deref(),
            Some(expected)
        );

        let bundle_escapes = r#"const q={id:"AbCdEfGhIjKlMnOpQrStUv\u002bWx\u002fYz\/012345\u003d\u003d",name:"UsagePageQuery"};"#;
        assert_eq!(
            parse_usage_query_signature_from_text(bundle_escapes).as_deref(),
            Some(expected)
        );

        // Unknown escape sequence (e.g., space \u0020) must still be rejected.
        let invalid_escape = r#"{"preload":[{"id":"usage:0","querySignature":"AbCdEfGhIjKlMnOpQrStUv\u0020Wx012345=="}]}"#;
        assert_eq!(parse_usage_query_signature_from_text(invalid_escape), None);
    }

    #[test]
    fn parse_islands_bundle_url_validates_strictly() {
        let valid = format!(
            r#"<script src="{ISLANDS_ASSET_PREFIX}islands-AbC_123-xyz.js" defer></script>"#
        );
        assert_eq!(
            parse_islands_bundle_url(&valid).as_deref(),
            Some("https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-AbC_123-xyz.js")
        );

        for evil in [
            r#"<script src="https://evil.example/bg3/boq-bard-web/islands/assets/islands-abc.js"></script>"#,
            r#"<script src="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/../islands-abc.js"></script>"#,
            r#"<script src="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-abc.js?x=1"></script>"#,
            r#"<script src="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-abc.js/../../x"></script>"#,
            r#"<script src="https://evil.example/https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-abc.js"></script>"#,
            r#"<script src="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-.js"></script>"#,
        ] {
            assert_eq!(parse_islands_bundle_url(evil), None, "{evil}");
        }
    }

    #[test]
    fn parse_vxubxb_response_handles_empty_disabled_modes_and_errors() {
        let wrap = |inner: &str| {
            let line = json!([["wrb.fr", VXUBXB_RPC_ID, inner, null, null, null, "generic"]]).to_string();
            format!(")]}}'\n\n{}\n{line}\n", line.len())
        };

        // Empty array state.
        let empty = parse_vxubxb_response(&wrap("[]")).unwrap();
        assert!(empty.disabled_modes.is_empty());
        assert_eq!(empty.refill_at_ms, None);
        assert_eq!(empty.budget_warning, BudgetWarningLevel::Unspecified);

        // Disabled mode + [secs, nanos] refillAt + Exhausted (3); free-form reason text ignored.
        let inner = json!([
            [
                [3, [3], "secret free-form reason", [1, 2], [1_766_000_000, 500_000_000]],
                [0, [], "skip zero", [1], null]
            ],
            null,
            null,
            3,
            [1_766_003_600, 0]
        ])
        .to_string();
        let parsed = parse_vxubxb_response(&wrap(&inner)).unwrap();
        assert_eq!(parsed.budget_warning, BudgetWarningLevel::Exhausted);
        assert_eq!(parsed.refill_at_ms, Some(1_766_003_600_000));
        assert_eq!(parsed.disabled_modes.len(), 1);
        assert_eq!(parsed.disabled_modes[0].mode_category, "MODE_CATEGORY_PRO");
        assert_eq!(
            parsed.disabled_modes[0].disabled_thinking_levels,
            vec!["THINKING_LEVEL_DEEP_THINK"]
        );
        assert_eq!(parsed.disabled_modes[0].hosts, vec!["chat", "agent"]);
        assert_eq!(parsed.disabled_modes[0].refill_at_ms, Some(1_766_000_000_500));
        assert!(!format!("{parsed:?}").contains("secret free-form reason"));

        // Invalid payload or missing VxUbXb entry fails explicitly.
        assert!(parse_vxubxb_response(&wrap("{}")).is_err());
        assert!(parse_vxubxb_response(")]}'\n[[\"er\",null]]").is_err());
    }

    #[test]
    fn active_pre_send_limit_covers_windows_budget_disabled_modes_and_recorded_hits() {
        let now = 1_766_000_000_000i64;
        let future_5h = now + 3_600_000;
        let future_wk = now + 86_400_000;
        let past = now - 60_000;

        // 5h 100% future blocks; past does not.
        let mut u = AccountUsage {
            five_hour: Some(UsageWindow {
                percent_used: UsagePct::FULL,
                remaining_credits: Some(0),
                reset_at_ms: Some(future_5h),
            }),
            ..AccountUsage::default()
        };
        assert_eq!(
            u.active_pre_send_limit(AccountMode::Agent, None, Effort::Auto, now),
            Some((QuotaScope::Query, Some(future_5h)))
        );
        u.five_hour.as_mut().unwrap().reset_at_ms = Some(past);
        assert_eq!(u.active_pre_send_limit(AccountMode::Agent, None, Effort::Auto, now), None);

        // Both 5h and weekly 100% -> later reset timestamp wins.
        u.five_hour.as_mut().unwrap().reset_at_ms = Some(future_5h);
        u.weekly = Some(UsageWindow {
            percent_used: UsagePct::FULL,
            remaining_credits: Some(0),
            reset_at_ms: Some(future_wk),
        });
        assert_eq!(
            u.active_pre_send_limit(AccountMode::Chat, None, Effort::Auto, now),
            Some((QuotaScope::Query, Some(future_wk)))
        );

        // BudgetWarningLevel::Exhausted with future refill.
        let exhausted = AccountUsage {
            budget_warning: BudgetWarningLevel::Exhausted,
            refill_at_ms: Some(future_5h),
            ..AccountUsage::default()
        };
        assert_eq!(
            exhausted.active_pre_send_limit(AccountMode::Agent, None, Effort::Auto, now),
            Some((QuotaScope::Query, Some(future_5h)))
        );

        // Disabled mode filtered by host, category, and thinking level.
        let mode_limited = AccountUsage {
            disabled_modes: vec![DisabledModeInfo {
                mode_category: "MODE_CATEGORY_PRO".into(),
                disabled_thinking_levels: vec!["THINKING_LEVEL_DEEP_THINK".into()],
                hosts: vec!["agent".into()],
                refill_at_ms: Some(future_5h),
            }],
            ..AccountUsage::default()
        };
        assert_eq!(
            mode_limited.active_pre_send_limit(
                AccountMode::Agent,
                Some("MODE_CATEGORY_PRO"),
                Effort::DeepThink,
                now
            ),
            Some((QuotaScope::Agent, Some(future_5h)))
        );
        // Different effort, different mode category, or chat host are not blocked.
        assert_eq!(
            mode_limited.active_pre_send_limit(
                AccountMode::Agent,
                Some("MODE_CATEGORY_PRO"),
                Effort::Extended,
                now
            ),
            None
        );
        assert_eq!(
            mode_limited.active_pre_send_limit(
                AccountMode::Agent,
                Some("MODE_CATEGORY_FAST"),
                Effort::DeepThink,
                now
            ),
            None
        );
        assert_eq!(
            mode_limited.active_pre_send_limit(
                AccountMode::Chat,
                Some("MODE_CATEGORY_PRO"),
                Effort::DeepThink,
                now
            ),
            None
        );

        // Recorded quota hit: future Agent hit blocks Agent only; past hit expires.
        let mut hit = AccountUsage::default();
        hit.record_quota_hit(QuotaScope::Agent, Some(future_5h));
        assert_eq!(
            hit.active_pre_send_limit(AccountMode::Agent, None, Effort::Auto, now),
            Some((QuotaScope::Agent, Some(future_5h)))
        );
        assert_eq!(
            hit.active_pre_send_limit(AccountMode::Chat, None, Effort::Auto, now),
            None
        );
        hit.record_quota_hit(QuotaScope::Agent, Some(past));
        assert_eq!(
            hit.active_pre_send_limit(AccountMode::Agent, None, Effort::Auto, now),
            None
        );
    }

    #[test]
    fn account_usage_json_roundtrip_and_legacy_compat() {
        let now = 1_766_000_000_000i64;
        let mut usage = AccountUsage::default();
        usage.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_ratio(0.1234).unwrap(),
                    remaining_credits: Some(800),
                    reset_at_ms: Some(now + 7_200_000),
                }),
                weekly: Some(UsageWindow {
                    percent_used: UsagePct::from_ratio(0.00072813).unwrap(),
                    remaining_credits: None,
                    reset_at_ms: Some(now + 172_800_000),
                }),
                daily_remaining: Some(15),
                subscription_tier: Some("AI_PRO".into()),
            },
            now,
        );
        let serialized = serde_json::to_string(&usage).unwrap();
        assert!(serialized.contains("12.34"), "{serialized}");
        assert!(serialized.contains("0.07"), "{serialized}");
        let back: AccountUsage = serde_json::from_str(&serialized).unwrap();
        assert_eq!(back, usage);

        // Minimal legacy/empty JSON object deserializes cleanly with defaults.
        let minimal: AccountUsage = serde_json::from_str("{}").unwrap();
        assert_eq!(minimal, AccountUsage::default());
        assert!(minimal.is_stale(now));
        assert!(!usage.is_stale(now + GEMINI_USAGE_STALE_MS - 1));
        assert!(usage.is_stale(now + GEMINI_USAGE_STALE_MS));

        // Formatters emit Korean text without panicking.
        assert_eq!(QuotaScope::Query.as_str(), "query");
        assert_eq!(QuotaScope::Agent.as_str(), "agent");
        assert_eq!(QuotaScope::Query.label_ko(), "일반 쿼리");
        assert_eq!(QuotaScope::Agent.label_ko(), "에이전트(Remy)");
        assert_eq!(format_reset_remaining_ko(now - 1, now), "곧 초기화");
        assert_eq!(format_reset_remaining_ko(now + 90 * 60_000, now), "1시간 30분 후 초기화");
        assert_eq!(format_quota_reached_ko(QuotaScope::Query, None, now), "한도 도달");
        assert_eq!(
            format_quota_reached_ko(QuotaScope::Agent, None, now),
            "에이전트(Remy) 한도 도달"
        );
        let summary = format_usage_summary_ko(&usage, now);
        assert!(summary.contains("5시간 12.34%"), "{summary}");
        assert!(summary.contains("주간 0.07%"), "{summary}");
        assert!(summary.contains("일일 남음 15회"), "{summary}");

        // merge_from_previous restores measurements and fetched_at_ms on error-only refresh.
        let mut failed = AccountUsage::default();
        failed.apply_query_err("사용량을 읽지 못함(JSON 응답 형식 오류)".into());
        failed.merge_from_previous(&usage);
        assert_eq!(failed.five_hour, usage.five_hour);
        assert_eq!(failed.fetched_at_ms, now);
        assert!(failed.last_error.is_some());

        // resolve_reset_at_ms only uses actual exhaustion signals (disabled_modes -> refill_at_ms
        // -> 100%-exhausted windows), never guessing from non-exhausted windows or prior hits.
        let mut u = AccountUsage {
            five_hour: Some(UsageWindow {
                percent_used: UsagePct::from_bps(500),
                remaining_credits: None,
                reset_at_ms: Some(now + 10_000),
            }),
            weekly: Some(UsageWindow {
                percent_used: UsagePct::from_bps(1_000),
                remaining_credits: None,
                reset_at_ms: Some(now + 90_000),
            }),
            ..AccountUsage::default()
        };
        assert_eq!(u.resolve_reset_at_ms(QuotaScope::Query, now), None);
        assert_eq!(u.resolve_reset_at_ms(QuotaScope::Agent, now), None);
        // Prior recorded quota hit must not be guessed back by resolve_reset_at_ms.
        u.record_quota_hit_at(QuotaScope::Query, Some(now + 30_000), now);
        assert_eq!(u.quota_recorded_at_ms, Some(now));
        assert_eq!(u.resolve_reset_at_ms(QuotaScope::Query, now), None);
        // Passing None clears all three quota-hit fields.
        u.record_quota_hit_at(QuotaScope::Query, None, now + 1);
        assert_eq!(u.quota_limited_until_ms, None);
        assert_eq!(u.quota_limited_scope, None);
        assert_eq!(u.quota_recorded_at_ms, None);

        // 100% exhausted 5h / weekly windows return their reset (and max when both exhausted).
        u.five_hour.as_mut().unwrap().percent_used = UsagePct::FULL;
        assert_eq!(u.resolve_reset_at_ms(QuotaScope::Query, now), Some(now + 10_000));
        u.weekly.as_mut().unwrap().percent_used = UsagePct::FULL;
        assert_eq!(u.resolve_reset_at_ms(QuotaScope::Query, now), Some(now + 90_000));

        // disabled_modes (host-matched) > top-level refill_at_ms > exhausted windows.
        u.apply_mode_quota(ParsedModeQuota {
            disabled_modes: vec![DisabledModeInfo {
                mode_category: "MODE_CATEGORY_PRO".into(),
                disabled_thinking_levels: vec![],
                hosts: vec!["agent".into()],
                refill_at_ms: Some(now + 5_000),
            }],
            refill_at_ms: Some(now + 20_000),
            budget_warning: BudgetWarningLevel::Low,
        });
        assert_eq!(u.resolve_reset_at_ms(QuotaScope::Agent, now), Some(now + 5_000));
        assert_eq!(u.resolve_reset_at_ms(QuotaScope::Query, now), Some(now + 20_000));
        u.record_quota_hit_at(QuotaScope::Query, Some(now + 30_000), now);
        u.clear_quota_hit();
        assert_eq!(u.quota_limited_until_ms, None);
        assert_eq!(u.quota_limited_scope, None);
        assert_eq!(u.quota_recorded_at_ms, None);
    }

    #[test]
    fn exhausted_budget_warning_only_blocks_while_refill_is_in_future() {
        let now = 1_766_000_000_000i64;
        let past = now - 60_000;
        let future_5h = now + 3_600_000;
        let future_wk = now + 86_400_000;

        // BudgetWarningLevel::Exhausted whose refill_at_ms already passed must NOT fall back to
        // non-exhausted five_hour / weekly reset timestamps.
        let expired_budget = AccountUsage {
            five_hour: Some(UsageWindow {
                percent_used: UsagePct::from_bps(500),
                remaining_credits: Some(950),
                reset_at_ms: Some(future_5h),
            }),
            weekly: Some(UsageWindow {
                percent_used: UsagePct::from_bps(1_000),
                remaining_credits: Some(9_000),
                reset_at_ms: Some(future_wk),
            }),
            budget_warning: BudgetWarningLevel::Exhausted,
            refill_at_ms: Some(past),
            ..AccountUsage::default()
        };
        assert_eq!(
            expired_budget.active_pre_send_limit(AccountMode::Agent, None, Effort::Auto, now),
            None
        );
        assert_eq!(
            expired_budget.active_pre_send_limit(AccountMode::Chat, None, Effort::Auto, now),
            None
        );

        // Same when refill_at_ms is None.
        let mut no_refill = expired_budget.clone();
        no_refill.refill_at_ms = None;
        assert_eq!(
            no_refill.active_pre_send_limit(AccountMode::Agent, None, Effort::Auto, now),
            None
        );
    }

    #[test]
    fn merge_from_previous_parts_never_revives_fresh_vxubxb_locks() {
        let now = 1_766_000_000_000i64;
        let future = now + 3_600_000;
        let mut prev = AccountUsage {
            five_hour: Some(UsageWindow {
                percent_used: UsagePct::from_bps(2_000),
                remaining_credits: Some(800),
                reset_at_ms: Some(future),
            }),
            disabled_modes: vec![DisabledModeInfo {
                mode_category: "MODE_CATEGORY_PRO".into(),
                disabled_thinking_levels: vec![],
                hosts: vec!["agent".into()],
                refill_at_ms: Some(future),
            }],
            refill_at_ms: Some(future),
            budget_warning: BudgetWarningLevel::Exhausted,
            fetched_at_ms: now - 10_000,
            ..AccountUsage::default()
        };
        prev.record_quota_hit_at(QuotaScope::Agent, Some(future), now - 5_000);

        // Query failed, VxUbXb succeeded (empty/normal) -> keep old five_hour/fetched_at_ms,
        // NEVER revive disabled_modes/refill_at_ms/budget_warning!
        let mut fresh_vx_only = AccountUsage::default();
        fresh_vx_only.apply_mode_quota(ParsedModeQuota::default());
        fresh_vx_only.apply_query_err("사용량을 읽지 못함(시그니처를 찾지 못함)".into());
        fresh_vx_only.merge_from_previous_parts(&prev, false, true);
        assert_eq!(fresh_vx_only.five_hour, prev.five_hour);
        assert_eq!(fresh_vx_only.fetched_at_ms, prev.fetched_at_ms);
        assert!(fresh_vx_only.disabled_modes.is_empty());
        assert_eq!(fresh_vx_only.refill_at_ms, None);
        assert_eq!(fresh_vx_only.budget_warning, BudgetWarningLevel::Unspecified);
        assert_eq!(fresh_vx_only.quota_limited_until_ms, Some(future));

        // Query succeeded, VxUbXb failed -> keep new five_hour/fetched_at_ms, preserve prior
        // disabled_modes/refill_at_ms/budget_warning and quota hit (not cleared).
        let mut fresh_query_only = AccountUsage::default();
        fresh_query_only.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(3_000),
                    remaining_credits: Some(700),
                    reset_at_ms: Some(future),
                }),
                weekly: None,
                daily_remaining: Some(12),
                subscription_tier: None,
            },
            now,
        );
        fresh_query_only.apply_query_err("사용량을 읽지 못함(모드 한도 HTTP 500)".into());
        fresh_query_only.merge_from_previous_parts(&prev, true, false);
        assert_eq!(fresh_query_only.five_hour.as_ref().unwrap().percent_used.bps(), 3_000);
        assert_eq!(fresh_query_only.fetched_at_ms, now);
        assert_eq!(fresh_query_only.disabled_modes, prev.disabled_modes);
        assert_eq!(fresh_query_only.refill_at_ms, Some(future));
        assert_eq!(fresh_query_only.budget_warning, BudgetWarningLevel::Exhausted);
        assert_eq!(fresh_query_only.quota_limited_until_ms, Some(future));
        fresh_query_only.clear_quota_hit_if_healthy(false);
        assert_eq!(fresh_query_only.quota_limited_until_ms, Some(future));

        // Both succeeded and healthy -> clears prior locks and quota hit.
        let mut both_ok = AccountUsage::default();
        both_ok.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(500),
                    remaining_credits: Some(950),
                    reset_at_ms: Some(future),
                }),
                weekly: None,
                daily_remaining: Some(15),
                subscription_tier: None,
            },
            now,
        );
        both_ok.apply_mode_quota(ParsedModeQuota::default());
        both_ok.merge_from_previous_parts(&prev, true, true);
        both_ok.clear_quota_hit_if_healthy(true);
        assert!(both_ok.disabled_modes.is_empty());
        assert_eq!(both_ok.budget_warning, BudgetWarningLevel::Unspecified);
        assert_eq!(both_ok.quota_limited_until_ms, None);
    }

    #[test]
    fn formatters_hide_expired_disabled_modes_and_budget_exhausted_and_show_active_exhausted() {
        let now = 1_766_000_000_000i64;
        let past = now - 60_000;
        let future = now + 3_600_000;

        // Expired disabled modes are filtered out -> None when all expired.
        let expired_modes = vec![
            DisabledModeInfo {
                mode_category: "MODE_CATEGORY_PRO".into(),
                disabled_thinking_levels: vec![],
                hosts: vec!["agent".into()],
                refill_at_ms: Some(past),
            },
            DisabledModeInfo {
                mode_category: "MODE_CATEGORY_ULTRA".into(),
                disabled_thinking_levels: vec![],
                hosts: vec!["chat".into()],
                refill_at_ms: None,
            },
        ];
        assert_eq!(format_disabled_modes_ko(&expired_modes, Some(past), now), None);

        // Mixed expired + active: only active mode remains.
        let mixed_modes = vec![
            DisabledModeInfo {
                mode_category: "MODE_CATEGORY_PRO".into(),
                disabled_thinking_levels: vec![],
                hosts: vec!["agent".into()],
                refill_at_ms: Some(past),
            },
            DisabledModeInfo {
                mode_category: "MODE_CATEGORY_ULTRA".into(),
                disabled_thinking_levels: vec![],
                hosts: vec!["agent".into()],
                refill_at_ms: Some(future),
            },
        ];
        let active_disabled = format_disabled_modes_ko(&mixed_modes, None, now).unwrap();
        assert!(active_disabled.contains("Ultra"), "{active_disabled}");
        assert!(!active_disabled.contains("Pro"), "{active_disabled}");

        // Expired Exhausted budget warning -> hidden in both format_budget_exhausted_ko and summary.
        let mut usage = AccountUsage {
            budget_warning: BudgetWarningLevel::Exhausted,
            refill_at_ms: Some(past),
            disabled_modes: expired_modes,
            fetched_at_ms: now,
            ..AccountUsage::default()
        };
        assert_eq!(format_budget_exhausted_ko(&usage, now), None);
        let expired_summary = format_usage_summary_ko(&usage, now);
        assert!(!expired_summary.contains("잠긴 모드"), "{expired_summary}");
        assert!(!expired_summary.contains("전체 한도 도달"), "{expired_summary}");

        // Active Exhausted with no active disabled_modes -> shown as "전체 한도 도달 · …".
        usage.refill_at_ms = Some(future);
        usage.disabled_modes.clear();
        let badge = format_budget_exhausted_ko(&usage, now).unwrap();
        assert!(badge.starts_with("전체 한도 도달 · "), "{badge}");
        let active_summary = format_usage_summary_ko(&usage, now);
        assert!(active_summary.contains("전체 한도 도달 · "), "{active_summary}");

        // When active disabled_modes exists, format_usage_summary_ko shows disabled modes instead of duplicating.
        usage.disabled_modes = mixed_modes;
        let with_disabled_summary = format_usage_summary_ko(&usage, now);
        assert!(with_disabled_summary.contains("잠긴 모드:"), "{with_disabled_summary}");
        assert!(!with_disabled_summary.contains("전체 한도 도달"), "{with_disabled_summary}");
    }
}
