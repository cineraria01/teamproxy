//! Core `AccountManager`: use-or-lose selection, concurrency slots + overflow queue,
//! Codex single-active-account drain, manual switchover, 401 evidence rule + circuit breaker,
//! quota tracking (Anthropic/Ultra/7d_oi/Codex/Agy/Grok/Cursor), reset-credit ledger,
//! coalesced OAuth token refresh, and quota snapshot persistence.

use crate::byok::{canonical_byok_pathname, path_is_under};
use crate::codex_reset_credits::{
    classify_reset_credit_outcome, is_codex_reset_credit_pending,
    parse_codex_reset_credits_available, within_codex_reset_credit_grace,
    CodexResetCreditsConfig, ResetCreditOutcome, ResetCreditOutcomeKind,
};
use crate::config::{
    disk_is_staler, holds_chain_link, is_token_expiring_soon, normalize_expires_at, now_ms,
    redact_log_line, same_account_identity, AccountConfig, CredentialPair, PersistedTokens,
    PoolKind, TeamProxyConfig,
};
use crate::providers::agy::{
    agy_model_group, refresh_agy_access_token, AgyGroupQuota, AgyGroups, AgyWindow,
};
use crate::providers::anthropic::{model_quota_label, refresh_access_token};
use crate::providers::codex::refresh_codex_access_token;
use crate::providers::cursor::CursorUsage;
use crate::providers::gateway::{effective_route_prefixes, GatewayCreditInfo};
use crate::providers::grok::{
    parse_grok_rate_limit, refresh_grok_access_token, GrokRateLimit, GrokUser,
};
use crate::providers::{RefreshError, RefreshedTokens};
use crate::subscription::{
    cancellation_is_due, normalize_subscription_cancellation, subscription_snapshot,
    SubscriptionCancellation,
};
use chrono::{DateTime, TimeZone, Utc};
use http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::oneshot;
use tracing::{error, info, warn};

pub const QUOTA_RELEASE_MARGIN: f64 = 0.01;
pub const RESTORED_WAIT_CAP_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const CODEX_SESSION_WINDOW_MINUTES: i64 = 5 * 60;
pub const CODEX_WEEKLY_WINDOW_MINUTES: i64 = 7 * 24 * 60;
pub const CODEX_MODEL_UNSUPPORTED_TTL_MS: i64 = 30 * 60 * 1000;
pub const ANTHROPIC_MODEL_NOT_FOUND_TTL_MS: i64 = 6 * 60 * 60 * 1000;
pub const REFRESH_SWEEP_RETRY_MS: i64 = 5 * 60 * 1000;
/// Default `reevalIntervalMs`, and how often an account that spent its measuring attempts
/// (`max_warmup_tries`) without getting a reading is given one more.
const DEFAULT_REEVAL_INTERVAL_MS: i64 = 5 * 60 * 1000;

/// Whether a Claude login has a 5-hour window right now: it has a live reading of one. An idle
/// window (0%, no reset) counts; one whose reset has passed does not. The one rule behind
/// `sessionWindowStated` in the status JSON and every `fiveHourWindow` derived from it.
pub fn session_window_live(utilization: Option<f64>, reset: Option<i64>, now: i64) -> bool {
    utilization.is_some_and(f64::is_finite) && !reset.is_some_and(|r| now >= r)
}

// Keep an over-threshold reading when the new one only dips back into the
// band, so every reader of the stored number (selection, is_usable_view, status)
// stays limited together. A reset that has passed, or moved earlier, is a new
// window. A reset that only moves later is the same window: an idle 5h reset
// slides forward by minutes between polls, and a 1s drift must not release (JS ae43942).
fn hold_utilization(
    previous: Option<f64>,
    next: Option<f64>,
    prev_reset: Option<i64>,
    next_reset: Option<i64>,
    threshold: f64,
    now: i64,
) -> Option<f64> {
    let n = next.filter(|v| v.is_finite())?;
    if prev_reset.is_some_and(|r| r <= now) {
        return Some(n);
    }
    if let (Some(pr), Some(nr)) = (prev_reset, next_reset) {
        if nr < pr {
            return Some(n);
        }
    }
    let floor = threshold - QUOTA_RELEASE_MARGIN;
    if let Some(prev) = previous.filter(|v| v.is_finite()) {
        if prev >= threshold && n >= floor && n < threshold {
            return Some(prev);
        }
    }
    Some(n)
}

/// The `auth-revoked` self-heal candidate: an enabled agy account parked by the 401 evidence rule
/// that still holds a refresh token to prove itself with.
fn is_auth_revoked_agy(a: &LiveAccount) -> bool {
    a.provider == PoolKind::Agy
        && a.enabled
        && a.status == AccountStatus::Error
        && a.error_reason.as_deref() == Some("auth-revoked")
        && a.refresh_token.as_deref().is_some_and(|t| !t.is_empty())
}

fn clear_agy_block(entry: &mut AgyGroupQuota) {
    entry.blocked_until = None;
    entry.blocked_reason = None;
    entry.blocked_set_at = None;
}

/// Record that a block on `entry` is active as of `set_at`, keeping any pre-existing measurement
/// strictly older than `blocked_set_at` even when both happen within the same millisecond.
fn record_agy_block_set_at(entry: &mut AgyGroupQuota, set_at: i64, keep_later: bool) {
    entry.blocked_set_at = if keep_later {
        entry.blocked_set_at.max(Some(set_at))
    } else {
        Some(set_at)
    };
    if let (Some(m), Some(s)) = (entry.measured_at, entry.blocked_set_at) {
        if m >= s {
            entry.measured_at = Some(s.saturating_sub(1));
        }
    }
}

/// Whether a reading of this group carries at least one measured window.
fn agy_group_measured(g: &AgyGroupQuota) -> bool {
    g.five_hour.utilization.is_some() || g.weekly.utilization.is_some()
}

/// The one self-heal rule for an agy group block (fresh reading and restored snapshot alike): the
/// block lifts, whatever its reason, once a reading taken at or after it was set (`measured_at >=
/// blocked_set_at`; a block without `blocked_set_at` predates the field and counts as older)
/// actually measured some window of the group (`measured`, judged on the reading itself, never on
/// values held over from before the block) and shows no live window at or above `floor`.
fn heal_agy_group_block(
    entry: &mut AgyGroupQuota,
    measured: bool,
    floor: f64,
    measured_at: i64,
    now: i64,
) {
    if entry.blocked_until.is_none() || entry.blocked_set_at.is_some_and(|s| measured_at < s) {
        return;
    }
    let windows = [&entry.five_hour, &entry.weekly];
    let live_near = windows.iter().any(|w| {
        w.reset.is_none_or(|r| r > now) && w.utilization.is_some_and(|u| u >= floor)
    });
    if measured && !live_near {
        clear_agy_block(entry);
    }
}

/// Round utilization `0.0..=1.0` to an integer percentage `0..=100` consistent with
/// `switch_threshold`: values strictly below `switch_threshold` never round up to the
/// threshold percentage, and values at or above never round down below it.
pub fn threshold_consistent_pct(util: f64, switch_threshold: f64) -> i64 {
    let clamped = util.clamp(0.0, 1.0);
    let rounded = (clamped * 100.0).round() as i64;
    let thr = switch_threshold.clamp(0.0, 1.0);
    let thr_pct = (thr * 100.0).round() as i64;
    if clamped < thr && rounded >= thr_pct && thr_pct > 0 {
        thr_pct - 1
    } else if clamped >= thr && rounded < thr_pct {
        thr_pct
    } else {
        rounded
    }
}

/// Why no account could be acquired, judged from the live state (not guessed from the answer):
/// the proxy's dead end answers each cause differently instead of one `pool exhausted` 429.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireFailureReason {
    /// Some account could serve the model but every such account is at `maxConcurrent`.
    AllCapped,
    /// Single-active-account (Codex): an account can serve and has room, but the pool is moving
    /// to it and the account it leaves still has requests in flight.
    SwitchDraining,
    /// Every servable account is held only by a short-lived block (`rate_limited_until`,
    /// `capacity_cooldown`): the soonest one lifts in `retry_ms`.
    ShortCooldown { retry_ms: i64 },
    /// Every servable account is blocked by a quota window / quota block.
    QuotaExhausted,
    /// Every enabled account is parked in an auth error (`auth-revoked`, `refresh-failed`, ...).
    AllAuthError,
    /// No account is enabled.
    NoEnabledAccounts,
    /// Every account takes only its own `routePrefixes`, and none of them covers the path.
    NoRoute,
}

/// What an [`AccountManager::acquire_account_for`] request is, besides the model it names.
#[derive(Debug, Clone, Copy)]
pub struct RequestKind<'a> {
    /// Whether its answer carries the account's quota headers.
    pub measures_quota: bool,
    /// Its path (no query), for a pool whose accounts have `routePrefixes`.
    pub path: Option<&'a str>,
}

/// How old (ms) a quota reading may get before it counts as stale, from the config's
/// `quotaMaxAgeMs` (default 15 min): twice the max age, or 30 min when the max age is 0.
/// The one rule the account manager and the GUI's offline cards both use.
pub fn quota_stale_after_ms(quota_max_age_ms: Option<u64>) -> i64 {
    let max_age = quota_max_age_ms.unwrap_or(900_000) as i64;
    if max_age > 0 {
        max_age * 2
    } else {
        30 * 60 * 1000
    }
}

/// `anthropic-ratelimit-unified-<7d_label>-<utilization|reset>` → `(label, field)`, with the
/// label shape the JS reference accepts (`7d_[a-z0-9_]{1,61}`).
fn parse_model_weekly_header(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix("anthropic-ratelimit-unified-")?;
    let (label, field) = if let Some(l) = rest.strip_suffix("-utilization") {
        (l, "utilization")
    } else {
        (rest.strip_suffix("-reset")?, "reset")
    };
    let tail = label.strip_prefix("7d_")?;
    let ok = (1..=61).contains(&tail.len())
        && tail
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    ok.then_some((label, field))
}

/// Fold a fresh Grok meter into the stored one: fields the response carried win, fields it
/// lacked keep their previous value, and the headline utilization is the fuller of the merged
/// requests/tokens meters.
fn merge_grok_rate_limit(prev: Option<&GrokRateLimit>, next: GrokRateLimit) -> GrokRateLimit {
    let Some(prev) = prev else {
        return next;
    };
    let mut merged = GrokRateLimit {
        requests_limit: next.requests_limit.or(prev.requests_limit),
        requests_remaining: next.requests_remaining.or(prev.requests_remaining),
        tokens_limit: next.tokens_limit.or(prev.tokens_limit),
        tokens_remaining: next.tokens_remaining.or(prev.tokens_remaining),
        utilization: None,
        at: next.at.or(prev.at),
    };
    merged.utilization = [
        (merged.requests_limit, merged.requests_remaining),
        (merged.tokens_limit, merged.tokens_remaining),
    ]
    .into_iter()
    .filter_map(|(l, r)| {
        let (l, r) = (l?, r?);
        (l > 0).then(|| (1.0 - r as f64 / l as f64).clamp(0.0, 1.0))
    })
    .reduce(f64::max);
    merged
}

fn parse_iso_ms(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn iso_from_ms(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A refreshed token set under the same rules `config::apply_oauth_tokens` applies to the disk
/// copy: empty optional strings read as absent, and the expiry is normalized to milliseconds.
fn normalized_tokens(tokens: &RefreshedTokens) -> RefreshedTokens {
    let non_empty = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
    RefreshedTokens {
        access_token: tokens.access_token.clone(),
        refresh_token: non_empty(&tokens.refresh_token),
        id_token: non_empty(&tokens.id_token),
        account_id: non_empty(&tokens.account_id),
        email: non_empty(&tokens.email),
        plan_type: non_empty(&tokens.plan_type),
        expires_at: normalize_expires_at(tokens.expires_at),
    }
}

/// The OAuth token set a live account holds right now.
fn live_tokens(a: &LiveAccount) -> RefreshedTokens {
    RefreshedTokens {
        access_token: a.credential.clone(),
        refresh_token: a.refresh_token.clone(),
        id_token: a.id_token.clone(),
        account_id: a.account_id.clone(),
        email: a.email.clone(),
        plan_type: a.plan_type.clone(),
        expires_at: normalize_expires_at(a.expires_at),
    }
}

/// `null` (or a missing field, with `#[serde(default)]`) reads as the type's default, so an older
/// or hand-edited `.quota.json` never fails the whole snapshot.
fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// An optional nested section that fails to parse reads as absent instead of failing the
/// snapshot (the section is re-measured on the next poll).
fn lenient_option<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let v = Option::<Value>::deserialize(d)?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelWeeklyWindow {
    pub utilization: Option<f64>,
    pub reset: Option<i64>,
    pub at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QuotaState {
    pub tokens_limit: Option<i64>,
    pub tokens_remaining: Option<i64>,
    pub requests_limit: Option<i64>,
    pub requests_remaining: Option<i64>,
    pub unified5h: Option<f64>,
    pub unified7d: Option<f64>,
    pub unified5h_reset: Option<i64>,
    pub unified7d_reset: Option<i64>,
    pub unified_status: Option<String>,
    /// What the last answer's headers said about a 5h window (Claude logins only). The status
    /// JSON reports [`session_window_live`] under this name instead.
    pub session_window_stated: Option<bool>,
    pub updated_at: Option<i64>,
    pub codex_usage_at: Option<i64>,
    pub codex_reset_credits: Option<i64>,
    pub codex_reset_credits_at: Option<i64>,
    pub codex_reset_credit_last_at: Option<i64>,
    pub codex_reset_credit_last_outcome: Option<String>,
    #[serde(deserialize_with = "null_default")]
    pub codex_reset_credits_consumed: i64,
    pub codex_reset_credit_reset_at: Option<i64>,
    #[serde(deserialize_with = "null_default")]
    pub model_weekly: HashMap<String, ModelWeeklyWindow>,
    pub resets_at: Option<String>,
    pub tokens_reset: Option<String>,
    pub requests_reset: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_option"
    )]
    pub agy_groups: Option<AgyGroups>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agy_quota_at: Option<i64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_option"
    )]
    pub grok_rate_limit: Option<GrokRateLimit>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_option"
    )]
    pub cursor_usage: Option<CursorUsage>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_option"
    )]
    pub gateway_credit: Option<GatewayCreditInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageStats {
    #[serde(deserialize_with = "null_default")]
    pub total_input_tokens: u64,
    #[serde(deserialize_with = "null_default")]
    pub total_output_tokens: u64,
    #[serde(deserialize_with = "null_default")]
    pub total_requests: u64,
    pub last_used: Option<String>,
}

impl UsageStats {
    fn record_request(&mut self, now: i64) {
        self.total_requests += 1;
        self.last_used = Some(iso_from_ms(now));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountStatus {
    Active,
    Throttled,
    Error,
}

impl AccountStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Throttled => "throttled",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LiveAccount {
    pub id: u64,
    pub config_id: String,
    pub index: usize,
    pub name: String,
    pub account_type: String, // "oauth" | "apikey"
    pub provider: PoolKind,
    pub account_uuid: Option<String>,
    pub credential: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub account_id: Option<String>,
    pub email: Option<String>,
    pub team_id: Option<String>,
    pub plan_type: Option<String>,
    pub project_id: Option<String>,
    pub gateway_preset: Option<String>,
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub http_referer: Option<String>,
    pub x_title: Option<String>,
    /// The paths this account takes, and the only ones (`routePrefixes`; empty in every pool but
    /// Gateway). Read through [`ManagerState::lane`] and [`Self::is_routed`].
    pub route_prefixes: Vec<String>,
    pub expires_at: Option<i64>,
    pub status: AccountStatus,
    pub subscription_disabled: bool,
    pub subscription_cancellation: Option<SubscriptionCancellation>,
    pub error_reason: Option<String>,
    pub error_from_refresh: bool,
    pub error_from_usage_poll: bool,
    pub refresh_retry_at: Option<i64>,
    /// The refresh token the endpoint last called dead: never sent again while the account still
    /// holds it (a new login, import or disk sync brings another one). Not kept across restarts.
    pub refused_refresh_token: Option<String>,
    pub refresh_unhelpful: bool,
    pub auth_suspect_at: Option<i64>,
    pub usage_auth_streak: usize,
    pub last_usage_auth_count_at: i64,
    pub enabled: bool,
    pub priority: Option<i64>,
    pub quota: QuotaState,
    pub usage: UsageStats,
    pub rate_limited_until: Option<i64>,
    pub unsupported_models: HashMap<String, i64>,
    pub capacity_cooldown: HashMap<String, i64>,
    pub capacity_recovered: HashMap<String, i64>,
    pub inflight: usize,
    pub max_concurrent: usize,
    pub warmup_tries: usize,
    /// When the last measuring attempt was sent through this account.
    pub warmup_last_at: i64,
    pub partial_probes: usize,
    pub mw_probes: usize,
    pub mw_probe_at: i64,
    pub remeasure_at: i64,
    pub last_fruitless_probe_at: i64,
    pub last_successful_at: Option<String>,
    /// Unsaved OAuth rotation chain (`None` when settled on disk or never rotated). Single source
    /// of truth shared by `sync_accounts_from_disk` and the server's token persister.
    rotation_chain: Option<TokenRotationChain>,
}

/// One account's OAuth refreshes not yet confirmed on disk.
///
/// Recorded inside `ManagerState` atomically with the credential update in `ensure_token_fresh`,
/// so every disk sync and every persister write judges "ours vs another writer's" against the
/// exact same chain (`holds_chain_link`), with no post-unlock gap.
#[derive(Debug, Clone)]
struct TokenRotationChain {
    /// Our credentials, oldest first: the credential the disk was last seen holding (or the first
    /// refresh started from) and every credential refreshed since.
    links: Vec<CredentialPair>,
    /// The newest refresh: the tokens to write and the disk-lookup identity.
    newest: TokenRefreshEvent,
    /// A refresh landed after the persister took its last [`TokenSavePlan`]: another save round
    /// is needed (and a waiting retry wakes immediately).
    dirty: bool,
}

fn credential_pair(access: &str, refresh: Option<&str>) -> CredentialPair {
    (access.to_string(), refresh.map(str::to_string))
}

/// Snapshot of an account's unsaved OAuth rotation chain for one persister write round
/// ([`AccountManager::take_token_save_plan`]).
#[derive(Debug, Clone)]
pub struct TokenSavePlan {
    pub links: Vec<CredentialPair>,
    pub event: TokenRefreshEvent,
    /// True while the account still holds `event`'s tokens (otherwise another path replaced them
    /// and nothing of ours is left to write).
    pub ours: bool,
}

/// What the server's token persister does after settling one save round
/// ([`AccountManager::settle_token_save`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSaveRound {
    /// Another refresh landed while the round ran: write again.
    Again,
    /// Nothing left to save: the rotation chain has been cleared.
    Done,
}

/// Snapshot returned when acquiring a concurrency slot for a request.
#[derive(Debug, Clone)]
pub struct AcquiredAccount {
    pub id: u64,
    pub config_id: String,
    pub index: usize,
    pub name: String,
    pub account_type: String,
    pub provider: PoolKind,
    pub account_uuid: Option<String>,
    pub account_id: Option<String>,
    pub email: Option<String>,
    pub team_id: Option<String>,
    pub project_id: Option<String>,
    pub gateway_preset: Option<String>,
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub http_referer: Option<String>,
    pub x_title: Option<String>,
    pub credential: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
}

impl From<&LiveAccount> for AcquiredAccount {
    fn from(a: &LiveAccount) -> Self {
        Self {
            id: a.id,
            config_id: a.config_id.clone(),
            index: a.index,
            name: a.name.clone(),
            account_type: a.account_type.clone(),
            provider: a.provider,
            account_uuid: a.account_uuid.clone(),
            account_id: a.account_id.clone(),
            email: a.email.clone(),
            team_id: a.team_id.clone(),
            project_id: a.project_id.clone(),
            gateway_preset: a.gateway_preset.clone(),
            base_url: a.base_url.clone(),
            default_model: a.default_model.clone(),
            http_referer: a.http_referer.clone(),
            x_title: a.x_title.clone(),
            credential: a.credential.clone(),
            refresh_token: a.refresh_token.clone(),
            expires_at: a.expires_at,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SavedManualAccount {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub account_uuid: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SavedAccountQuota {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub account_uuid: Option<String>,
    #[serde(deserialize_with = "null_default")]
    pub name: String,
    #[serde(deserialize_with = "null_default")]
    pub quota: QuotaState,
    pub rate_limited_until: Option<i64>,
    #[serde(deserialize_with = "null_default")]
    pub usage: UsageStats,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QuotaSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_account_uuid: Option<String>,
    pub current_account: Option<String>,
    #[serde(deserialize_with = "lenient_option")]
    pub manual_account: Option<SavedManualAccount>,
    #[serde(deserialize_with = "null_default")]
    pub accounts: Vec<SavedAccountQuota>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_template: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualUseOutcome {
    pub ok: bool,
    pub reason: Option<&'static str>,
    pub account_name: Option<String>,
}

struct Waiter {
    exclude: HashSet<u64>,
    affinity_key: Option<String>,
    model: Option<String>,
    preferred_uuid: Option<String>,
    measures_quota: bool,
    path: Option<String>,
    tx: oneshot::Sender<Option<AcquiredAccount>>,
}

#[derive(Debug, Clone, Default)]
pub struct RefreshEndpoints {
    pub anthropic_token_url: Option<String>,
    pub codex_token_url: Option<String>,
    pub agy_token_url: Option<String>,
    pub agy_client_id: Option<String>,
    pub agy_client_secret: Option<String>,
    pub grok_token_url: Option<String>,
    pub grok_client_id: Option<String>,
}

/// Most failed model names, and most served ones, kept in memory.
const MODEL_FAILURES_MAX: usize = 32;
const MODELS_SERVED_MAX: usize = 64;
/// A model nobody was refused for this long is forgotten.
const MODEL_FAILURE_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// A model the provider refused as unknown, with that answer reaching the caller.
struct ModelFailure {
    model: String,
    /// The model the last such caller asked for; not `model` when that was tried as its fallback.
    requested: String,
    /// `requested` had a configured fallback already, and the caller still got the refusal (a Codex
    /// 400 is never replayed): that fallback is no repair.
    despite_fallback: bool,
    count: u64,
    last_at: i64,
}

/// What callers' model names came to since this server started. In memory only: names, counts and
/// times. Both lists run from oldest to latest.
#[derive(Default)]
struct ModelLog {
    failures: Vec<ModelFailure>,
    served: Vec<String>,
}

impl ModelLog {
    fn note_failure(&mut self, model: &str, requested: &str, despite_fallback: bool, now: i64) {
        if !is_model_name(model) || !is_model_name(requested) {
            return;
        }
        self.served.retain(|m| !same_model(m, model));
        self.failures.retain(|f| f.last_at > now - MODEL_FAILURE_TTL_MS);
        let known = self.failures.iter().position(|f| f.model == model);
        let count = known.map_or(0, |i| self.failures.remove(i).count) + 1;
        self.failures.push(ModelFailure {
            model: model.to_string(),
            requested: requested.to_string(),
            despite_fallback,
            count,
            last_at: now,
        });
        if self.failures.len() > MODEL_FAILURES_MAX {
            self.failures.remove(0);
        }
    }

    fn note_served(&mut self, model: &str) {
        self.failures.retain(|f| !same_model(&f.model, model));
        if self.served.last().is_some_and(|m| m == model) || !is_model_name(model) {
            return;
        }
        self.served.retain(|m| m != model);
        self.served.push(model.to_string());
        if self.served.len() > MODELS_SERVED_MAX {
            self.served.remove(0);
        }
    }

    /// The `modelFailures` status rows, latest first. A model is left out once `fallbacks` lead
    /// away from it, unless it was refused with those in place; one that failed as another's
    /// fallback, once they no longer lead to it.
    fn status(&self, fallbacks: Option<&HashMap<String, Vec<String>>>, now: i64) -> Vec<Value> {
        let still_failing = |f: &&ModelFailure| {
            let next = AccountManager::resolve_model_fallbacks(fallbacks, &f.requested);
            f.last_at > now - MODEL_FAILURE_TTL_MS
                && if f.requested == f.model {
                    next.is_empty() || f.despite_fallback
                } else {
                    next.contains(&f.model)
                }
        };
        self.failures
            .iter()
            .rev()
            .filter(still_failing)
            .map(|f| {
                json!({
                    "model": f.model,
                    "count": f.count,
                    "lastAt": iso_from_ms(f.last_at),
                    "suggested": self.suggestion(&f.model),
                })
            })
            .collect()
    }

    /// The latest served model of the same family under another name; never a guess.
    fn suggestion(&self, model: &str) -> Option<&str> {
        let family = model_family(model);
        let served = self.served.iter().rev().map(String::as_str);
        let mut others = served.filter(|m| !same_model(m, model));
        others.find(|m| !family.is_empty() && model_family(m) == family)
    }
}

/// The name without a `[1m]`-style tail, which no upstream knows.
fn model_base(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

fn same_model(a: &str, b: &str) -> bool {
    model_base(a) == model_base(b)
}

/// The name's parts that are no version or date: `claude-opus-4-9` → `claude`, `opus`.
fn model_family(model: &str) -> Vec<&str> {
    model_base(model)
        .split(['-', '.', '/', ':'])
        .filter(|part| !part.is_empty() && !part.starts_with(|c: char| c.is_ascii_digit()))
        .collect()
}

/// Whether a caller's `model` text is safe to keep and show: shaped like a model name, and not
/// like a token that ended up in the wrong field.
fn is_model_name(model: &str) -> bool {
    (1..=128).contains(&model.len())
        && model.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._:/[]".contains(&b))
        && redact_log_line(model) == model
}

struct ManagerState {
    next_id: u64,
    provider: PoolKind,
    accounts: Vec<LiveAccount>,
    current_index: usize,
    serving_account_id: Option<u64>,
    /// Single-active-account: the current pick when the busy serving period began. The serving
    /// account may differ from it (a one-off retry or model bypass); the current pick moving
    /// away from it is a switch that drains the serving account.
    serving_home: Option<u64>,
    /// Single-active-account: the `manual_account_id` in effect when the busy serving period
    /// began. A manual pick that was already active before a one-off model bypass or retry
    /// started must not drain that bypass; only a manual pick changed *after* it started does.
    serving_manual: Option<u64>,
    single_active_account: bool,
    manual_account_id: Option<u64>,
    switch_threshold: f64,
    reeval_interval_ms: i64,
    last_eval_at: i64,
    max_concurrent_default: usize,
    max_queue_depth: usize,
    max_warmup_tries: usize,
    quota_stale_ms: i64,
    warmup_cursor: usize,
    affinity: HashMap<String, u64>,
    waiters: VecDeque<Waiter>,
    auth_unjudged_logged: bool,
    endpoints: RefreshEndpoints,
    /// Codex single-active-account: a serving account removed while it still had requests in
    /// flight keeps the pool single-active until those drain (`(id, remaining inflight)`).
    draining_serving: Option<(u64, usize)>,
    /// Metadata transitions waiting for the `on_account_meta_change` hook (flushed on unlock).
    meta_events: Vec<AccountMetaEvent>,
    /// No agy OAuth client recovery before this instant (set after a failed attempt).
    agy_recover_paused_until: i64,
    model_log: ModelLog,
    /// The config's `modelFallbacks`, to tell which failed models have a way out by now.
    model_fallbacks: Option<HashMap<String, Vec<String>>>,
}

/// One successful OAuth refresh, handed to the `on_token_refresh` hook so the server can persist
/// the rotated credential. `new_tokens` carries the credential the account now holds (a refresh
/// token the provider did not rotate is the kept previous one).
#[derive(Debug, Clone)]
pub struct TokenRefreshEvent {
    pub account_id: u64,
    pub config_id: String,
    pub account_uuid: Option<String>,
    pub name: String,
    pub previous_access_token: String,
    pub previous_refresh_token: Option<String>,
    pub new_tokens: RefreshedTokens,
}

pub type TokenRefreshHook = Arc<dyn Fn(TokenRefreshEvent) + Send + Sync>;

/// Called (outside the state lock) with the ids of accounts just removed, so state kept per
/// account outside the manager (a pending token save's credential) is dropped with them.
pub type AccountsRemovedHook = Arc<dyn Fn(&[u64]) + Send + Sync>;

/// An agy OAuth client (`client_id` + `client_secret`) re-resolved by the recovery hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyOAuthClientPair {
    pub client_id: String,
    pub client_secret: String,
}

pub type AgyOAuthRecoverFuture =
    Pin<Box<dyn Future<Output = anyhow::Result<AgyOAuthClientPair>> + Send + 'static>>;
/// Called with the secret the token endpoint just refused (`invalid_client`), or `None` when no
/// client was configured at all. Re-resolves the client (disk config first, then binary scan +
/// probe) and persists it; the manager coalesces callers and pauses 5 minutes after a failure.
pub type AgyOAuthRecoverHook = Arc<dyn Fn(Option<String>) -> AgyOAuthRecoverFuture + Send + Sync>;

/// Per-account metadata the request/refresh path changed and the server should persist to disk.
#[derive(Debug, Clone, PartialEq)]
pub enum AccountMetaChange {
    /// Codex `subscriptionCancellation` ("scheduled" ⇄ "ended"); `None` clears it.
    SubscriptionCancellation(Option<SubscriptionCancellation>),
    /// Anthropic `subscriptionDisabled` (organization access denied).
    SubscriptionDisabled(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountMetaEvent {
    pub account_id: u64,
    pub config_id: String,
    pub account_uuid: Option<String>,
    pub name: String,
    pub change: AccountMetaChange,
}

pub type AccountMetaHook = Arc<dyn Fn(AccountMetaEvent) + Send + Sync>;

/// Automatic-policy guards for a Codex reset-credit redemption (`None` = operator, no guards).
#[derive(Debug, Clone, Copy)]
pub struct ResetCreditEligibility<'a> {
    pub cfg: &'a CodexResetCreditsConfig,
    pub model: Option<&'a str>,
}

/// Result of one (possibly shared) Codex reset-credit redemption.
#[derive(Debug, Clone)]
pub struct ResetCreditRedeemResult {
    /// Windows were reset and the account is routable again.
    pub reset: bool,
    pub kind: ResetCreditOutcomeKind,
    pub outcome: ResetCreditOutcome,
    /// This caller joined a redemption another caller had in flight on the same account.
    pub joined: bool,
}

/// Per-account single-flight slot for reset-credit redemption.
#[derive(Default)]
struct ResetCreditFlight {
    lock: Arc<tokio::sync::Mutex<()>>,
    generation: AtomicU64,
    last: Mutex<Option<ResetCreditRedeemResult>>,
}

/// Upper bound on remembered connection/session affinity keys.
pub const AFFINITY_MAX_ENTRIES: usize = 4096;
/// Upper bound on model-scoped weekly windows kept per account (JS `MODEL_WEEKLY_MAX_ENTRIES`).
pub const MODEL_WEEKLY_MAX_ENTRIES: usize = 64;
/// Pause after a failed agy OAuth client recovery before another attempt.
pub const AGY_RECOVER_PAUSE_MS: i64 = REFRESH_SWEEP_RETRY_MS;

/// Thread-safe, async-capable account manager shared across proxy handlers, warmup loops, and CLI/control APIs.
#[derive(Clone)]
pub struct AccountManager {
    state: Arc<Mutex<ManagerState>>,
    /// Per-account refresh single-flight locks. The map lock itself is never held across an
    /// await; entries of removed accounts are dropped with the account (ids are never reused).
    refresh_locks: Arc<Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>>,
    token_refresh_hook: Arc<Mutex<Option<TokenRefreshHook>>>,
    accounts_removed_hook: Arc<Mutex<Option<AccountsRemovedHook>>>,
    account_meta_hook: Arc<Mutex<Option<AccountMetaHook>>>,
    agy_recover_hook: Arc<Mutex<Option<AgyOAuthRecoverHook>>>,
    agy_recover_lock: Arc<tokio::sync::Mutex<()>>,
    reset_credit_flights: Arc<Mutex<HashMap<u64, Arc<ResetCreditFlight>>>>,
    sweep_in_flight: Arc<AtomicBool>,
    /// Tasks started by [`AccountManager::run_to_end`] that have not ended yet.
    running_work: Arc<AtomicUsize>,
}

/// Counts one [`AccountManager::run_to_end`] task until it ends in any way (finished, panicked
/// or cancelled).
struct RunningWork(Arc<AtomicUsize>);

impl RunningWork {
    fn begin(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(count.clone())
    }
}

impl Drop for RunningWork {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The pool-wide limits a config sets, read the same way at start and on every disk sync.
struct PoolLimits {
    switch_threshold: f64,
    reeval_interval_ms: i64,
    max_concurrent_default: usize,
    max_queue_depth: usize,
    quota_stale_ms: i64,
}

impl PoolLimits {
    fn from_config(config: &TeamProxyConfig, provider: PoolKind) -> Self {
        Self {
            switch_threshold: config.effective_switch_threshold(),
            reeval_interval_ms: config.reeval_interval_ms.unwrap_or(match provider {
                PoolKind::Grok | PoolKind::Cursor => 0,
                _ => DEFAULT_REEVAL_INTERVAL_MS,
            }),
            max_concurrent_default: config
                .max_concurrent_per_account
                .filter(|&n| n >= 1)
                .unwrap_or(3),
            max_queue_depth: config.overflow_queue_max_depth.unwrap_or(256),
            quota_stale_ms: quota_stale_after_ms(config.quota_max_age_ms),
        }
    }
}

/// What one token refresh starts from (see `AccountManager::plan_refresh`).
struct RefreshJob {
    account_id: u64,
    provider: PoolKind,
    refresh_token: String,
    prev_cred: String,
    endpoints: RefreshEndpoints,
}

/// State lock that hands metadata events queued during the critical section to the
/// `on_account_meta_change` hook after the lock is released.
struct StateGuard<'a> {
    guard: Option<MutexGuard<'a, ManagerState>>,
    hook: &'a Mutex<Option<AccountMetaHook>>,
}

impl std::ops::Deref for StateGuard<'_> {
    type Target = ManagerState;
    fn deref(&self) -> &ManagerState {
        self.guard.as_ref().expect("state guard alive")
    }
}

impl std::ops::DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut ManagerState {
        self.guard.as_mut().expect("state guard alive")
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        let Some(mut guard) = self.guard.take() else {
            return;
        };
        if guard.meta_events.is_empty() {
            return;
        }
        let events = std::mem::take(&mut guard.meta_events);
        drop(guard);
        let hook = self.hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            for event in events {
                hook(event);
            }
        }
    }
}

/// Owns a queued acquire's receiver. On drop without delivery (timeout, or the acquire future
/// dropped by a disconnecting client) it closes the channel so `drain_waiters` can no longer
/// hand it a slot, returns a slot that was already sent but never received, and prunes closed
/// waiters from the queue.
struct WaiterGuard<'a> {
    am: &'a AccountManager,
    rx: Option<oneshot::Receiver<Option<AcquiredAccount>>>,
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let Some(mut rx) = self.rx.take() else {
            return;
        };
        rx.close();
        if let Ok(Some(acct)) = rx.try_recv() {
            self.am.release_account(acct.id);
        } else {
            self.am
                .lock_state()
                .waiters
                .retain(|w| !w.tx.is_closed());
        }
    }
}

/// Clears the token-sweep single-flight flag even when the sweep future is dropped mid-await.
struct SweepFlagReset(Arc<AtomicBool>);

impl Drop for SweepFlagReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl AccountManager {
    pub fn from_config(config: &TeamProxyConfig) -> Self {
        let provider = config.pool_kind();
        let PoolLimits {
            switch_threshold,
            reeval_interval_ms,
            max_concurrent_default,
            max_queue_depth,
            quota_stale_ms,
        } = PoolLimits::from_config(config, provider);

        let mut next_id = 1u64;
        let accounts = config
            .accounts
            .iter()
            .enumerate()
            .map(|(index, acct)| {
                let id = next_id;
                next_id += 1;
                build_live_account(id, index, acct, provider, max_concurrent_default)
            })
            .collect();

        let endpoints = RefreshEndpoints {
            anthropic_token_url: config.anthropic_token_url.clone(),
            codex_token_url: config.codex_token_url.clone(),
            agy_token_url: config.agy_token_url.clone(),
            agy_client_id: config.agy_oauth_client_id.clone(),
            agy_client_secret: config.agy_oauth_client_secret.clone(),
            grok_token_url: config.grok_token_url.clone(),
            grok_client_id: config.grok_oauth_client_id.clone(),
        };

        Self {
            state: Arc::new(Mutex::new(ManagerState {
                next_id,
                provider,
                accounts,
                current_index: 0,
                serving_account_id: None,
                serving_home: None,
                serving_manual: None,
                single_active_account: provider == PoolKind::Codex,
                manual_account_id: None,
                switch_threshold,
                reeval_interval_ms,
                last_eval_at: 0,
                max_concurrent_default,
                max_queue_depth,
                max_warmup_tries: 3,
                quota_stale_ms,
                warmup_cursor: 0,
                affinity: HashMap::new(),
                waiters: VecDeque::new(),
                auth_unjudged_logged: false,
                endpoints,
                draining_serving: None,
                meta_events: Vec::new(),
                agy_recover_paused_until: 0,
                model_log: ModelLog::default(),
                model_fallbacks: config.model_fallbacks.clone(),
            })),
            refresh_locks: Arc::new(Mutex::new(HashMap::new())),
            token_refresh_hook: Arc::new(Mutex::new(None)),
            accounts_removed_hook: Arc::new(Mutex::new(None)),
            account_meta_hook: Arc::new(Mutex::new(None)),
            agy_recover_hook: Arc::new(Mutex::new(None)),
            agy_recover_lock: Arc::new(tokio::sync::Mutex::new(())),
            reset_credit_flights: Arc::new(Mutex::new(HashMap::new())),
            sweep_in_flight: Arc::new(AtomicBool::new(false)),
            running_work: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The one place that runs work which must not end with its caller: a token refresh and a
    /// reset-credit redemption. Once the endpoint has been asked, its answer (a rotated refresh
    /// token, a spent credit) exists nowhere else, so `work` gets its own task and the caller —
    /// an HTTP client that may hang up — only waits for the result. `work` owns whatever lock
    /// serializes it: the lock is freed when the task ends in any way, a panic included (which
    /// then continues in the caller). `None` only when the runtime itself stopped the task.
    async fn run_to_end<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<T> {
        let running = RunningWork::begin(&self.running_work);
        let task = tokio::spawn(async move {
            let _running = running;
            work.await
        });
        match task.await {
            Ok(out) => Some(out),
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => None,
        }
    }

    /// How many token refreshes and reset-credit redemptions are still running, whether or not
    /// anyone waits for them. A refresh has handed its tokens to the `on_token_refresh` hook
    /// before it leaves this count, so a shutdown that reads this first and the pending saves
    /// second never sees both at zero in between.
    pub fn running_work(&self) -> usize {
        self.running_work.load(Ordering::Acquire)
    }

    fn lock_state(&self) -> StateGuard<'_> {
        StateGuard {
            guard: Some(self.state.lock().unwrap()),
            hook: &self.account_meta_hook,
        }
    }

    /// Register the hook called (outside the state lock) after every successful OAuth refresh.
    /// Replaces any previously registered hook.
    pub fn on_token_refresh<F>(&self, hook: F)
    where
        F: Fn(TokenRefreshEvent) + Send + Sync + 'static,
    {
        *self.token_refresh_hook.lock().unwrap() = Some(Arc::new(hook));
    }

    /// Register the hook called (outside the state lock) with the ids of removed accounts (see
    /// [`AccountsRemovedHook`]). Replaces any previously registered hook.
    pub fn on_accounts_removed<F>(&self, hook: F)
    where
        F: Fn(&[u64]) + Send + Sync + 'static,
    {
        *self.accounts_removed_hook.lock().unwrap() = Some(Arc::new(hook));
    }

    /// Register the hook called (outside the state lock) whenever the request/refresh path
    /// changes per-account metadata the config file stores: Codex `subscriptionCancellation`
    /// ("scheduled" ⇄ "ended") and Anthropic `subscriptionDisabled`. Replaces any previous hook.
    pub fn on_account_meta_change<F>(&self, hook: F)
    where
        F: Fn(AccountMetaEvent) + Send + Sync + 'static,
    {
        *self.account_meta_hook.lock().unwrap() = Some(Arc::new(hook));
    }

    /// Register the agy OAuth client recovery hook (see [`AgyOAuthRecoverHook`]). An agy refresh
    /// the token endpoint answers with `invalid_client` calls it once (coalesced across accounts,
    /// paused [`AGY_RECOVER_PAUSE_MS`] after a failure) and retries with the resolved client.
    pub fn set_agy_oauth_recover<F, Fut>(&self, hook: F)
    where
        F: Fn(Option<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<AgyOAuthClientPair>> + Send + 'static,
    {
        let hook: AgyOAuthRecoverHook = Arc::new(move |rejected| Box::pin(hook(rejected)));
        *self.agy_recover_hook.lock().unwrap() = Some(hook);
    }

    /// The agy OAuth client currently used for refreshes `(client_id, client_secret)`.
    pub fn agy_oauth_client(&self) -> (Option<String>, Option<String>) {
        let st = self.lock_state();
        (
            st.endpoints.agy_client_id.clone(),
            st.endpoints.agy_client_secret.clone(),
        )
    }

    /// Anthropic organization-access flag (`403` "subscription disabled" sets it, a later 2xx
    /// clears it). Parks / heals the account and queues a metadata event when the value changes.
    /// Returns true when the stored flag changed.
    pub fn set_subscription_disabled(&self, account_id: u64, disabled: bool) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
        if st.accounts[pos].provider != PoolKind::Anthropic {
            return false;
        }
        let a = &mut st.accounts[pos];
        let previous = a.subscription_disabled;
        let mut healed = false;
        if disabled {
            a.subscription_disabled = true;
            a.status = AccountStatus::Error;
            a.error_reason = Some("subscription-disabled".to_string());
            a.error_from_refresh = false;
        } else {
            a.subscription_disabled = false;
            if a.status == AccountStatus::Error
                && a.error_reason.as_deref() == Some("subscription-disabled")
            {
                a.status = AccountStatus::Active;
                a.error_reason = None;
                a.error_from_refresh = false;
                healed = true;
            }
        }
        let changed = previous != disabled;
        if changed {
            st.queue_meta(pos, AccountMetaChange::SubscriptionDisabled(disabled));
        }
        if healed {
            st.drain_waiters(now);
        }
        changed
    }

    pub fn pool_kind(&self) -> PoolKind {
        self.lock_state().provider
    }

    pub fn account_count(&self) -> usize {
        self.lock_state().accounts.len()
    }

    pub fn set_single_active_account(&self, enabled: bool) {
        self.lock_state().single_active_account = enabled;
    }

    pub fn set_switch_threshold(&self, threshold: f64) {
        self.lock_state().switch_threshold = threshold;
    }

    pub fn set_endpoints(&self, endpoints: RefreshEndpoints) {
        self.lock_state().endpoints = endpoints;
    }

    pub fn total_capacity(&self) -> usize {
        let st = self.lock_state();
        let caps: usize = st
            .accounts
            .iter()
            .map(|a| if !a.enabled { a.inflight } else { a.max_concurrent })
            .sum();
        caps + st.max_queue_depth
    }

    pub fn usable_count(&self) -> usize {
        let mut st = self.lock_state();
        let now = now_ms();
        let ids: Vec<u64> = st.accounts.iter().map(|a| a.id).collect();
        let mut count = 0;
        for id in ids {
            if st.is_usable_now_by_id(id, now) {
                count += 1;
            }
        }
        count
    }

    // ── Agy hardening: failure causes, per-group headroom, expired credentials, auth self-heal ──

    /// [`Self::usable_count`] for the group `model` maps to (Agy: `3p` vs `gemini`); other pools
    /// and `None` behave like `usable_count`.
    pub fn usable_count_for_model(&self, model: Option<&str>) -> usize {
        if self.pool_kind() != PoolKind::Agy {
            return self.usable_count();
        }
        let mut st = self.lock_state();
        let now = now_ms();
        let ids: Vec<u64> = st.accounts.iter().map(|a| a.id).collect();
        ids.into_iter()
            .filter(|&id| st.is_usable_now_for(id, model, now))
            .count()
    }

    /// Why `acquire_account_for(exclude, .., model, ..)` just returned `None`, judged on the live
    /// state of the accounts that take `path`, in this order:
    /// - none does although the pool has accounts → `NoRoute`;
    /// - no enabled account → `NoEnabledAccounts`; every enabled one parked `Error` → `AllAuthError`;
    /// - a single-active pool waiting for the account it switches away from → `SwitchDraining`;
    /// - among the accounts outside `exclude` (all live ones when `exclude` covers them all):
    ///   one can serve `model` and only lacks a slot (or drains a lapsed cooldown) → `AllCapped`;
    /// - else one is held only by short blocks (`rate_limited_until`, capacity cooldown, model
    ///   quarantine) → `ShortCooldown` with the soonest such account's lift time;
    /// - else (every candidate held by a quota window / group block) → `QuotaExhausted`.
    ///
    /// The pool recovers with its soonest account, so one short-held account is enough for
    /// `ShortCooldown` — never another account's multi-day reset.
    pub fn acquire_failure_reason(
        &self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
        path: Option<&str>,
    ) -> AcquireFailureReason {
        let mut st = self.lock_state();
        let now = now_ms();
        st.acquire_failure_reason(exclude, model, path, now)
    }

    /// True when the account's OAuth access token has expired (an expired credential must never
    /// be dispatched after a failed pre-dispatch refresh). Unknown expiry and API keys: false.
    pub fn credential_expired(&self, account_id: u64) -> bool {
        let st = self.lock_state();
        st.account_by_id(account_id).is_some_and(|a| {
            a.account_type == "oauth"
                && normalize_expires_at(a.expires_at).is_some_and(|exp| exp <= now_ms())
        })
    }

    /// Agy accounts parked `auth-revoked` that still hold a refresh token (low-frequency
    /// self-heal candidates for the warm-up controller).
    pub fn auth_revoked_agy_accounts(&self) -> Vec<AcquiredAccount> {
        let st = self.lock_state();
        st.accounts
            .iter()
            .filter(|a| is_auth_revoked_agy(a))
            .map(AcquiredAccount::from)
            .collect()
    }

    /// Lift an `auth-revoked` park after fresh evidence (refresh + quota call succeeded).
    /// Returns whether the account was healed.
    pub fn heal_auth_revoked(&self, account_id: u64) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(a) = st
            .account_by_id_mut(account_id)
            .filter(|a| is_auth_revoked_agy(a))
        else {
            return false;
        };
        a.status = AccountStatus::Active;
        a.error_reason = None;
        a.error_from_refresh = false;
        a.error_from_usage_poll = false;
        a.auth_suspect_at = None;
        info!(
            "[{}] Account \"{}\" healed from auth-revoked",
            a.provider.display_title(),
            a.name
        );
        st.drain_waiters(now);
        true
    }

    pub fn add_account(&self, cfg: &AccountConfig) -> u64 {
        let mut st = self.lock_state();
        let id = st.next_id;
        st.next_id += 1;
        let idx = st.accounts.len();
        let acct = build_live_account(id, idx, cfg, st.provider, st.max_concurrent_default);
        st.accounts.push(acct);
        st.drain_waiters(now_ms());
        id
    }

    pub fn remove_account_by_index(&self, index: usize) -> bool {
        let mut st = self.lock_state();
        if index >= st.accounts.len() {
            return false;
        }
        let was_manual = st
            .accounts
            .get(index)
            .is_some_and(|a| st.manual_account_id == Some(a.id));
        let removed = st.remove_at(index);
        let now = now_ms();
        st.drain_waiters(now);
        // A released manual pick hands the order back to use-or-lose ranking at once.
        if was_manual {
            st.reprioritize(now);
        }
        drop(st);
        self.forget_account_flights(&[removed.id]);
        true
    }

    /// Forget a connection/session affinity key (call when the connection closes).
    pub fn forget_affinity(&self, key: &str) {
        self.lock_state().affinity.remove(key);
    }

    pub fn set_enabled(&self, target: &str, enabled: bool) -> bool {
        let mut st = self.lock_state();
        let Some(pos) = find_live_account_by_id_or_name(&st.accounts, target) else {
            return false;
        };
        st.accounts[pos].enabled = enabled;
        let now = now_ms();
        st.drain_waiters(now);
        st.reprioritize(now);
        true
    }

    pub fn set_priority(&self, target: &str, priority: Option<i64>) -> bool {
        let mut st = self.lock_state();
        let Some(pos) = find_live_account_by_id_or_name(&st.accounts, target) else {
            return false;
        };
        st.accounts[pos].priority = priority;
        st.reprioritize(now_ms());
        true
    }

    pub fn apply_startup_priority(&self) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        if st.manual_now(now).is_some() {
            return false;
        }
        let primary_model = st.primary_model();
        let Some(best_id) = st.select_best(None, primary_model, now) else {
            return false;
        };
        let best_idx = st.index_of_id(best_id).unwrap();
        if best_idx == st.current_index {
            return false;
        }
        let cur_usable = st
            .accounts
            .get(st.current_index)
            .filter(|a| !a.is_routed())
            .map(|a| a.id)
            .is_some_and(|cur_id| st.is_usable_now_by_id(cur_id, now));
        if cur_usable {
            let cur_prio = st
                .accounts
                .get(st.current_index)
                .map(|a| a.priority.unwrap_or(i64::MAX))
                .unwrap_or(i64::MAX);
            let best_prio = st.accounts[best_idx].priority.unwrap_or(i64::MAX);
            if best_prio >= cur_prio {
                return false;
            }
        }
        st.current_index = best_idx;
        true
    }

    /// Manually select an account (by stable `config_id` or `name`) to serve without changing
    /// priority numbers or config.
    pub fn use_account(&self, target: &str) -> ManualUseOutcome {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(pos) = find_live_account_by_id_or_name(&st.accounts, target) else {
            return ManualUseOutcome {
                ok: false,
                reason: Some("removed"),
                account_name: None,
            };
        };
        let id = st.accounts[pos].id;
        let acct_name = st.accounts[pos].name.clone();
        if let Some(reason) = st.manual_block(id, false, now) {
            return ManualUseOutcome {
                ok: false,
                reason: Some(reason),
                account_name: Some(acct_name),
            };
        }
        let prev = st.manual_account_id;
        let idx = st.index_of_id(id).unwrap();
        st.manual_account_id = Some(id);
        st.current_index = idx;
        st.last_eval_at = now;
        if prev != Some(id) {
            info!(
                "[{}] Manual account \"{acct_name}\" selected — used until it cannot serve or auto is chosen",
                st.provider.display_title()
            );
        }
        ManualUseOutcome {
            ok: true,
            reason: None,
            account_name: Some(acct_name),
        }
    }

    /// Return to automatic use-or-lose ordering immediately.
    pub fn release_manual(&self) -> Option<String> {
        let mut st = self.lock_state();
        st.release_manual_inner("auto requested", true, now_ms())
    }

    /// Rotate active account away from the current (or failed UUID) account.
    pub fn rotate_active_account(&self, model: Option<&str>, failed_uuid: Option<&str>) -> Value {
        let mut st = self.lock_state();
        let now = now_ms();
        let failed_id = match failed_uuid {
            // The current account first: members of one ChatGPT workspace share its UUID.
            Some(u) => st
                .accounts
                .get(st.current_index)
                .into_iter()
                .chain(&st.accounts)
                .find(|a| a.account_uuid.as_deref() == Some(u))
                .map(|a| a.id),
            None => st.accounts.get(st.current_index).map(|a| a.id),
        };
        if failed_uuid.is_some() && failed_id.is_none() {
            return json!({ "rotated": false, "reason": "no-alternative-account" });
        }
        let mut exclude = HashSet::new();
        if let Some(fid) = failed_id {
            exclude.insert(fid);
        }
        let next_id = st
            .manual_for(&exclude, model, now)
            .or_else(|| st.select_best(Some(&exclude), model, now));
        let Some(nid) = next_id else {
            return json!({ "rotated": false, "reason": "no-alternative-account" });
        };
        if Some(nid) == failed_id {
            return json!({ "rotated": false, "reason": "no-alternative-account" });
        }
        if st.manual_account_id.is_some() && st.manual_account_id != Some(nid) {
            st.release_manual_inner("recovery rotation", false, now);
        }
        let next_idx = st.index_of_id(nid).unwrap();
        st.current_index = next_idx;
        st.last_eval_at = now;
        let prev = failed_id.and_then(|id| st.account_by_id(id));
        let curr = &st.accounts[next_idx];
        info!(
            "[{}] Switched account \"{}\" → \"{}\"",
            st.provider.display_title(),
            prev.map(|a| a.name.as_str()).unwrap_or("-"),
            curr.name
        );
        json!({
            "rotated": true,
            "previousAccount": prev.map(|a| a.name.clone()),
            "previousAccountUuid": prev.and_then(|a| a.account_uuid.clone()),
            "currentAccount": curr.name,
            "currentAccountUuid": curr.account_uuid,
        })
    }

    /// Synchronously pick the active account (without reserving a concurrency slot).
    pub fn get_active_account(
        &self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
    ) -> Option<AcquiredAccount> {
        let mut st = self.lock_state();
        let id = st.get_active_account_id(exclude, model, true, now_ms())?;
        st.account_by_id(id).map(AcquiredAccount::from)
    }

    /// Acquire an account concurrency slot, queuing up to `timeout_ms` when all available
    /// accounts are merely capped (never queuing when every account is quota-exhausted/errored).
    pub async fn acquire_account(
        &self,
        exclude: Option<&HashSet<u64>>,
        timeout_ms: u64,
        affinity_key: Option<&str>,
        model: Option<&str>,
        preferred_uuid: Option<&str>,
    ) -> Option<AcquiredAccount> {
        let kind = RequestKind { measures_quota: true, path: None };
        self.acquire_account_for(exclude, timeout_ms, affinity_key, model, preferred_uuid, kind)
            .await
    }

    /// [`Self::acquire_account`] for a request of a given kind. One whose answer may carry no quota
    /// headers (`measures_quota: false`) goes to a measured account in the usual order and never
    /// spends an unmeasured account's measuring attempts; one whose `path` some accounts take
    /// goes to those only.
    pub async fn acquire_account_for(
        &self,
        exclude: Option<&HashSet<u64>>,
        timeout_ms: u64,
        affinity_key: Option<&str>,
        model: Option<&str>,
        preferred_uuid: Option<&str>,
        kind: RequestKind<'_>,
    ) -> Option<AcquiredAccount> {
        let rx = {
            let mut st = self.lock_state();
            let now = now_ms();
            if let Some(acct) =
                st.try_acquire(exclude, affinity_key, model, preferred_uuid, kind, now)
            {
                return Some(acct);
            }
            // Waiters whose acquire future was dropped must not count against the depth cap.
            st.waiters.retain(|w| !w.tx.is_closed());
            if timeout_ms == 0 || st.waiters.len() >= st.max_queue_depth {
                return None;
            }
            let can_queue = match preferred_uuid {
                None => {
                    st.any_capped(exclude, model, kind.path, now)
                        || st.single_active_switch_pending(exclude, model, now)
                }
                Some(uuid) => st
                    .accounts
                    .iter()
                    .find(|a| a.account_uuid.as_deref() == Some(uuid))
                    .map(|a| a.id)
                    .is_some_and(|id| {
                        st.is_available_by_id(id, model, now)
                            && !st.has_capacity_by_id(id)
                            && !exclude.is_some_and(|e| e.contains(&id))
                    }),
            };
            if !can_queue {
                return None;
            }
            let (tx, rx) = oneshot::channel();
            st.waiters.push_back(Waiter {
                exclude: exclude.cloned().unwrap_or_default(),
                affinity_key: affinity_key.map(str::to_string),
                model: model.map(str::to_string),
                preferred_uuid: preferred_uuid.map(str::to_string),
                measures_quota: kind.measures_quota,
                path: kind.path.map(str::to_string),
                tx,
            });
            rx
        };

        // The guard owns the receiver: a timeout, or the caller dropping this future (client
        // disconnect, request timeout), closes it and hands back any slot already sent.
        let mut waiter = WaiterGuard {
            am: self,
            rx: Some(rx),
        };
        let rx = waiter.rx.as_mut().expect("receiver present");
        let res = tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await;
        match res {
            Ok(Ok(acct)) => {
                // Delivered to this caller: the slot is now the caller's to release.
                waiter.rx = None;
                acct
            }
            _ => None,
        }
    }

    /// Release a previously acquired concurrency slot and wake eligible queued waiters.
    pub fn release_account(&self, account_id: u64) {
        let mut st = self.lock_state();
        let became_zero = if let Some(a) = st.account_by_id_mut(account_id) {
            if a.inflight > 0 {
                a.inflight -= 1;
            }
            a.inflight == 0
        } else {
            // A slot of a removed account: it may be the serving account still draining.
            if let Some((id, n)) = st.draining_serving {
                if id == account_id {
                    st.draining_serving = (n > 1).then(|| (id, n - 1));
                }
            }
            false
        };
        if became_zero && st.serving_account_id == Some(account_id) {
            st.serving_account_id = None;
        }
        st.drain_waiters(now_ms());
    }

    /// Compute the sorted selection order of account names.
    pub fn selection_order_names(&self, model: Option<&str>) -> Vec<String> {
        let st = self.lock_state();
        let now = now_ms();
        st.selection_order_ids(model, now)
            .into_iter()
            .filter_map(|id| st.account_by_id(id).map(|a| a.name.clone()))
            .collect()
    }

    /// Compute dense priority badge rank (1 for smallest set priority, shared for ties, None if unset).
    pub fn order_rank_for(&self, account_id: u64) -> Option<usize> {
        let st = self.lock_state();
        st.order_rank_by_id(account_id)
    }

    /// Sweep expired quota windows across all accounts.
    pub fn sweep_expired(&self) {
        let mut st = self.lock_state();
        let now = now_ms();
        let ids: Vec<u64> = st.accounts.iter().map(|a| a.id).collect();
        for id in ids {
            st.is_near_quota_by_id(id, None, now);
        }
    }

    /// Fold upstream response headers into an account's quota state (Anthropic, Codex, Grok, Cursor).
    /// Counts the response as a served request (`usage.total_requests`, `usage.last_used`).
    pub fn update_quota(&self, account_id: u64, headers: &HeaderMap, status: Option<u16>) {
        self.fold_quota_headers(account_id, headers, status, true);
    }

    /// [`Self::update_quota`] for responses that are not a served request — the background
    /// usage poll and warmup probes: quota is folded in, the request counters are left alone.
    pub fn update_quota_observed(&self, account_id: u64, headers: &HeaderMap, status: Option<u16>) {
        self.fold_quota_headers(account_id, headers, status, false);
    }

    fn fold_quota_headers(
        &self,
        account_id: u64,
        headers: &HeaderMap,
        status: Option<u16>,
        record_request: bool,
    ) {
        let mut st = self.lock_state();
        let now = now_ms();
        let threshold = st.switch_threshold;
        let Some(pos) = st.index_of_id(account_id) else {
            return;
        };
        let provider = st.accounts[pos].provider;
        let is_oauth = st.accounts[pos].account_type == "oauth";
        let place_before = st.place_known(pos, now);

        let hdr = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };

        // Note session window presence for Anthropic OAuth (Ultra has no 5h window).
        if provider == PoolKind::Anthropic && is_oauth {
            let has_5h = hdr("anthropic-ratelimit-unified-5h-utilization").is_some()
                || hdr("anthropic-ratelimit-unified-5h-reset").is_some();
            if has_5h {
                st.accounts[pos].quota.session_window_stated = Some(true);
            } else if hdr("anthropic-ratelimit-unified-7d-utilization")
                .and_then(|s| s.parse::<f64>().ok())
                .is_some_and(|v| v.is_finite())
                && status.is_some_and(|s| s < 400)
                && hdr("anthropic-ratelimit-unified-status") != Some("rejected")
            {
                st.accounts[pos].quota.session_window_stated = Some(false);
                st.accounts[pos].quota.unified5h = None;
                st.accounts[pos].quota.unified5h_reset = None;
            }
        }

        if provider == PoolKind::Grok {
            if let Some(rl) = parse_grok_rate_limit(headers) {
                // A response carrying only one meter (requests or tokens) keeps the other one.
                let merged = merge_grok_rate_limit(st.accounts[pos].quota.grok_rate_limit.as_ref(), rl);
                if let Some(u) = merged.utilization {
                    st.accounts[pos].quota.unified5h = Some(u);
                }
                st.accounts[pos].quota.grok_rate_limit = Some(merged);
            }
            if record_request {
                st.accounts[pos].usage.record_request(now);
            }
            return;
        }
        if provider == PoolKind::Cursor {
            if record_request {
                st.accounts[pos].usage.record_request(now);
            }
            return;
        }

        let q = &mut st.accounts[pos].quota;

        // Unified Anthropic headers
        let prev_5h = q.unified5h;
        let prev_7d = q.unified7d;
        let prev_5h_reset = q.unified5h_reset;
        let prev_7d_reset = q.unified7d_reset;
        let next_5h_reset = hdr("anthropic-ratelimit-unified-5h-reset")
            .and_then(|s| s.parse::<i64>().ok())
            .map(|s| s * 1000)
            .or(prev_5h_reset);
        let next_7d_reset = hdr("anthropic-ratelimit-unified-7d-reset")
            .and_then(|s| s.parse::<i64>().ok())
            .map(|s| s * 1000)
            .or(prev_7d_reset);
        if let Some(u5) = hdr("anthropic-ratelimit-unified-5h-utilization")
            .and_then(|s| s.parse::<f64>().ok())
        {
            q.unified5h = hold_utilization(prev_5h, Some(u5), prev_5h_reset, next_5h_reset, threshold, now);
        }
        if let Some(u7) = hdr("anthropic-ratelimit-unified-7d-utilization")
            .and_then(|s| s.parse::<f64>().ok())
        {
            q.unified7d = hold_utilization(prev_7d, Some(u7), prev_7d_reset, next_7d_reset, threshold, now);
        }
        if hdr("anthropic-ratelimit-unified-5h-reset").is_some() {
            q.unified5h_reset = next_5h_reset;
        }
        if hdr("anthropic-ratelimit-unified-7d-reset").is_some() {
            q.unified7d_reset = next_7d_reset;
        }

        // Codex per-response headers (non-authoritative: never lower an active future window)
        for (prefix, fallback_kind) in [("primary", "5h"), ("secondary", "7d")] {
            let mins = hdr(&format!("x-codex-{prefix}-window-minutes"))
                .and_then(|s| s.parse::<i64>().ok());
            let kind = match mins {
                Some(m) if m == CODEX_SESSION_WINDOW_MINUTES => Some("5h"),
                Some(m) if m == CODEX_WEEKLY_WINDOW_MINUTES => Some("7d"),
                Some(m) if m > 0 => None,
                _ => Some(fallback_kind),
            };
            if let Some(k) = kind {
                let used = hdr(&format!("x-codex-{prefix}-used-percent"))
                    .and_then(|s| s.parse::<f64>().ok());
                let reset = hdr(&format!("x-codex-{prefix}-reset-at"))
                    .and_then(|s| s.parse::<i64>().ok())
                    .map(|v| if v < 1_000_000_000_000 { v * 1000 } else { v });
                apply_codex_window(q, k, used, reset, false, now);
            }
        }

        let u_status = hdr("anthropic-ratelimit-unified-status").map(str::to_string);
        let codex_reached = hdr("x-codex-rate-limit-reached-type").is_some();
        q.unified_status = u_status.or_else(|| codex_reached.then(|| "rejected".to_string()));

        // Model-scoped weekly windows (`anthropic-ratelimit-unified-7d_<label>-{utilization,reset}`).
        // Parse every header first, then hold each window against its PRE-response reading with
        // the (previous, next) reset pair, so the utilization/reset header order never matters.
        let prev_model_weekly: HashMap<String, (Option<f64>, Option<i64>)> = q
            .model_weekly
            .iter()
            .map(|(label, w)| (label.clone(), (w.utilization, w.reset)))
            .collect();
        let mut saw_any_anthropic_window = false;
        for (name, val) in headers.iter() {
            let key = name.as_str();
            if key.starts_with("anthropic-ratelimit-unified-5h")
                || key.starts_with("anthropic-ratelimit-unified-7d")
                || key.starts_with("anthropic-ratelimit-tokens-")
                || key.starts_with("anthropic-ratelimit-requests-")
            {
                saw_any_anthropic_window = true;
            }
            let Some((label, field)) = parse_model_weekly_header(key) else {
                continue;
            };
            let raw = val.to_str().unwrap_or("").trim();
            let parsed: Option<(Option<f64>, Option<i64>)> = if field == "utilization" {
                raw.parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .map(|u| (Some(u), None))
            } else {
                raw.parse::<i64>()
                    .ok()
                    .and_then(|s| s.checked_mul(1000))
                    .map(|r| (None, Some(r)))
            };
            let Some((util, reset)) = parsed else {
                continue;
            };
            if !q.model_weekly.contains_key(label) {
                // New label: drop rolled-over windows, then keep the map bounded.
                q.model_weekly.retain(|_, w| !w.reset.is_some_and(|r| r <= now));
                while q.model_weekly.len() >= MODEL_WEEKLY_MAX_ENTRIES {
                    let oldest = q
                        .model_weekly
                        .iter()
                        .min_by_key(|(k, w)| (w.at.unwrap_or(0), (*k).clone()))
                        .map(|(k, _)| k.clone());
                    match oldest {
                        Some(k) => {
                            q.model_weekly.remove(&k);
                        }
                        None => break,
                    }
                }
            }
            let entry = q.model_weekly.entry(label.to_string()).or_default();
            if let Some(u) = util {
                entry.utilization = Some(u);
            }
            if let Some(r) = reset {
                entry.reset = Some(r);
            }
            entry.at = Some(now);
        }
        for (label, win) in q.model_weekly.iter_mut() {
            let Some(&(prev_util, prev_reset)) = prev_model_weekly.get(label) else {
                continue;
            };
            if !win.utilization.is_some_and(|u| u.is_finite()) {
                continue;
            }
            win.utilization = hold_utilization(
                prev_util,
                win.utilization,
                prev_reset,
                win.reset,
                threshold,
                now,
            );
        }

        // Standard API-key rate limits
        if let Some(v) = hdr("anthropic-ratelimit-tokens-limit").and_then(|s| s.parse().ok()) {
            q.tokens_limit = Some(v);
        }
        if let Some(v) = hdr("anthropic-ratelimit-tokens-remaining").and_then(|s| s.parse().ok()) {
            q.tokens_remaining = Some(v);
        }
        if let Some(v) = hdr("anthropic-ratelimit-requests-limit").and_then(|s| s.parse().ok()) {
            q.requests_limit = Some(v);
        }
        if let Some(v) = hdr("anthropic-ratelimit-requests-remaining").and_then(|s| s.parse().ok())
        {
            q.requests_remaining = Some(v);
        }
        if let Some(v) = hdr("anthropic-ratelimit-tokens-reset") {
            q.tokens_reset = Some(v.to_string());
            q.resets_at = Some(v.to_string());
        }
        if let Some(v) = hdr("anthropic-ratelimit-requests-reset") {
            q.requests_reset = Some(v.to_string());
            if q.tokens_reset.is_none() {
                q.resets_at = Some(v.to_string());
            }
        }
        if saw_any_anthropic_window {
            q.updated_at = Some(now);
        }
        if record_request {
            st.accounts[pos].usage.record_request(now);
        }
        st.reevaluate_if_place_learned(pos, place_before, now);
    }

    /// Fold authoritative Codex `/wham/usage` payload into quota state.
    pub fn update_codex_usage(&self, account_id: u64, payload: &Value) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
        let place_before = st.place_known(pos, now);
        let q = &mut st.accounts[pos].quota;
        q.codex_usage_at = Some(now);
        q.codex_reset_credits = parse_codex_reset_credits_available(payload);
        q.codex_reset_credits_at = Some(now);

        let mut limits: Vec<&Value> = Vec::new();
        if let Some(rl) = payload.get("rate_limit").filter(|v| v.is_object()) {
            limits.push(rl);
        }
        if let Some(extra) = payload.get("additional_rate_limits").and_then(|v| v.as_array()) {
            for item in extra {
                if item.get("limit_name").and_then(|v| v.as_str()) == Some("codex") {
                    if let Some(rl) = item.get("rate_limit").filter(|v| v.is_object()) {
                        limits.push(rl);
                    }
                }
            }
        }

        let in_grace = within_codex_reset_credit_grace(q.codex_reset_credit_reset_at, now);
        let mut seen_kinds = HashSet::new();
        let mut applied = false;
        let mut held_by_grace = false;
        for limit in limits {
            for key in ["primary_window", "secondary_window"] {
                let Some(win) = limit.get(key).filter(|v| v.is_object()) else {
                    continue;
                };
                let mins = win
                    .get("window_minutes")
                    .and_then(|v| v.as_i64())
                    .or_else(|| {
                        win.get("limit_window_seconds")
                            .and_then(|v| v.as_i64())
                            .map(|s| s / 60)
                    });
                let kind = match mins {
                    Some(m) if m == CODEX_SESSION_WINDOW_MINUTES => "5h",
                    Some(m) if m == CODEX_WEEKLY_WINDOW_MINUTES => "7d",
                    _ => continue,
                };
                if !seen_kinds.insert(kind) {
                    continue;
                }
                let used = win.get("used_percent").and_then(|v| v.as_f64());
                let reset = win
                    .get("reset_at")
                    .and_then(|v| v.as_i64())
                    .map(|v| if v < 1_000_000_000_000 { v * 1000 } else { v })
                    .or_else(|| {
                        win.get("reset_after_seconds")
                            .and_then(|v| v.as_i64())
                            .map(|s| now + s * 1000)
                    });
                if in_grace {
                    let stored = if kind == "5h" { q.unified5h } else { q.unified7d };
                    if let (Some(u), Some(s)) = (used, stored) {
                        if u / 100.0 > s {
                            held_by_grace = true;
                            continue;
                        }
                    }
                }
                if apply_codex_window(q, kind, used, reset, true, now) {
                    applied = true;
                }
            }
        }
        st.reevaluate_if_place_learned(pos, place_before, now);
        if applied {
            // The authoritative reading may have pushed the current account over its limit, or
            // freed another one: move the current pick off an unusable account now (the
            // single-active pool then drains toward it) and hand freed slots to waiters.
            st.reprioritize_if_current_unusable(now);
            st.drain_waiters(now);
        }
        applied || held_by_grace
    }

    pub fn agy_quota_at(&self, account_id: u64) -> Option<i64> {
        let st = self.lock_state();
        st.account_by_id(account_id).and_then(|a| a.quota.agy_quota_at)
    }

    /// True when any live window of `group` is at or above the release floor — a single weekly
    /// reading in the band is enough. It describes the meter; it is not evidence that a
    /// `MODEL_CAPACITY` 429 spent the quota. For a capacity / transient 429 use
    /// [`Self::mark_capacity_cooldown`] and re-read with `exhausted_group: None`: a measured window
    /// at or over the threshold then keeps the account out until its reset on its own, while an
    /// in-band reading blocks nothing.
    pub fn agy_group_near_limit(&self, account_id: u64, group: &str) -> bool {
        let st = self.lock_state();
        let now = now_ms();
        let floor = st.switch_threshold - QUOTA_RELEASE_MARGIN;
        let Some(entry) = st
            .account_by_id(account_id)
            .and_then(|a| a.quota.agy_groups.as_ref())
            .and_then(|g| g.get(group))
        else {
            return false;
        };
        [&entry.five_hour, &entry.weekly].iter().any(|w| {
            !w.reset.is_some_and(|r| r <= now) && w.utilization.is_some_and(|u| u >= floor)
        })
    }

    /// A near-limit capacity 429 counts as the fullest window of `group` being spent.
    /// Hold that group until that window's reset (tie-breaking on the earlier reset),
    /// marked `"near"` so a later clear drop below the margin lifts it; an active real
    /// exhaustion block is left alone (matches JS `ae43942`).
    pub fn block_agy_group_until_reset(&self, account_id: u64, group: &str) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        let floor = st.switch_threshold - QUOTA_RELEASE_MARGIN;
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
        let Some(entry) = st.accounts[pos]
            .quota
            .agy_groups
            .as_mut()
            .and_then(|g| g.get_mut(group))
        else {
            return false;
        };
        let mut windows: Vec<(f64, i64)> = [&entry.five_hour, &entry.weekly]
            .into_iter()
            .filter_map(|w| {
                let u = w.utilization.filter(|v| v.is_finite() && *v >= floor)?;
                let r = w.reset.filter(|&r| r > now)?;
                Some((u, r))
            })
            .collect();
        if windows.is_empty() {
            return false;
        }
        // Fullest window first; a tie takes the earlier reset.
        windows.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        if entry.blocked_reason.as_deref() != Some("near")
            && entry.blocked_until.is_some_and(|b| b > now)
        {
            return false;
        }
        entry.blocked_until = Some(windows[0].1);
        entry.blocked_reason = Some("near".to_string());
        record_agy_block_set_at(entry, now, false);
        st.reprioritize_if_current_unusable(now);
        true
    }

    /// Fold an agy `retrieveUserQuotaSummary` into `quota.agyGroups` and mirror `gemini` into unified5h/7d.
    /// The reading counts as fetched now; a caller that knows when its request went out uses
    /// [`Self::update_agy_quota_at`] so a late pre-429 snapshot cannot lift a newer block.
    pub fn update_agy_quota(
        &self,
        account_id: u64,
        groups: AgyGroups,
        exhausted_group: Option<&str>,
    ) -> bool {
        self.update_agy_quota_at(account_id, groups, exhausted_group, now_ms())
    }

    /// [`Self::update_agy_quota`] for a reading whose request went out at `fetched_at` (ms).
    ///
    /// - A window that comes back without a fraction (missing bucket) keeps its held reading while
    ///   that window is live, so an unmeasured poll never revives a spent account.
    /// - A group block lifts, whatever its reason, when this reading was fetched at or after the
    ///   block was set, measured some window of that group itself, and shows headroom in every
    ///   measured window ([`heal_agy_group_block`]); never on the `exhausted_group` re-read.
    /// - `exhausted_group` (the post-429 re-read) blocks that group only on measured evidence: until
    ///   the latest reset among the windows at or over the threshold, else a `"near"` hold until the
    ///   fullest in-band window's reset. Unmeasured windows and windows without a reset are no
    ///   block evidence.
    pub fn update_agy_quota_at(
        &self,
        account_id: u64,
        groups: AgyGroups,
        exhausted_group: Option<&str>,
        fetched_at: i64,
    ) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        let threshold = st.switch_threshold;
        let floor = threshold - QUOTA_RELEASE_MARGIN;
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
        let prev = st.accounts[pos].quota.agy_groups.clone().unwrap_or_default();
        let merge_window = |incoming: &AgyWindow, old: &AgyWindow| -> AgyWindow {
            // No fraction this time, and the reset (if any) names the same live window: hold.
            let same_live_window = old.reset.is_some_and(|or| {
                or > now && incoming.reset.is_none_or(|ir| ir >= or)
            });
            if incoming.utilization.is_none() && old.utilization.is_some() && same_live_window {
                return AgyWindow {
                    utilization: old.utilization,
                    reset: incoming.reset.or(old.reset),
                };
            }
            AgyWindow {
                utilization: hold_utilization(
                    old.utilization,
                    incoming.utilization,
                    old.reset,
                    incoming.reset,
                    threshold,
                    now,
                ),
                reset: incoming.reset,
            }
        };
        let fetch_stamp = fetched_at.min(now);
        let merge_group = |name: &str, incoming: &AgyGroupQuota, old: &AgyGroupQuota| {
            let kept_block = old.blocked_until.filter(|&b| b > now);
            let measured_now = exhausted_group != Some(name) && agy_group_measured(incoming);
            let mut g = AgyGroupQuota {
                five_hour: merge_window(&incoming.five_hour, &old.five_hour),
                weekly: merge_window(&incoming.weekly, &old.weekly),
                blocked_until: kept_block,
                blocked_reason: kept_block.and(old.blocked_reason.clone()),
                blocked_set_at: kept_block.and(old.blocked_set_at),
                measured_at: if measured_now {
                    Some(fetch_stamp)
                } else {
                    old.measured_at
                },
            };
            // The post-429 re-read confirms the block that 429 set; healing waits for a later poll.
            if exhausted_group != Some(name) {
                heal_agy_group_block(&mut g, agy_group_measured(incoming), floor, fetched_at, now);
            }
            g
        };
        let mut next = AgyGroups {
            gemini: merge_group("gemini", &groups.gemini, &prev.gemini),
            third_party: merge_group("3p", &groups.third_party, &prev.third_party),
        };
        if let Some(entry) = exhausted_group.and_then(|g| next.get_mut(g)) {
            let live_reset = |w: &AgyWindow| w.reset.filter(|&r| r > now);
            // Both windows must clear before the group serves again: the latest spent reset.
            let hard_reset = [&entry.five_hour, &entry.weekly]
                .into_iter()
                .filter(|w| w.utilization.is_some_and(|u| u >= threshold))
                .filter_map(live_reset)
                .max();
            if let Some(r) = hard_reset {
                let prev = entry.blocked_until.unwrap_or(0);
                entry.blocked_until = Some(prev.max(r));
                entry.blocked_reason = None;
                entry.blocked_set_at = Some(now);
            } else {
                let mut near_windows: Vec<(f64, i64)> = [&entry.five_hour, &entry.weekly]
                    .into_iter()
                    .filter_map(|w| {
                        let u = w.utilization.filter(|v| v.is_finite() && *v >= floor)?;
                        Some((u, live_reset(w)?))
                    })
                    .collect();
                near_windows.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                if let Some(&(_, r)) = near_windows.first() {
                    let prev = entry.blocked_until.unwrap_or(0);
                    let prev_is_real = entry.blocked_reason.is_none() && prev >= r;
                    entry.blocked_until = Some(prev.max(r));
                    if !prev_is_real {
                        entry.blocked_reason = Some("near".to_string());
                    }
                    entry.blocked_set_at = Some(now);
                }
            }
            // This reading confirmed the block, so it is no heal evidence after a restart either:
            // the block counts as set when the reading landed, after it was fetched.
            if entry.blocked_until.is_some() {
                record_agy_block_set_at(entry, now, true);
            }
        }
        let q = &mut st.accounts[pos].quota;
        q.unified5h = next.gemini.five_hour.utilization;
        q.unified5h_reset = next.gemini.five_hour.reset;
        q.unified7d = next.gemini.weekly.utilization;
        q.unified7d_reset = next.gemini.weekly.reset;
        q.agy_groups = Some(next);
        // When the meter was read, not when it landed: the restore-time heal compares it with
        // `blocked_set_at` (B-2 race guard across a restart).
        q.agy_quota_at = Some(fetched_at.min(now));
        q.updated_at = Some(now);
        st.reprioritize_if_current_unusable(now);
        true
    }
    pub fn block_agy_group(&self, account_id: u64, group: &str, duration_ms: i64) {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(pos) = st.index_of_id(account_id) else {
            return;
        };
        let groups = st.accounts[pos]
            .quota
            .agy_groups
            .get_or_insert_with(AgyGroups::default);
        if let Some(entry) = groups.get_mut(group) {
            let prev = entry.blocked_until.unwrap_or(0);
            let until = now.saturating_add(duration_ms);
            // A real exhaustion that outlasts an active "near" hold becomes the governing block
            // (reason cleared). Any block lifts only by the B-2 heal rule: a periodic reading
            // fetched after it was set that measures headroom ([`heal_agy_group_block`]); the
            // post-429 re-read of this group never lifts it. A shorter one under a near hold (the
            // near-limit capacity 429 path blocks until reset, then here for the retry delay)
            // leaves the near hold governing (JS ae43942).
            let near_governs =
                entry.blocked_reason.as_deref() == Some("near") && prev > now && prev >= until;
            if !near_governs {
                entry.blocked_reason = None;
            }
            entry.blocked_until = Some(prev.max(until));
            record_agy_block_set_at(entry, now, false);
        }
        st.reprioritize_if_current_unusable(now);
    }

    /// Ms until some account can serve `model`'s agy group again: `0` while an account is
    /// already servable (only waiting for a concurrency slot), else the soonest account's
    /// [`ManagerState::account_free_at`] (every block on it: group block, spent windows,
    /// `rate_limited_until`, capacity cooldown). `None` for no group or no known end.
    pub fn agy_recovery_ms(&self, model: Option<&str>) -> Option<i64> {
        agy_model_group(model)?;
        let mut st = self.lock_state();
        let now = now_ms();
        let ids: Vec<u64> = st
            .accounts
            .iter()
            .filter(|a| a.enabled && a.status != AccountStatus::Error)
            .map(|a| a.id)
            .collect();
        let mut soonest: Option<i64> = None;
        for id in ids {
            let ms = if st.is_available_by_id(id, model, now) {
                Some(0)
            } else {
                st.account_by_id(id)
                    .and_then(|a| st.account_free_at(a, model, now))
                    .map(|t| t - now)
            };
            if let Some(ms) = ms {
                soonest = Some(soonest.map_or(ms, |s| s.min(ms)));
            }
        }
        soonest
    }

    pub fn update_cursor_usage(&self, account_id: u64, usage: CursorUsage) -> bool {
        let mut st = self.lock_state();
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
        if let Some(ref pn) = usage.plan_name {
            st.accounts[pos].plan_type = Some(pn.clone());
        }
        st.accounts[pos].quota.unified5h = usage.utilization;
        st.accounts[pos].quota.unified5h_reset = usage.cycle_end;
        st.accounts[pos].quota.cursor_usage = Some(usage);
        true
    }

    pub fn update_gateway_credit(&self, account_id: u64, credit: GatewayCreditInfo) -> bool {
        let mut st = self.lock_state();
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
        let util = credit.utilization.or_else(|| {
            match (credit.limit, credit.limit_remaining) {
                (Some(l), Some(r)) if l > 0.0 => Some((1.0 - r / l).clamp(0.0, 1.0)),
                _ => None,
            }
        });
        // No measurable limit (unlimited key, limit removed): clear the old reading instead of
        // leaving a stale utilization that may keep the account over the threshold.
        st.accounts[pos].quota.unified7d = util;
        st.accounts[pos].quota.updated_at = Some(now_ms());
        st.accounts[pos].quota.gateway_credit = Some(credit);
        true
    }

    pub fn update_usage(&self, account_id: u64, input_tokens: u64, output_tokens: u64) {
        let mut st = self.lock_state();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.usage.total_input_tokens = a.usage.total_input_tokens.saturating_add(input_tokens);
            a.usage.total_output_tokens = a.usage.total_output_tokens.saturating_add(output_tokens);
        }
    }

    pub fn is_exhausted(&self, account_id: u64) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(a) = st.account_by_id(account_id) else {
            return false;
        };
        if a.quota.unified_status.as_deref() == Some("rejected") {
            return true;
        }
        st.is_near_quota_by_id(account_id, None, now)
    }

    pub fn is_model_exhausted(&self, account_id: u64, model: Option<&str>) -> bool {
        let Some(label) = model_quota_label(model) else {
            return false;
        };
        let mut st = self.lock_state();
        let now = now_ms();
        st.is_near_quota_by_id(account_id, None, now);
        st.is_window_near_by_id(account_id, label, now)
    }

    /// Measured near-quota on the pool windows only (5h/7d/token/request; expired windows swept
    /// first), ignoring a per-response `unified_status == "rejected"` (JS `_isNearQuota`).
    /// An unknown account reads as near (never routable).
    pub fn is_near_quota(&self, account_id: u64) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        st.is_near_quota_by_id(account_id, None, now)
    }

    /// A copy of the account's quota state (None for an unknown account).
    pub fn account_quota(&self, account_id: u64) -> Option<QuotaState> {
        self.lock_state()
            .account_by_id(account_id)
            .map(|a| a.quota.clone())
    }

    /// True while `model` is quarantined on the account (unsupported, TTL not yet passed).
    pub fn is_model_unsupported(&self, account_id: u64, model: &str) -> bool {
        let now = now_ms();
        self.lock_state()
            .account_by_id(account_id)
            .is_some_and(|a| a.unsupported_models.get(model).is_some_and(|&u| u > now))
    }

    /// Drop a per-response `unified_status` (e.g. a model-window probe 429's `rejected` while the
    /// pool windows are under the threshold — JS warmupAccount `unifiedStatus = null`).
    pub fn clear_unified_status(&self, account_id: u64) {
        let mut st = self.lock_state();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.quota.unified_status = None;
        }
    }

    /// Last effective Codex reset-credit reset (`quota.codex_reset_credit_reset_at`). A 429
    /// whose dispatch-time value differs from the response-time value metered the pre-reset
    /// window (JS `staleAfterReset`).
    pub fn codex_reset_credit_reset_at(&self, account_id: u64) -> Option<i64> {
        self.lock_state()
            .account_by_id(account_id)
            .and_then(|a| a.quota.codex_reset_credit_reset_at)
    }

    /// Outside `exclude`, is any account that takes `path` available for `model` with a free slot
    /// (JS `anyUsable`)?
    pub fn any_usable(
        &self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
        path: Option<&str>,
    ) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        st.lane(path).into_iter().any(|id| {
            !exclude.is_some_and(|e| e.contains(&id))
                && st.can_serve_by_id(id, model, now)
                && st.has_capacity_by_id(id)
        })
    }

    /// Outside `exclude`, is any account available for `model` but at its concurrency cap
    /// (JS `anyCapped`)?
    pub fn any_capped(&self, exclude: Option<&HashSet<u64>>, model: Option<&str>) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        st.any_capped(exclude, model, None, now)
    }

    /// Outside `exclude`, could any account serve `model` now or once a slot frees
    /// (JS `hasUsable(extra) || hasCapped(extra)`)? False = the request is at a real dead end.
    pub fn has_candidate(&self, exclude: Option<&HashSet<u64>>, model: Option<&str>) -> bool {
        self.has_candidate_on(None, exclude, model)
    }

    /// [`Self::has_candidate`] among the accounts that take `path`.
    pub fn has_candidate_on(
        &self,
        path: Option<&str>,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
    ) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        st.lane(path).into_iter().any(|id| {
            !exclude.is_some_and(|e| e.contains(&id)) && st.can_serve_by_id(id, model, now)
        })
    }

    pub fn mark_rate_limited(&self, account_id: u64, retry_after_seconds: u64) {
        let mut st = self.lock_state();
        let now = now_ms();
        if let Some(a) = st.account_by_id_mut(account_id) {
            if a.status == AccountStatus::Error {
                return;
            }
            let newly = a.status != AccountStatus::Throttled;
            a.status = AccountStatus::Throttled;
            let capped_ms = (retry_after_seconds as i64 * 1000).clamp(1000, RESTORED_WAIT_CAP_MS);
            a.rate_limited_until = Some(now + capped_ms);
            if newly {
                warn!(
                    "[{}] Account \"{}\" rate limited (429) — throttled for {}s",
                    a.provider.display_title(),
                    a.name,
                    capped_ms / 1000
                );
            }
        }
    }

    pub fn mark_model_unsupported(&self, account_id: u64, model: &str, ttl_ms: i64) {
        let mut st = self.lock_state();
        let now = now_ms();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.unsupported_models.retain(|_, &mut until| until > now);
            a.unsupported_models
                .insert(model.to_string(), now.saturating_add(ttl_ms));
        }
    }

    /// The provider answered that `model` does not exist (or is not for these logins) and that
    /// answer went back to the caller, who had asked for `requested` (another name when `model`
    /// was tried as its fallback). Account state is [`Self::mark_model_unsupported`]'s.
    pub fn note_model_failure(&self, model: &str, requested: &str) {
        let mut st = self.lock_state();
        let led_on = !Self::resolve_model_fallbacks(st.model_fallbacks.as_ref(), requested).is_empty();
        st.model_log.note_failure(model, requested, led_on, now_ms());
    }

    /// `model` served a caller's model request.
    pub fn note_model_served(&self, model: &str) {
        self.lock_state().model_log.note_served(model);
    }

    pub fn mark_capacity_cooldown(&self, account_id: u64, model: &str, duration_ms: i64) {
        let mut st = self.lock_state();
        let now = now_ms();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.capacity_cooldown
                .insert(model.to_string(), now.saturating_add(duration_ms));
        }
    }

    pub fn clear_capacity_cooldown(&self, account_id: u64, model: &str) {
        let mut st = self.lock_state();
        let now = now_ms();
        if let Some(a) = st.account_by_id_mut(account_id) {
            if a.capacity_cooldown.remove(model).is_some() {
                a.capacity_recovered.insert(model.to_string(), now);
            }
        }
    }

    /// True if at least one OTHER account can serve rotation right now (circuit breaker).
    pub fn has_other_available_account(&self, account_id: u64) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        st.has_other_available_by_id(account_id, now)
    }

    pub fn mark_authentication_error(&self, account_id: u64, reason: &str) {
        let mut st = self.lock_state();
        let now = now_ms();
        st.mark_auth_error_by_id(account_id, reason, now);
        if let Some(a) = st.account_by_id(account_id) {
            warn!(
                "[{}] Account \"{}\" parked: {}",
                a.provider.display_title(),
                a.name,
                redact_log_line(a.error_reason.as_deref().unwrap_or(reason))
            );
        }
    }

    pub fn mark_account_success(&self, account_id: u64) {
        let mut st = self.lock_state();
        let now = now_ms();
        let mut healed = false;
        let Some(pos) = st.index_of_id(account_id) else {
            return;
        };
        // A verified success on a Codex account recorded as "ended" proves the subscription is
        // still live: back to "scheduled", out of the subscription-ended park, persisted.
        let revived = {
            let a = &mut st.accounts[pos];
            match normalize_subscription_cancellation(a.subscription_cancellation.as_ref()) {
                Some(c) if a.provider == PoolKind::Codex && c.status == "ended" => {
                    let scheduled = SubscriptionCancellation {
                        status: "scheduled".to_string(),
                        recorded_at: c.recorded_at,
                        ends_at: c.ends_at,
                        ended_at: None,
                        evidence: None,
                    };
                    a.subscription_cancellation = Some(scheduled.clone());
                    if a.error_reason.as_deref() == Some("subscription-ended") {
                        a.status = AccountStatus::Active;
                        a.error_reason = None;
                        a.error_from_refresh = false;
                        a.error_from_usage_poll = false;
                        healed = true;
                    }
                    Some(scheduled)
                }
                _ => None,
            }
        };
        if let Some(scheduled) = revived {
            st.queue_meta(pos, AccountMetaChange::SubscriptionCancellation(Some(scheduled)));
        }
        {
            let a = &mut st.accounts[pos];
            if a.status == AccountStatus::Error && a.error_from_usage_poll {
                a.status = AccountStatus::Active;
                a.error_reason = None;
                a.error_from_refresh = false;
                healed = true;
            }
            a.error_from_usage_poll = false;
            a.usage_auth_streak = 0;
            a.refresh_unhelpful = false;
            a.auth_suspect_at = None;
            a.last_successful_at = Some(iso_from_ms(now));
        }
        if healed {
            st.drain_waiters(now);
        }
    }

    /// 401 evidence rule: called when `accepted_id` got a 2xx; `refused` maps each account ID
    /// that answered 401 on the SAME request to the timestamp that attempt was dispatched.
    /// First piece of evidence marks `auth_suspect_at`; a second independent piece dispatched
    /// AFTER `auth_suspect_at` parks as `auth-revoked` unless it is the last available account!
    pub fn note_auth_accepted(&self, accepted_id: u64, refused: &HashMap<u64, i64>) -> Vec<u64> {
        let mut st = self.lock_state();
        let now = now_ms();
        if let Some(acc) = st.account_by_id_mut(accepted_id) {
            acc.refresh_unhelpful = false;
            acc.auth_suspect_at = None;
        }
        st.auth_unjudged_logged = false;

        let title = st.provider.display_title();
        let mut parked = Vec::new();
        for (&refuser_id, &dispatched_at) in refused {
            if refuser_id == accepted_id {
                continue;
            }
            let Some(pos) = st.index_of_id(refuser_id) else {
                continue;
            };
            if st.accounts[pos].status == AccountStatus::Error {
                continue;
            }
            match st.accounts[pos].auth_suspect_at {
                None => {
                    st.accounts[pos].auth_suspect_at = Some(now);
                    info!(
                        "[{title}] \"{}\" refused (401) a request another account accepted — marked suspect",
                        st.accounts[pos].name
                    );
                }
                Some(suspect_at) if dispatched_at > suspect_at => {
                    if !st.has_other_available_by_id(refuser_id, now) {
                        error!(
                            "[{title}] \"{}\" refused (401) a second accepted request, but it is the last available account — not parked (circuit breaker)",
                            st.accounts[pos].name
                        );
                        continue;
                    }
                    st.accounts[pos].auth_suspect_at = None;
                    st.mark_auth_error_by_id(refuser_id, "auth-revoked", now);
                    warn!(
                        "[{title}] \"{}\" refused (401) a second accepted request — parked (auth-revoked)",
                        st.accounts[pos].name
                    );
                    parked.push(refuser_id);
                }
                Some(_) => {}
            }
        }
        parked
    }

    pub fn end_if_cancellation_passed(&self, account_id: u64) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
        let a = &st.accounts[pos];
        if a.provider != PoolKind::Codex {
            return false;
        }
        let Some(c) = normalize_subscription_cancellation(a.subscription_cancellation.as_ref())
        else {
            return false;
        };
        if c.status != "scheduled" || c.ends_at.is_none() || !cancellation_is_due(Some(&c), now) {
            return false;
        }
        st.mark_auth_error_by_id(account_id, "auth-revoked", now);
        true
    }

    pub fn mark_refresh_unhelpful(&self, account_id: u64) {
        let mut st = self.lock_state();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.refresh_unhelpful = true;
        }
    }

    pub fn is_refresh_unhelpful(&self, account_id: u64) -> bool {
        let st = self.lock_state();
        st.account_by_id(account_id)
            .is_some_and(|a| a.refresh_unhelpful)
    }

    /// Record a Codex `/wham/usage` 401/403 poll failure; returns true if threshold reached and
    /// caller should perform forced refresh + confirm re-poll.
    pub fn record_codex_usage_auth_failure(
        &self,
        account_id: u64,
        threshold: usize,
        min_interval_ms: i64,
    ) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(a) = st.account_by_id_mut(account_id) else {
            return false;
        };
        // Already parked: polls continue only for recovery, the streak does not grow.
        if a.status == AccountStatus::Error {
            return false;
        }
        if min_interval_ms > 0 && now - a.last_usage_auth_count_at < (min_interval_ms * 9 / 10) {
            return false;
        }
        a.last_usage_auth_count_at = now;
        a.usage_auth_streak += 1;
        if a.usage_auth_streak < threshold.max(1) {
            return false;
        }
        // Escalating consumes the streak: whatever the confirmation decides, the next
        // escalation needs a fresh streak (JS watchCodexAuthOutcome).
        a.usage_auth_streak = 0;
        true
    }

    /// Codex usage-poll confirmation, step 1 aftermath (JS confirmCodexAuthFailure): when the
    /// forced refresh itself parked the account (`refresh-failed`, `error_from_refresh`), that
    /// park belongs to this escalation and becomes poll-healable. A park the request path made
    /// meanwhile keeps its stricter healing. Returns true when the account is (now) parked, so
    /// the caller stops the confirmation.
    pub fn claim_refresh_park_for_usage_poll(&self, account_id: u64) -> bool {
        let mut st = self.lock_state();
        let Some(a) = st.account_by_id_mut(account_id) else {
            return true;
        };
        if a.status != AccountStatus::Error {
            return false;
        }
        if a.error_from_refresh {
            a.error_from_usage_poll = true;
        }
        true
    }

    /// Park a Codex account via the usage-poll watchdog, respecting the last-account circuit breaker.
    /// An account another path parked while the confirmation re-poll was in flight is left alone
    /// (returns false): that park keeps its own healing rules.
    pub fn park_from_codex_usage_watchdog(&self, account_id: u64, reason: &str) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        if st
            .account_by_id(account_id)
            .is_none_or(|a| a.status == AccountStatus::Error)
        {
            return false;
        }
        if !st.has_other_available_by_id(account_id, now) {
            return false;
        }
        st.mark_auth_error_by_id(account_id, reason, now);
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.error_from_usage_poll = true;
            a.usage_auth_streak = 0;
        }
        true
    }

    /// Codex reset credits: pick best exhausted candidate(s) eligible for automatic redemption.
    pub fn rank_codex_reset_credit_candidates(
        &self,
        cfg: &CodexResetCreditsConfig,
        model: Option<&str>,
    ) -> Vec<AcquiredAccount> {
        let ids: Vec<u64> = self.lock_state().accounts.iter().map(|a| a.id).collect();
        let in_flight: HashSet<u64> = ids
            .iter()
            .copied()
            .filter(|&id| self.reset_credit_in_flight(id))
            .collect();
        let mut st = self.lock_state();
        let now = now_ms();
        let elig = ResetCreditEligibility { cfg, model };
        let mut cands: Vec<(i64, i64, usize, AcquiredAccount)> = Vec::new();
        for id in ids {
            if st
                .reset_credit_eligibility(id, &elig, in_flight.contains(&id), now)
                .is_err()
            {
                continue;
            }
            if let Some(a) = st.account_by_id(id) {
                let credits = a.quota.codex_reset_credits.unwrap_or(0);
                let reset = a.quota.unified7d_reset.unwrap_or(0);
                cands.push((credits, reset, a.index, AcquiredAccount::from(a)));
            }
        }
        cands.sort_by(|x, y| y.0.cmp(&x.0).then_with(|| y.1.cmp(&x.1)).then_with(|| x.2.cmp(&y.2)));
        cands.into_iter().map(|c| c.3).collect()
    }

    /// Why each Codex account is (not) an automatic reset-credit candidate (`name:reason`).
    pub fn describe_codex_reset_credit_candidates(
        &self,
        cfg: &CodexResetCreditsConfig,
        model: Option<&str>,
    ) -> Vec<String> {
        let ids: Vec<u64> = self.lock_state().accounts.iter().map(|a| a.id).collect();
        let in_flight: HashSet<u64> = ids
            .iter()
            .copied()
            .filter(|&id| self.reset_credit_in_flight(id))
            .collect();
        let mut st = self.lock_state();
        let now = now_ms();
        let elig = ResetCreditEligibility { cfg, model };
        let mut out = Vec::new();
        for id in ids {
            let Some(name) = st
                .account_by_id(id)
                .filter(|a| a.provider == PoolKind::Codex)
                .map(|a| a.name.clone())
            else {
                continue;
            };
            let reason = match st.reset_credit_eligibility(id, &elig, in_flight.contains(&id), now) {
                Ok(true) => "in-flight",
                Ok(false) => "ok",
                Err(r) => r,
            };
            out.push(format!("{name}:{reason}"));
        }
        out
    }

    fn reset_credit_flight(&self, account_id: u64) -> Arc<ResetCreditFlight> {
        // Same lock order and removal rule as `refresh_lock`.
        let st = self.lock_state();
        let mut map = self.reset_credit_flights.lock().unwrap();
        if st.account_by_id(account_id).is_none() {
            return map.get(&account_id).cloned().unwrap_or_default();
        }
        map.entry(account_id).or_default().clone()
    }

    fn reset_credit_in_flight(&self, account_id: u64) -> bool {
        let flight = self
            .reset_credit_flights
            .lock()
            .unwrap()
            .get(&account_id)
            .cloned();
        flight.is_some_and(|f| f.lock.try_lock().is_err())
    }

    /// One Codex reset-credit redemption on one account, single-flight per account (JS
    /// `redeemCodexResetCredit`). With `eligibility` the automatic-policy guards apply (a caller
    /// arriving while another redemption is in flight skips the ledger guards and shares that
    /// redemption's result); `None` is the operator path (no guards). Order: refresh the token,
    /// refuse an unusable credential (`token_refresh_failed`), stamp the durable "pending" intent
    /// and call `on_ledger`, `consume` with the fresh credential, fold the outcome in and call
    /// `on_ledger` again. Returns `None` when no attempt was made. A redemption the leader was
    /// cleared for runs to its end even when every caller is dropped (`run_to_end`).
    pub async fn redeem_codex_reset_credit<C, CF, L>(
        &self,
        account_id: u64,
        eligibility: Option<ResetCreditEligibility<'_>>,
        consume: C,
        on_ledger: L,
    ) -> Option<ResetCreditRedeemResult>
    where
        C: FnOnce(AcquiredAccount) -> CF + Send + 'static,
        CF: Future<Output = ResetCreditOutcome> + Send + 'static,
        L: Fn() + Send + 'static,
    {
        if self.pool_kind() != PoolKind::Codex {
            return None;
        }
        let flight = self.reset_credit_flight(account_id);
        let generation_before = flight.generation.load(Ordering::Acquire);
        let guard = match flight.lock.clone().try_lock_owned() {
            Ok(g) => g,
            Err(_) => {
                // Joinable in-flight redemption: only the request-side guards apply.
                if let Some(ref elig) = eligibility {
                    let mut st = self.lock_state();
                    let now = now_ms();
                    st.reset_credit_eligibility(account_id, elig, true, now).ok()?;
                }
                let g = flight.lock.clone().lock_owned().await;
                if flight.generation.load(Ordering::Acquire) != generation_before {
                    let shared = flight.last.lock().unwrap().clone();
                    if let Some(mut r) = shared {
                        r.joined = true;
                        return Some(r);
                    }
                }
                g
            }
        };
        // Leader: re-judge under the flight lock (another flight may have just finished).
        {
            let mut st = self.lock_state();
            let now = now_ms();
            let a = st.account_by_id(account_id)?;
            if a.provider != PoolKind::Codex || a.account_type != "oauth" {
                return None;
            }
            if let Some(ref elig) = eligibility {
                st.reset_credit_eligibility(account_id, elig, false, now).ok()?;
            }
        }
        let this = self.clone();
        self.run_to_end(async move {
            let result = this.redeem_holding_flight(account_id, consume, on_ledger).await?;
            *flight.last.lock().unwrap() = Some(result.clone());
            flight.generation.fetch_add(1, Ordering::AcqRel);
            drop(guard);
            Some(result)
        })
        .await
        .flatten()
    }

    /// The redemption itself, from the token refresh to the recorded outcome; its task holds the
    /// account's flight lock.
    async fn redeem_holding_flight<C, CF, L>(
        &self,
        account_id: u64,
        consume: C,
        on_ledger: L,
    ) -> Option<ResetCreditRedeemResult>
    where
        C: FnOnce(AcquiredAccount) -> CF,
        CF: Future<Output = ResetCreditOutcome>,
        L: Fn(),
    {
        let _ = self.ensure_token_fresh(account_id, false).await;
        let acct = {
            let mut st = self.lock_state();
            let now = now_ms();
            let pos = st.index_of_id(account_id)?;
            let a = &st.accounts[pos];
            let usable = !a.credential.is_empty()
                && a.status != AccountStatus::Error
                && !is_token_expiring_soon(a.expires_at, 5 * 60 * 1000);
            if usable {
                let a = &mut st.accounts[pos];
                a.quota.codex_reset_credit_last_at = Some(now);
                a.quota.codex_reset_credit_last_outcome = Some("pending".to_string());
                Ok(AcquiredAccount::from(&*a))
            } else {
                Err((a.status, a.name.clone()))
            }
        };
        Some(match acct {
            Err((status, name)) => {
                let outcome = ResetCreditOutcome {
                    ok: false,
                    code: "token_refresh_failed".to_string(),
                    windows_reset: None,
                    status: None,
                    redeem_request_id: String::new(),
                    error: None,
                };
                self.apply_reset_credit_outcome(account_id, &outcome);
                warn!(
                    "[{}] Reset credit on account \"{name}\" skipped — credential unusable (status {})",
                    PoolKind::Codex.display_title(),
                    status.as_str()
                );
                on_ledger();
                ResetCreditRedeemResult {
                    reset: false,
                    kind: ResetCreditOutcomeKind::NoSpend,
                    outcome,
                    joined: false,
                }
            }
            Ok(acct) => {
                on_ledger();
                let name = acct.name.clone();
                let outcome = consume(acct).await;
                let reset = self.apply_reset_credit_outcome(account_id, &outcome);
                let kind = classify_reset_credit_outcome(&outcome);
                let title = PoolKind::Codex.display_title();
                if reset {
                    info!(
                        "[{title}] Reset credit on account \"{name}\" redeemed — windows reset ({:?})",
                        outcome.windows_reset
                    );
                } else {
                    warn!(
                        "[{title}] Reset credit on account \"{name}\" not applied: {} ({kind:?})",
                        redact_log_line(&outcome.code)
                    );
                }
                on_ledger();
                ResetCreditRedeemResult {
                    reset,
                    kind,
                    outcome,
                    joined: false,
                }
            }
        })
    }

    pub fn mark_reset_credit_pending(&self, account_id: u64) {
        let mut st = self.lock_state();
        let now = now_ms();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.quota.codex_reset_credit_last_at = Some(now);
            a.quota.codex_reset_credit_last_outcome = Some("pending".to_string());
        }
    }

    pub fn apply_reset_credit_outcome(
        &self,
        account_id: u64,
        outcome: &ResetCreditOutcome,
    ) -> bool {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(a) = st.account_by_id_mut(account_id) else {
            return false;
        };
        a.quota.codex_reset_credit_last_at = Some(now);
        a.quota.codex_reset_credit_last_outcome = Some(outcome.code.clone());
        if outcome.code == "no_credit" {
            a.quota.codex_reset_credits = Some(0);
            return false;
        }
        if outcome.code != "reset" {
            return false;
        }
        if let Some(c) = a.quota.codex_reset_credits {
            a.quota.codex_reset_credits = Some((c - 1).max(0));
        }
        a.quota.codex_reset_credits_consumed += 1;
        if outcome.windows_reset == Some(0) {
            a.quota.codex_reset_credit_last_outcome = Some("reset_no_windows".to_string());
            return false;
        }
        a.quota.unified5h = Some(0.0);
        a.quota.unified7d = Some(0.0);
        a.quota.unified_status = None;
        a.quota.codex_reset_credit_reset_at = Some(now);
        if a.status == AccountStatus::Throttled {
            a.status = AccountStatus::Active;
            a.rate_limited_until = None;
        }
        st.drain_waiters(now);
        true
    }

    /// The per-account refresh single-flight lock (created on first use).
    fn refresh_lock(&self, account_id: u64) -> Arc<tokio::sync::Mutex<()>> {
        // The state lock is held across the map update so a removal (which drops the entry
        // after its state lock) can never be followed by a late re-insert. Lock order: state,
        // then map; nothing takes them the other way round.
        let st = self.lock_state();
        let mut map = self.refresh_locks.lock().unwrap();
        if st.account_by_id(account_id).is_none() {
            // Removed (or never existed): an unregistered lock, nothing left behind.
            return map
                .get(&account_id)
                .cloned()
                .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
        }
        map.entry(account_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Drop the per-account single-flight entries (refresh lock, reset-credit flight) of
    /// removed accounts and tell the `on_accounts_removed` hook. Account ids are never reused,
    /// so a holder of a dropped entry finishes on its own copy and nobody else can contend on it.
    fn forget_account_flights(&self, removed: &[u64]) {
        if removed.is_empty() {
            return;
        }
        self.refresh_locks
            .lock()
            .unwrap()
            .retain(|id, _| !removed.contains(id));
        self.reset_credit_flights
            .lock()
            .unwrap()
            .retain(|id, _| !removed.contains(id));
        let hook = self.accounts_removed_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(removed);
        }
    }

    /// Coalesced single-flight OAuth token refresh per account.
    /// Returns updated `RefreshedTokens` when a refresh occurred, or `None` when already fresh.
    pub async fn ensure_token_fresh(
        &self,
        account_id: u64,
        force: bool,
    ) -> Result<Option<RefreshedTokens>, RefreshError> {
        let guard = self.refresh_lock(account_id).lock_owned().await;
        self.refresh_holding_lock(guard, account_id, force).await
    }

    /// Forced refresh after an upstream 401, coalesced across concurrent 401s on one account.
    /// Inside the account's refresh lock: when the account no longer holds `failed_credential`
    /// (another 401 handler, the sweep, or a disk sync replaced it while this caller waited),
    /// the current token set is returned without any network refresh, so N concurrent 401s on
    /// a rotating-refresh provider (Grok, Codex) rotate the refresh token once, not N times.
    /// Otherwise it behaves exactly like `ensure_token_fresh(account_id, true)`.
    pub async fn ensure_token_fresh_if_matching(
        &self,
        account_id: u64,
        failed_credential: &str,
    ) -> Result<Option<RefreshedTokens>, RefreshError> {
        let guard = self.refresh_lock(account_id).lock_owned().await;
        {
            let st = self.lock_state();
            let Some(a) = st.account_by_id(account_id) else {
                return Ok(None);
            };
            if !a.credential.is_empty() && a.credential != failed_credential {
                return Ok(Some(live_tokens(a)));
            }
        }
        self.refresh_holding_lock(guard, account_id, true).await
    }

    /// Refresh the account if it is due, holding its refresh lock (`guard`) until the refresh
    /// has ended. The refresh itself runs in its own task (`run_to_end`): a caller dropped
    /// mid-refresh leaves it running, and the next caller waits on the lock for its result.
    async fn refresh_holding_lock(
        &self,
        guard: tokio::sync::OwnedMutexGuard<()>,
        account_id: u64,
        force: bool,
    ) -> Result<Option<RefreshedTokens>, RefreshError> {
        let Some(job) = self.plan_refresh(account_id, force)? else {
            return Ok(None);
        };
        let this = self.clone();
        self.run_to_end(async move {
            let _guard = guard;
            this.run_refresh(job).await
        })
        .await
        .unwrap_or_else(|| Err(RefreshError::new("token refresh stopped with the runtime")))
    }

    /// Whether the account needs a refresh now (`None` = nothing to refresh), and from what.
    /// `Err` when it needs one but its refresh token was already refused (`invalid_grant`): the
    /// answer is known, so nothing is sent until the account holds another refresh token.
    fn plan_refresh(&self, account_id: u64, force: bool) -> Result<Option<RefreshJob>, RefreshError> {
        let mut st = self.lock_state();
        let now = now_ms();
        let Some(a) = st.account_by_id_mut(account_id) else {
            return Ok(None);
        };
        if a.account_type != "oauth" {
            return Ok(None);
        }
        if a.provider == PoolKind::Cursor {
            if a.status != AccountStatus::Error
                && a.expires_at
                    .and_then(|e| normalize_expires_at(Some(e)))
                    .is_some_and(|e| now >= e)
            {
                st.mark_auth_error_by_id(account_id, "refresh-failed", now);
            }
            return Ok(None);
        }
        let Some(refresh_token) = a.refresh_token.clone().filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        if !force && !is_token_expiring_soon(a.expires_at, 5 * 60 * 1000) {
            return Ok(None);
        }
        if a.refresh_token_refused() {
            // Refused while its access token still served: parked once that has run out too.
            if a.access_token_lapsed(now) && a.refresh_refusal_is_news(now) {
                st.mark_auth_error_by_id(account_id, "refresh-failed", now);
            }
            return Err(RefreshError {
                terminal_authentication: true,
                ..RefreshError::new("the refresh token was already refused (invalid_grant); sign in again")
            });
        }
        Ok(Some(RefreshJob {
            account_id,
            provider: a.provider,
            refresh_token,
            prev_cred: a.credential.clone(),
            endpoints: st.endpoints.clone(),
        }))
    }

    /// The refresh itself: ask the token endpoint, record the answer in memory and hand it to the
    /// `on_token_refresh` hook. Runs only inside [`Self::run_to_end`].
    async fn run_refresh(&self, job: RefreshJob) -> Result<Option<RefreshedTokens>, RefreshError> {
        let RefreshJob {
            account_id,
            provider,
            refresh_token,
            prev_cred,
            endpoints,
        } = job;
        let res = match provider {
            PoolKind::Anthropic => {
                refresh_access_token(&refresh_token, endpoints.anthropic_token_url.as_deref()).await
            }
            PoolKind::Codex => {
                refresh_codex_access_token(&refresh_token, endpoints.codex_token_url.as_deref())
                    .await
            }
            PoolKind::Agy => self.refresh_agy_with_recovery(&refresh_token, &endpoints).await,
            PoolKind::Grok => {
                refresh_grok_access_token(
                    &refresh_token,
                    endpoints.grok_client_id.as_deref(),
                    endpoints.grok_token_url.as_deref(),
                )
                .await
            }
            PoolKind::Cursor | PoolKind::Gateway => return Ok(None),
        };

        let mut st = self.lock_state();
        let now = now_ms();
        match res {
            Ok(tokens) => {
                let mut healed = false;
                let mut event = None;
                if let Some(a) = st.account_by_id_mut(account_id) {
                    // Removed meanwhile, or another path (disk sync, import) already replaced the
                    // credential we refreshed from: this late result must not win, nor be persisted.
                    if a.credential != prev_cred || a.refresh_token.as_deref() != Some(&refresh_token)
                    {
                        return Ok(None);
                    }
                    let previous_uuid = a.account_uuid.clone();
                    // Same rules as `config::apply_oauth_tokens` (the disk copy): an absent or
                    // empty optional value keeps the held one, and the expiry is normalized to ms.
                    let tokens = normalized_tokens(&tokens);
                    a.credential = tokens.access_token.clone();
                    if let Some(ref rt) = tokens.refresh_token {
                        a.refresh_token = Some(rt.clone());
                    }
                    if let Some(exp) = tokens.expires_at {
                        a.expires_at = Some(exp);
                    }
                    if let Some(ref idt) = tokens.id_token {
                        a.id_token = Some(idt.clone());
                    }
                    if let Some(ref pt) = tokens.plan_type {
                        a.plan_type = Some(pt.clone());
                    }
                    if let Some(ref aid) = tokens.account_id {
                        a.account_id = Some(aid.clone());
                        a.account_uuid = Some(aid.clone());
                    }
                    if let Some(ref email) = tokens.email {
                        a.email = Some(email.clone());
                    }
                    info!(
                        "[{}] OAuth token refreshed for account \"{}\"",
                        provider.display_title(),
                        a.name
                    );
                    if a.status == AccountStatus::Error && a.error_from_refresh {
                        a.status = AccountStatus::Active;
                        a.error_from_refresh = false;
                        a.error_reason = None;
                        a.error_from_usage_poll = false;
                        healed = true;
                    }
                    a.refresh_retry_at = None;
                    a.refresh_unhelpful = false;
                    let refresh_event = TokenRefreshEvent {
                        account_id,
                        config_id: a.config_id.clone(),
                        // The identity the stored config still has (the refresh may re-key it).
                        account_uuid: previous_uuid,
                        name: a.name.clone(),
                        previous_access_token: prev_cred,
                        previous_refresh_token: Some(refresh_token),
                        new_tokens: RefreshedTokens {
                            refresh_token: a.refresh_token.clone(),
                            ..tokens.clone()
                        },
                    };
                    a.record_token_rotation(&refresh_event);
                    event = Some(refresh_event);
                }
                if healed {
                    st.drain_waiters(now);
                }
                drop(st);
                // What the account now holds (normalized, an unrotated refresh token kept).
                let held = event
                    .as_ref()
                    .map(|e| e.new_tokens.clone())
                    .unwrap_or_else(|| normalized_tokens(&tokens));
                if let Some(event) = event {
                    let hook = self.token_refresh_hook.lock().unwrap().clone();
                    if let Some(hook) = hook {
                        hook(event);
                    }
                }
                Ok(Some(held))
            }
            Err(err) => {
                let Some(pos) = st.index_of_id(account_id) else {
                    return Err(err);
                };
                warn!(
                    "[{}] OAuth token refresh failed for account \"{}\": {}",
                    provider.display_title(),
                    st.accounts[pos].name,
                    redact_log_line(&err.message)
                );
                // Removed meanwhile is handled above; another path (disk sync, import, a newer
                // refresh) replaced the credential we refreshed from: the failure of the old
                // refresh token says nothing about the account now.
                {
                    let a = &st.accounts[pos];
                    if a.credential != prev_cred
                        || a.refresh_token.as_deref() != Some(refresh_token.as_str())
                    {
                        return Err(err);
                    }
                }
                // Judge expiry on the account's current expiry, not the pre-await snapshot.
                let expired = st.accounts[pos].access_token_lapsed(now);
                st.accounts[pos].refresh_retry_at = Some(now + REFRESH_SWEEP_RETRY_MS);
                if err.refresh_token_refused() {
                    st.accounts[pos].refused_refresh_token = Some(refresh_token);
                }
                // Only a refused login is the account's fault; an endpoint that could not be
                // reached or answered 429/5xx never parks it. agy: a refused OAuth client
                // (invalid_client even after the recovery hook) parks only a lapsed token.
                // Claude: a refused login keeps serving on its access token until that lapses.
                let terminal = match provider {
                    PoolKind::Anthropic => err.terminal_authentication && expired,
                    PoolKind::Agy => err.terminal_authentication || (err.invalid_client && expired),
                    _ => err.terminal_authentication,
                };
                if terminal && st.accounts[pos].refresh_refusal_is_news(now) {
                    st.mark_auth_error_by_id(account_id, "refresh-failed", now);
                }
                Err(err)
            }
        }
    }

    /// agy refresh with OAuth client recovery (JS `_refreshAgy`). `invalid_client` means the
    /// CLIENT is wrong (a bad binary-scan pick, a rotated secret), not the account: re-resolve
    /// it once through the recovery hook (coalesced across accounts, paused
    /// [`AGY_RECOVER_PAUSE_MS`] after a failed attempt) and retry once with the new client.
    /// A still-refused client fails just this refresh (`invalid_client` stays set).
    async fn refresh_agy_with_recovery(
        &self,
        refresh_token: &str,
        endpoints: &RefreshEndpoints,
    ) -> Result<RefreshedTokens, RefreshError> {
        let cached = (
            endpoints.agy_client_id.clone(),
            endpoints.agy_client_secret.clone(),
        );
        let token_url = endpoints.agy_token_url.clone();
        let err = match refresh_agy_access_token(
            refresh_token,
            cached.0.as_deref(),
            cached.1.as_deref(),
            token_url.as_deref(),
        )
        .await
        {
            Err(e) if e.invalid_client => e,
            other => return other,
        };
        let current = {
            let _flight = self.agy_recover_lock.lock().await;
            // Another caller may have re-resolved the client while we waited for the flight.
            if self.agy_oauth_client() == cached {
                let hook = self.agy_recover_hook.lock().unwrap().clone();
                let paused = now_ms() < self.lock_state().agy_recover_paused_until;
                let Some(hook) = hook.filter(|_| !paused) else {
                    return Err(err);
                };
                if cached.0.is_some() && cached.1.is_some() {
                    error!("[TeamAgy] The token endpoint refused the cached OAuth client (invalid_client) — re-resolving it");
                } else {
                    error!("[TeamAgy] No OAuth client is configured — resolving it");
                }
                let resolved = hook(cached.1.clone()).await.and_then(|pair| {
                    let id = pair.client_id.trim().to_string();
                    let secret = pair.client_secret.trim().to_string();
                    if id.is_empty() || secret.is_empty() {
                        anyhow::bail!("no OAuth client was resolved");
                    }
                    Ok((id, secret))
                });
                let mut st = self.lock_state();
                match resolved {
                    Ok((id, secret)) => {
                        st.endpoints.agy_client_id = Some(id);
                        st.endpoints.agy_client_secret = Some(secret);
                        info!("[TeamAgy] OAuth client re-resolved");
                    }
                    Err(e) => {
                        st.agy_recover_paused_until = now_ms() + AGY_RECOVER_PAUSE_MS;
                        error!(
                            "[TeamAgy] Could not re-resolve the OAuth client: {}",
                            redact_log_line(&format!("{e:#}"))
                        );
                    }
                }
            }
            self.agy_oauth_client()
        };
        if current == cached {
            return Err(err);
        }
        let retried = refresh_agy_access_token(
            refresh_token,
            current.0.as_deref(),
            current.1.as_deref(),
            token_url.as_deref(),
        )
        .await;
        if retried.as_ref().is_err_and(|e| e.invalid_client) {
            // The re-resolved client is refused too: a failed recovery like any other. Without
            // the pause every later refresh would re-run the (binary scan + probe) recovery.
            // A newer client adopted meanwhile (disk sync clears the pause) is left alone.
            let mut st = self.lock_state();
            if st.endpoints.agy_client_id == current.0 && st.endpoints.agy_client_secret == current.1
            {
                st.agy_recover_paused_until = now_ms() + AGY_RECOVER_PAUSE_MS;
            }
            error!("[TeamAgy] The re-resolved OAuth client was refused as well (invalid_client); set agyOAuthClientSecret in the TeamAgy config");
        }
        retried
    }

    /// Background token sweep: refresh every OAuth account whose token lapsed or is about to
    /// (disabled accounts included, so their refresh chain never goes stale), plus error accounts
    /// with unknown expiry. Accounts inside their failed-refresh backoff (`refresh_retry_at`) and
    /// parked ones whose refresh token was refused are skipped. Single-flight: an overlapping call returns 0 at once. Returns the number of targets.
    pub async fn refresh_lapsed_tokens(&self) -> usize {
        if self
            .sweep_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return 0;
        }
        let _reset = SweepFlagReset(self.sweep_in_flight.clone());
        let targets: Vec<(u64, bool)> = {
            let st = self.lock_state();
            let now = now_ms();
            st.accounts
                .iter()
                .filter(|a| {
                    a.account_type == "oauth"
                        && a.refresh_token.as_deref().is_some_and(|s| !s.is_empty())
                        && a.refresh_retry_at.is_none_or(|t| now >= t)
                        && !(a.refresh_token_refused() && !a.refresh_refusal_is_news(now))
                        && (a.status == AccountStatus::Error
                            || is_token_expiring_soon(a.expires_at, 5 * 60 * 1000))
                })
                // A still-valid error account is a no-op unless its expiry is unknown, so a
                // request-rejected account is not rotated on every sweep.
                .map(|a| (a.id, a.status == AccountStatus::Error && a.expires_at.is_none()))
                .collect()
        };
        for &(id, force) in &targets {
            // A failure keeps the account parked until a later sweep (after its backoff) succeeds.
            let _ = self.ensure_token_fresh(id, force).await;
        }
        targets.len()
    }

    /// Adopt the newer credential another process wrote to disk (a refresh-persist CAS conflict).
    /// Kept out when the disk credential is strictly staler than the live one. Returns true when taken.
    pub fn adopt_disk_tokens(&self, account_id: u64, disk: &AccountConfig) -> bool {
        let mut st = self.lock_state();
        let Some(a) = st.account_by_id_mut(account_id) else {
            return false;
        };
        if !a.adopt_stored_credential(disk) {
            return false;
        }
        info!(
            "[{}] Kept newer disk credential for account \"{}\"",
            a.provider.display_title(),
            a.name
        );
        st.drain_waiters(now_ms());
        true
    }

    /// True while the account still holds exactly this credential (a pending save is still ours to make).
    pub fn still_holds_tokens(
        &self,
        account_id: u64,
        access_token: &str,
        refresh_token: Option<&str>,
    ) -> bool {
        let st = self.lock_state();
        st.accounts.iter().any(|a| {
            a.id == account_id
                && a.credential == access_token
                && a.refresh_token.as_deref() == refresh_token
        })
    }

    /// Take the account's unsaved rotation chain for one disk-write round, clearing its `dirty`
    /// flag. Returns `None` when the account is gone or has no unsaved rotation chain.
    pub fn take_token_save_plan(&self, account_id: u64) -> Option<TokenSavePlan> {
        let mut st = self.lock_state();
        let a = st.account_by_id_mut(account_id)?;
        let chain = a.rotation_chain.as_mut()?;
        chain.dirty = false;
        let links = chain.links.clone();
        let event = chain.newest.clone();
        let ours = a.credential == event.new_tokens.access_token
            && a.refresh_token.as_deref() == event.new_tokens.refresh_token.as_deref();
        Some(TokenSavePlan { links, event, ours })
    }

    /// Apply the outcome of one disk-write round to the account's rotation chain.
    ///
    /// On a CAS conflict (`conflict == true`), adopts the other writer's disk credential (unless
    /// strictly staler than live) and restarts the chain from what is on disk. Trims links
    /// preceding what is now on disk while keeping refreshes that joined during the round,
    /// returning [`TokenSaveRound::Again`] if a refresh joined (`dirty`) or dropping the chain
    /// and returning [`TokenSaveRound::Done`].
    pub fn settle_token_save(
        &self,
        account_id: u64,
        plan_links_len: usize,
        outcome: Option<&PersistedTokens>,
    ) -> TokenSaveRound {
        let mut st = self.lock_state();
        let Some(a) = st.account_by_id_mut(account_id) else {
            return TokenSaveRound::Done;
        };
        let mut adopted_conflict = false;
        if let Some(PersistedTokens {
            account: disk,
            conflict: true,
        }) = outcome
        {
            if a.adopt_stored_credential_inner(disk, false) {
                info!(
                    "[{}] Kept newer disk credential for account \"{}\"",
                    a.provider.display_title(),
                    a.name
                );
                adopted_conflict = true;
            }
        }
        if adopted_conflict {
            st.drain_waiters(now_ms());
        }
        let Some(a) = st.account_by_id_mut(account_id) else {
            return TokenSaveRound::Done;
        };
        let Some(chain) = a.rotation_chain.as_mut() else {
            return TokenSaveRound::Done;
        };
        if let Some(PersistedTokens { account: disk, .. }) = outcome {
            if let Some(access) = disk.access_token.as_deref().filter(|s| !s.is_empty()) {
                let on_disk = credential_pair(access, disk.refresh_token.as_deref());
                // Links before the disk value can no longer be on disk; refreshes that joined
                // during the round (after the plan's links) stay.
                let joined = chain.links.split_off(plan_links_len.min(chain.links.len()));
                let from_disk = chain.links.iter().position(|l| *l == on_disk);
                chain.links = match from_disk {
                    Some(i) => chain.links.split_off(i),
                    None => vec![on_disk],
                };
                for link in joined {
                    if !chain.links.contains(&link) {
                        chain.links.push(link);
                    }
                }
            }
            if let Some(uuid) = disk.account_uuid.as_deref().filter(|s| !s.is_empty()) {
                chain.newest.account_uuid = Some(uuid.to_string());
            }
        }
        if chain.dirty {
            TokenSaveRound::Again
        } else {
            a.rotation_chain = None;
            TokenSaveRound::Done
        }
    }

    /// True while the account has an unsaved rotation chain waiting to settle on disk.
    pub fn has_pending_token_save(&self, account_id: u64) -> bool {
        let st = self.lock_state();
        st.account_by_id(account_id)
            .is_some_and(|a| a.rotation_chain.is_some())
    }

    /// True when a persister writer waiting to retry should wake now — either another refresh
    /// joined (`dirty`) or the account / chain is gone.
    pub fn token_save_needs_wake(&self, account_id: u64) -> bool {
        let st = self.lock_state();
        st.account_by_id(account_id)
            .and_then(|a| a.rotation_chain.as_ref())
            .is_none_or(|chain| chain.dirty)
    }

    /// Snapshot of the account's unsaved rotation-chain links (`None` when no save is pending).
    pub fn token_rotation_chain_links(&self, account_id: u64) -> Option<Vec<CredentialPair>> {
        let st = self.lock_state();
        st.account_by_id(account_id)?
            .rotation_chain
            .as_ref()
            .map(|chain| chain.links.clone())
    }

    /// Snapshot of the newest access token queued in the account's unsaved rotation chain
    /// (`None` when no save is pending).
    pub fn token_rotation_chain_newest_access_token(&self, account_id: u64) -> Option<String> {
        let st = self.lock_state();
        st.account_by_id(account_id)?
            .rotation_chain
            .as_ref()
            .map(|chain| chain.newest.new_tokens.access_token.clone())
    }

    /// Apply the xAI `/v1/user` lookup: subscription tier, email, team, and (only when unset) the user id.
    pub fn update_grok_user_meta(&self, account_id: u64, user: &GrokUser) {
        let non_empty = |v: &Option<String>| v.clone().filter(|s| !s.trim().is_empty());
        let mut st = self.lock_state();
        let Some(a) = st.account_by_id_mut(account_id) else {
            return;
        };
        if let Some(tier) = non_empty(&user.tier) {
            a.plan_type = Some(tier);
        }
        if let Some(email) = non_empty(&user.email) {
            a.email = Some(email);
        }
        if let Some(team) = non_empty(&user.team_id) {
            a.team_id = Some(team);
        }
        if a.account_uuid.as_deref().is_none_or(|s| s.trim().is_empty()) {
            if let Some(uid) = non_empty(&user.user_id) {
                a.account_uuid = Some(uid);
            }
        }
    }

    /// Sync accounts from a reloaded `TeamProxyConfig` on disk without losing live quota state
    /// or overwriting newer refreshed credentials with staler disk tokens. A disk credential that
    /// matches any link of the account's own unsaved rotation chain was written or refreshed past
    /// by this manager and is never adopted; any other disk credential is adopted as usual.
    pub fn sync_accounts_from_disk(&self, disk: &TeamProxyConfig) -> usize {
        let mut st = self.lock_state();
        let now = now_ms();
        let mut added = 0usize;
        let mut removed_ids = Vec::new();
        let pool = st.provider;
        let title = pool.display_title();
        let limits = PoolLimits::from_config(disk, pool);
        st.switch_threshold = limits.switch_threshold;
        st.reeval_interval_ms = limits.reeval_interval_ms;
        st.max_concurrent_default = limits.max_concurrent_default;
        st.max_queue_depth = limits.max_queue_depth;
        st.quota_stale_ms = limits.quota_stale_ms;
        st.model_fallbacks = disk.model_fallbacks.clone();

        // 1. Remove accounts no longer on disk (remove_at keeps the current/manual/serving
        //    references and affinity pointing at the same accounts after the re-index).
        for i in (0..st.accounts.len()).rev() {
            let cid = st.accounts[i].config_id.as_str();
            let uuid = st.accounts[i].account_uuid.as_deref();
            let name = st.accounts[i].name.as_str();
            let exists = disk.accounts.iter().any(|da| {
                same_account_identity(
                    Some(da.id.as_str()),
                    da.account_uuid.as_deref(),
                    &da.name,
                    Some(cid),
                    uuid,
                    name,
                )
            });
            if !exists {
                let removed = st.remove_at(i);
                info!("[{title}] Removed account \"{}\" from live config", removed.name);
                removed_ids.push(removed.id);
            }
        }

        // 2. Add new or update existing accounts.
        for da in &disk.accounts {
            let pos = find_live_account_by_identity(
                &st.accounts,
                Some(da.id.as_str()),
                da.account_uuid.as_deref(),
                &da.name,
            );
            let Some(pos) = pos else {
                let id = st.next_id;
                st.next_id += 1;
                let idx = st.accounts.len();
                let acct = build_live_account(id, idx, da, st.provider, st.max_concurrent_default);
                st.accounts.push(acct);
                added += 1;
                continue;
            };

            let max_concurrent_default = st.max_concurrent_default;
            let a = &mut st.accounts[pos];
            let non_blank = |v: &Option<String>| v.clone().filter(|s| !s.trim().is_empty());
            if !da.id.trim().is_empty() {
                a.config_id = da.id.trim().to_string();
            }
            a.name = da.name.clone();
            a.enabled = da.enabled != Some(false);
            a.priority = da.priority;
            a.max_concurrent = da
                .max_concurrent
                .filter(|&n| n >= 1)
                .unwrap_or(max_concurrent_default);
            // Identity / informational fields learned at runtime may not be on disk yet: a
            // value on disk wins, an absent one keeps what the live account already knows.
            if let Some(pt) = non_blank(&da.plan_type).or_else(|| non_blank(&da.tier_id)) {
                a.plan_type = Some(pt);
            }
            if let Some(uuid) = non_blank(&da.account_uuid) {
                a.account_uuid = Some(uuid);
            }
            if let Some(aid) = non_blank(&da.account_id) {
                a.account_id = Some(aid);
            }
            match a.provider {
                // Disk-authoritative per-provider fields (JS syncAccountsFromDisk): absent clears.
                PoolKind::Agy => a.project_id = non_blank(&da.project_id),
                PoolKind::Grok | PoolKind::Cursor => {
                    a.email = non_blank(&da.email);
                    a.team_id = non_blank(&da.team_id);
                }
                _ => {
                    if let Some(pid) = non_blank(&da.project_id) {
                        a.project_id = Some(pid);
                    }
                    if let Some(em) = non_blank(&da.email) {
                        a.email = Some(em);
                    }
                    if let Some(tid) = non_blank(&da.team_id) {
                        a.team_id = Some(tid);
                    }
                }
            }
            // Gateway routing settings are user configuration: the disk copy is the truth.
            a.gateway_preset = da.gateway_preset.clone();
            a.base_url = da.base_url.clone();
            a.default_model = da.default_model.clone();
            a.http_referer = da.http_referer.clone();
            a.x_title = da.x_title.clone();
            a.route_prefixes = live_route_prefixes(pool, da);
            // Heals below are picked up by the drain_waiters/reprioritize after the loop.
            if a.provider == PoolKind::Codex {
                // From disk (persist = false): never echoed back as a metadata event.
                let norm = normalize_subscription_cancellation(da.subscription_cancellation.as_ref());
                a.subscription_cancellation = norm.clone();
                if norm.as_ref().is_some_and(|c| c.status == "ended") {
                    a.status = AccountStatus::Error;
                    a.error_reason = Some("subscription-ended".to_string());
                    a.error_from_refresh = false;
                } else if a.error_reason.as_deref() == Some("subscription-ended") {
                    a.status = AccountStatus::Active;
                    a.error_reason = None;
                    a.error_from_refresh = false;
                    a.error_from_usage_poll = false;
                }
            }
            if a.provider == PoolKind::Anthropic {
                let lapsed = da.subscription_disabled == Some(true);
                a.subscription_disabled = lapsed;
                if lapsed {
                    a.status = AccountStatus::Error;
                    a.error_reason = Some("subscription-disabled".to_string());
                    a.error_from_refresh = false;
                } else if a.error_reason.as_deref() == Some("subscription-disabled") {
                    a.status = AccountStatus::Active;
                    a.error_reason = None;
                    a.error_from_refresh = false;
                }
            }

            // Update credentials unless disk is strictly staler or a link of our unsaved chain.
            // The kind of login follows the credential of that kind: an OAuth token sent as an
            // API key (or the reverse) is refused, and only an OAuth login is ever refreshed.
            if da.account_type == "oauth" {
                if da.access_token.as_deref().is_some_and(|t| !t.is_empty()) {
                    a.account_type = da.account_type.clone();
                }
                if !a.holds_rotation_chain_link(da) {
                    a.adopt_stored_credential(da);
                }
            } else if da.account_type == "apikey" {
                if let Some(key) = da.api_key.as_deref().filter(|k| !k.is_empty()) {
                    if a.account_type != da.account_type {
                        a.account_type = da.account_type.clone();
                        a.refresh_token = None;
                        a.id_token = None;
                        a.expires_at = None;
                    }
                    if a.credential != key {
                        a.credential = key.to_string();
                        a.rotation_chain = None;
                        // A new key is new evidence: clear the auth doubt of the old one and heal
                        // a park, except a subscription state the disk flags still assert.
                        if a.status == AccountStatus::Error && !a.subscription_parked() {
                            a.status = AccountStatus::Active;
                            a.error_reason = None;
                            a.error_from_refresh = false;
                            a.error_from_usage_poll = false;
                        }
                        a.auth_suspect_at = None;
                        a.refresh_unhelpful = false;
                        a.usage_auth_streak = 0;
                        a.refresh_retry_at = None;
                    }
                }
            }
        }

        // The agy / grok OAuth clients cached on disk (a login after a client-less start, a
        // recovery written by another process, a hand-edited secret) replace the live ones.
        let disk_agy_id = disk
            .agy_oauth_client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let disk_agy_secret = disk
            .agy_oauth_client_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(cid), Some(csec)) = (disk_agy_id, disk_agy_secret) {
            if st.endpoints.agy_client_id.as_deref() != Some(cid)
                || st.endpoints.agy_client_secret.as_deref() != Some(csec)
            {
                st.endpoints.agy_client_id = Some(cid.to_string());
                st.endpoints.agy_client_secret = Some(csec.to_string());
                // A new client is worth trying at once, even inside a failed-recovery pause.
                st.agy_recover_paused_until = 0;
                st.clear_refresh_backoff(PoolKind::Agy);
                info!("[{title}] Adopted the OAuth client from disk");
            }
        }
        if let Some(gid) = disk
            .grok_oauth_client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if st.endpoints.grok_client_id.as_deref() != Some(gid) {
                st.endpoints.grok_client_id = Some(gid.to_string());
                st.clear_refresh_backoff(PoolKind::Grok);
                info!("[{title}] Adopted the OAuth client id from disk");
            }
        }

        st.drain_waiters(now);
        st.reprioritize(now);
        drop(st);
        self.forget_account_flights(&removed_ids);
        added
    }

    /// Export credential-free quota & manual pick snapshot for `<config>.quota.json`.
    pub fn export_quota_snapshot(&self, probe_template: Option<Value>) -> QuotaSnapshot {
        let mut st = self.lock_state();
        let now = now_ms();
        let non_empty_id = |s: &str| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        };
        let manual = st.manual_now(now).and_then(|id| {
            st.account_by_id(id).map(|a| SavedManualAccount {
                id: non_empty_id(&a.config_id),
                name: a.name.clone(),
                account_uuid: a.account_uuid.clone(),
            })
        });
        let cur = st.accounts.get(st.current_index);
        let current_account_id = cur.and_then(|a| non_empty_id(&a.config_id));
        let current_account_uuid = cur.and_then(|a| a.account_uuid.clone());
        let current_account = cur.map(|a| a.name.clone());
        let accounts = st
            .accounts
            .iter()
            .map(|a| {
                let mut q = a.quota.clone();
                q.model_weekly.clear();
                q.unified_status = None;
                SavedAccountQuota {
                    id: non_empty_id(&a.config_id),
                    account_uuid: a.account_uuid.clone(),
                    name: a.name.clone(),
                    quota: q,
                    rate_limited_until: a.rate_limited_until,
                    usage: a.usage.clone(),
                }
            })
            .collect();
        QuotaSnapshot {
            current_account_id,
            current_account_uuid,
            current_account,
            manual_account: manual,
            accounts,
            probe_template,
        }
    }

    /// Restore a saved quota snapshot safely (never restoring error parks, unifiedStatus, or modelWeekly).
    pub fn import_quota_snapshot(&self, snap: &QuotaSnapshot) {
        let mut st = self.lock_state();
        let now = now_ms();
        let floor = st.switch_threshold - QUOTA_RELEASE_MARGIN;
        // The same identity rule as every other config ⇄ live match (disk sync, persistence):
        // stable config id first, then uuid when both sides know one, otherwise the name.
        for s in &snap.accounts {
            let Some(pos) = find_live_account_by_identity(
                &st.accounts,
                s.id.as_deref(),
                s.account_uuid.as_deref(),
                &s.name,
            ) else {
                continue;
            };
            let a = &mut st.accounts[pos];
            let mut q = s.quota.clone();
            q.unified_status = None;
            q.model_weekly.clear();
            if !(a.provider == PoolKind::Anthropic && a.account_type == "oauth") {
                q.session_window_stated = None;
            }
            if q.session_window_stated == Some(false) {
                q.unified5h = None;
                q.unified5h_reset = None;
            }
            if let Some(u) = q.updated_at {
                q.updated_at = Some(u.min(now));
            }
            // The heal compares the saved stamps as saved (same clock); clamping both to `now`
            // first could make a reading fetched before its block look as new as the block.
            let agy_measured_at = q.agy_quota_at;
            q.agy_quota_at = q.agy_quota_at.map(|t| t.min(now));
            if let Some(ref mut agy) = q.agy_groups {
                for g in [&mut agy.gemini, &mut agy.third_party] {
                    if let Some(b) = g.blocked_until {
                        g.blocked_until = Some(b.min(now + RESTORED_WAIT_CAP_MS));
                    }
                    if g.blocked_until.is_some_and(|b| b <= now) {
                        clear_agy_block(g);
                    }
                    if let Some(at) = g.measured_at.or(agy_measured_at) {
                        heal_agy_group_block(g, agy_group_measured(g), floor, at, now);
                    }
                    g.measured_at = g.measured_at.map(|t| t.min(now));
                    g.blocked_set_at = g.blocked_set_at.map(|s| s.min(now));
                }
            }
            a.quota = q;
            a.usage = s.usage.clone();
            if let Some(until) = s.rate_limited_until {
                if until > now && a.status != AccountStatus::Error {
                    a.rate_limited_until = Some(until.min(now + RESTORED_WAIT_CAP_MS));
                    a.status = AccountStatus::Throttled;
                }
            }
        }
        if snap.current_account_id.is_some()
            || snap.current_account_uuid.is_some()
            || snap.current_account.is_some()
        {
            if let Some(pos) = find_live_account_by_identity(
                &st.accounts,
                snap.current_account_id.as_deref(),
                snap.current_account_uuid.as_deref(),
                snap.current_account.as_deref().unwrap_or(""),
            ) {
                st.current_index = pos;
            }
        }
        if let Some(ref saved_manual) = snap.manual_account {
            let id = find_live_account_by_identity(
                &st.accounts,
                saved_manual.id.as_deref(),
                saved_manual.account_uuid.as_deref(),
                &saved_manual.name,
            )
            .map(|pos| st.accounts[pos].id);
            if let Some(mid) = id {
                if st.manual_block(mid, false, now).is_none() {
                    let idx = st.index_of_id(mid).unwrap();
                    st.manual_account_id = Some(mid);
                    st.current_index = idx;
                }
            }
        }
    }

    /// Return a list of `(id, name, credential, account_id, project_id, expires_at)` for polling/warmup tasks.
    pub fn list_poll_targets(&self) -> Vec<AcquiredAccount> {
        let st = self.lock_state();
        st.accounts
            .iter()
            .filter(|a| a.enabled && a.status != AccountStatus::Error)
            .map(AcquiredAccount::from)
            .collect()
    }

    /// Return all accounts (for `R` reload / forced re-measure).
    pub fn list_all_accounts(&self) -> Vec<AcquiredAccount> {
        let st = self.lock_state();
        st.accounts.iter().map(AcquiredAccount::from).collect()
    }

    /// Ids of accounts that are enabled and not parked in the error state.
    pub fn enabled_non_error_account_ids(&self) -> HashSet<u64> {
        let st = self.lock_state();
        st.accounts
            .iter()
            .filter(|a| a.enabled && a.status != AccountStatus::Error)
            .map(|a| a.id)
            .collect()
    }

    /// [`Self::enabled_non_error_account_ids`] of the accounts that take `path`.
    pub fn live_account_ids_on(&self, path: Option<&str>) -> HashSet<u64> {
        let lane = self.lock_state().lane(path);
        let live = self.enabled_non_error_account_ids();
        lane.into_iter().filter(|id| live.contains(id)).collect()
    }

    /// Whether `path` is kept from some of the pool's accounts by `routePrefixes`.
    pub fn path_narrows_pool(&self, path: Option<&str>) -> bool {
        let st = self.lock_state();
        st.lane(path).len() < st.accounts.len()
    }

    /// Return credential-free status JSON (matching `AccountManager.getStatus` contract).
    pub fn get_status(&self, include_identity: bool) -> Value {
        let mut st = self.lock_state();
        let now = now_ms();
        let manual_id = st.manual_now(now);
        // The usability pass sweeps rolled-over windows and lapsed throttles; run it before the
        // order so `order` ranks on the same (swept) state `usable` and `quota` report.
        let ids: Vec<u64> = st.accounts.iter().map(|a| a.id).collect();
        for &id in &ids {
            st.is_near_quota_by_id(id, None, now);
        }
        let mut usable_flags = Vec::with_capacity(ids.len());
        for &id in &ids {
            usable_flags.push(st.is_usable_now_by_id(id, now));
        }
        let order_ids = st.selection_order_ids(None, now);
        let order_map: HashMap<u64, usize> = order_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, i + 1))
            .collect();

        let accounts_json: Vec<Value> = st
            .accounts
            .iter()
            .enumerate()
            .map(|(idx, a)| {
                let usable = usable_flags[idx];
                let stale = st.is_quota_stale(a, now);
                let rank = st.order_rank_by_id(a.id);
                let mut obj = serde_json::Map::new();
                if include_identity {
                    obj.insert("id".to_string(), json!(a.config_id));
                    obj.insert("name".to_string(), json!(a.name));
                    obj.insert("accountUuid".to_string(), json!(a.account_uuid));
                }
                obj.insert("type".to_string(), json!(a.account_type));
                obj.insert("provider".to_string(), json!(a.provider.as_provider_str()));
                obj.insert("status".to_string(), json!(a.status.as_str()));
                obj.insert(
                    "errorReason".to_string(),
                    if a.status == AccountStatus::Error {
                        json!(a.error_reason)
                    } else {
                        Value::Null
                    },
                );
                obj.insert("planType".to_string(), json!(a.plan_type));
                obj.insert(
                    "subscription".to_string(),
                    json!(subscription_snapshot(a.subscription_cancellation.as_ref(), now)),
                );
                obj.insert("usable".to_string(), json!(usable));
                obj.insert("quotaStale".to_string(), json!(stale));
                obj.insert("enabled".to_string(), json!(a.enabled));
                obj.insert("priority".to_string(), json!(a.priority));
                obj.insert("order".to_string(), json!(order_map.get(&a.id).copied()));
                obj.insert("rank".to_string(), json!(rank));
                let mut quota = json!(a.quota);
                if a.provider == PoolKind::Anthropic && a.account_type == "oauth" {
                    let q = &a.quota;
                    quota["sessionWindowStated"] =
                        json!(session_window_live(q.unified5h, q.unified5h_reset, now));
                }
                obj.insert("quota".to_string(), quota);
                obj.insert("usage".to_string(), json!(a.usage));
                obj.insert("inflight".to_string(), json!(a.inflight));
                obj.insert("maxConcurrent".to_string(), json!(a.max_concurrent));
                obj.insert("saturated".to_string(), json!(a.inflight >= a.max_concurrent));
                obj.insert(
                    "rateLimitedUntil".to_string(),
                    json!(a.rate_limited_until.map(iso_from_ms)),
                );
                obj.insert(
                    "authSuspect".to_string(),
                    json!(a.auth_suspect_at.map(iso_from_ms)),
                );
                let unsupported: Vec<&String> = a
                    .unsupported_models
                    .iter()
                    .filter(|(_, &until)| until > now)
                    .map(|(m, _)| m)
                    .collect();
                obj.insert("unsupportedModels".to_string(), json!(unsupported));
                let cooling: HashMap<&String, i64> = a
                    .capacity_cooldown
                    .iter()
                    .filter(|(_, &until)| until > now)
                    .map(|(k, &v)| (k, v))
                    .collect();
                obj.insert("capacityCooling".to_string(), json!(cooling));
                obj.insert("capacityRecovered".to_string(), json!(a.capacity_recovered));
                if let Some(ref gp) = a.gateway_preset {
                    obj.insert("gatewayPreset".to_string(), json!(gp));
                }
                if let Some(ref bu) = a.base_url {
                    obj.insert("baseUrl".to_string(), json!(bu));
                }
                if let Some(ref dm) = a.default_model {
                    obj.insert("defaultModel".to_string(), json!(dm));
                }
                if a.is_routed() {
                    obj.insert("routePrefixes".to_string(), json!(a.route_prefixes));
                }
                Value::Object(obj)
            })
            .collect();

        // An account that takes only its own paths is never the one the pool uses now.
        let can_be_current =
            |idx: usize| usable_flags.get(idx) == Some(&true) && !st.accounts[idx].is_routed();
        let usable_count = usable_flags.iter().filter(|&&u| u).count();
        let total_count = accounts_json.len();
        let mut root = serde_json::Map::new();
        if include_identity {
            let cur_idx = manual_id
                .and_then(|mid| st.index_of_id(mid))
                .filter(|&idx| can_be_current(idx))
                .or_else(|| can_be_current(st.current_index).then_some(st.current_index))
                .or_else(|| {
                    order_ids
                        .iter()
                        .filter_map(|&id| st.index_of_id(id))
                        .find(|&idx| can_be_current(idx))
                });
            let cur_acct = cur_idx.and_then(|idx| st.accounts.get(idx));
            root.insert(
                "currentAccount".to_string(),
                json!(cur_acct.map(|a| a.name.clone())),
            );
            root.insert(
                "currentAccountUuid".to_string(),
                json!(cur_acct.and_then(|a| a.account_uuid.clone())),
            );
            root.insert("modelRoutes".to_string(), json!(st.model_routes(now)));
            root.insert(
                "modelFailures".to_string(),
                json!(st.model_log.status(st.model_fallbacks.as_ref(), now)),
            );
            let manual_val = manual_id.and_then(|mid| {
                st.account_by_id(mid)
                    .map(|a| json!({ "id": a.config_id, "name": a.name, "n": a.index + 1 }))
            });
            root.insert(
                "manualAccount".to_string(),
                manual_val.unwrap_or(Value::Null),
            );
        }
        root.insert("switchThreshold".to_string(), json!(st.switch_threshold));
        root.insert("usableCount".to_string(), json!(usable_count));
        root.insert("totalCount".to_string(), json!(total_count));
        root.insert("accounts".to_string(), Value::Array(accounts_json));
        Value::Object(root)
    }

    /// Estimate the soonest recovery time (ms from now) across non-disabled, non-error accounts.
    /// An account serves again only once EVERY block on it has lifted, so its own recovery is the
    /// latest of its blocks (rate-limit throttle, over-threshold 5h/7d/token/request windows, the
    /// model's weekly window, capacity cooldown, model quarantine, agy group block); the pool
    /// recovers with the soonest account. Accounts with no known block are not counted.
    pub fn soonest_recovery_ms(&self, model: Option<&str>) -> Option<(i64, Option<String>)> {
        self.soonest_recovery_ms_on(None, model)
    }

    /// [`Self::soonest_recovery_ms`] among the accounts that take `path`.
    pub fn soonest_recovery_ms_on(
        &self,
        path: Option<&str>,
        model: Option<&str>,
    ) -> Option<(i64, Option<String>)> {
        let st = self.lock_state();
        let now = now_ms();
        let lane = st.lane(path);
        let mut best_ms = i64::MAX;
        let mut best_plan: Option<String> = None;
        for a in st.accounts.iter().filter(|a| lane.contains(&a.id)) {
            if !a.enabled || a.status == AccountStatus::Error {
                continue;
            }
            let Some(free_at) = st.account_free_at(a, model, now) else {
                continue;
            };
            let candidate = free_at - now;
            if candidate < best_ms {
                best_ms = candidate;
                best_plan = a.plan_type.clone();
            }
        }
        (best_ms < i64::MAX).then_some((best_ms, best_plan))
    }

    /// Resolve configured fallback models for an incoming model ID (stripping `[1m]`-style suffixes).
    pub fn resolve_model_fallbacks(
        fallbacks: Option<&HashMap<String, Vec<String>>>,
        model: &str,
    ) -> Vec<String> {
        let Some(map) = fallbacks else {
            return Vec::new();
        };
        if let Some(list) = map.get(model) {
            return list.clone();
        }
        if let Some(base) = model.split('[').next() {
            if base != model {
                if let Some(list) = map.get(base) {
                    return list.clone();
                }
            }
        }
        Vec::new()
    }
}

fn apply_codex_window(
    quota: &mut QuotaState,
    kind: &str,
    used_percent: Option<f64>,
    reset_ms: Option<i64>,
    authoritative: bool,
    now: i64,
) -> bool {
    let util_slot = if kind == "5h" {
        &mut quota.unified5h
    } else {
        &mut quota.unified7d
    };
    let reset_slot = if kind == "5h" {
        &mut quota.unified5h_reset
    } else {
        &mut quota.unified7d_reset
    };
    if !authoritative {
        if let (Some(u), Some(prev_u), Some(prev_r)) = (used_percent, *util_slot, *reset_slot) {
            if u.is_finite() && (u / 100.0) < prev_u && prev_r > now {
                return false;
            }
        }
    }
    let mut applied = false;
    if let Some(u) = used_percent.filter(|v| v.is_finite()) {
        *util_slot = Some((u / 100.0).clamp(0.0, 1.0));
        applied = true;
    }
    if let Some(r) = reset_ms {
        *reset_slot = Some(r);
        applied = true;
    }
    applied
}

fn find_live_account_by_identity(
    accounts: &[LiveAccount],
    id: Option<&str>,
    uuid: Option<&str>,
    name: &str,
) -> Option<usize> {
    crate::config::find_index_by_identity(
        accounts,
        |a| (Some(a.config_id.as_str()), a.account_uuid.as_deref(), &a.name),
        id,
        uuid,
        name,
    )
}

fn find_live_account_by_id_or_name(accounts: &[LiveAccount], target: &str) -> Option<usize> {
    let clean = target.trim();
    if !clean.is_empty() {
        if let Some(pos) = accounts.iter().position(|a| a.config_id.trim() == clean) {
            return Some(pos);
        }
    }
    accounts.iter().position(|a| a.name == target)
}

/// An account's `routePrefixes` as the live pool reads them: only the gateway pool has any.
fn live_route_prefixes(pool: PoolKind, acct: &AccountConfig) -> Vec<String> {
    match pool {
        PoolKind::Gateway => effective_route_prefixes(acct.route_prefixes.as_deref()),
        _ => Vec::new(),
    }
}

fn build_live_account(
    id: u64,
    index: usize,
    acct: &AccountConfig,
    pool_provider: PoolKind,
    max_concurrent_default: usize,
) -> LiveAccount {
    let provider = acct
        .provider
        .as_deref()
        .and_then(PoolKind::from_str_loose)
        .unwrap_or(pool_provider);
    let sub_cancel = if provider == PoolKind::Codex {
        normalize_subscription_cancellation(acct.subscription_cancellation.as_ref())
    } else {
        None
    };
    let sub_ended = sub_cancel.as_ref().is_some_and(|c| c.status == "ended");
    let org_disabled = acct.subscription_disabled == Some(true) && provider == PoolKind::Anthropic;

    let status = if org_disabled || sub_ended {
        AccountStatus::Error
    } else {
        AccountStatus::Active
    };
    let error_reason = if org_disabled {
        Some("subscription-disabled".to_string())
    } else if sub_ended {
        Some("subscription-ended".to_string())
    } else {
        None
    };
    let credential = acct
        .access_token
        .clone()
        .or_else(|| acct.api_key.clone())
        .unwrap_or_default();

    LiveAccount {
        id,
        config_id: acct.id.trim().to_string(),
        index,
        name: acct.name.clone(),
        account_type: acct.account_type.clone(),
        provider,
        account_uuid: acct.account_uuid.clone().or_else(|| acct.account_id.clone()),
        credential,
        refresh_token: acct.refresh_token.clone(),
        id_token: acct.id_token.clone(),
        account_id: acct.account_id.clone(),
        email: acct.email.clone(),
        team_id: acct.team_id.clone(),
        plan_type: acct.plan_type.clone().or_else(|| acct.tier_id.clone()),
        project_id: acct.project_id.clone(),
        gateway_preset: acct.gateway_preset.clone(),
        base_url: acct.base_url.clone(),
        default_model: acct.default_model.clone(),
        http_referer: acct.http_referer.clone(),
        x_title: acct.x_title.clone(),
        route_prefixes: live_route_prefixes(pool_provider, acct),
        expires_at: normalize_expires_at(acct.expires_at),
        status,
        subscription_disabled: org_disabled,
        subscription_cancellation: sub_cancel,
        error_reason,
        error_from_refresh: false,
        error_from_usage_poll: false,
        refresh_retry_at: None,
        refused_refresh_token: None,
        refresh_unhelpful: false,
        auth_suspect_at: None,
        usage_auth_streak: 0,
        last_usage_auth_count_at: 0,
        enabled: acct.enabled != Some(false),
        priority: acct.priority,
        quota: QuotaState::default(),
        usage: UsageStats::default(),
        rate_limited_until: None,
        unsupported_models: HashMap::new(),
        capacity_cooldown: HashMap::new(),
        capacity_recovered: HashMap::new(),
        inflight: 0,
        max_concurrent: acct
            .max_concurrent
            .filter(|&n| n >= 1)
            .unwrap_or(max_concurrent_default),
        warmup_tries: 0,
        warmup_last_at: 0,
        partial_probes: 0,
        mw_probes: 0,
        mw_probe_at: 0,
        remeasure_at: 0,
        last_fruitless_probe_at: 0,
        last_successful_at: None,
        rotation_chain: None,
    }
}

impl LiveAccount {
    /// It takes only its own paths (`routePrefixes`), never the pool's ordinary requests.
    fn is_routed(&self) -> bool {
        !self.route_prefixes.is_empty()
    }

    /// Record an OAuth refresh `(previous, new)` into this account's unsaved rotation chain under
    /// the `ManagerState` lock so no concurrent disk sync can roll back to a spent link.
    fn record_token_rotation(&mut self, event: &TokenRefreshEvent) {
        let previous = credential_pair(
            &event.previous_access_token,
            event.previous_refresh_token.as_deref(),
        );
        let refreshed = credential_pair(
            &event.new_tokens.access_token,
            event.new_tokens.refresh_token.as_deref(),
        );
        if let Some(chain) = self.rotation_chain.as_mut() {
            for link in [previous, refreshed] {
                if !chain.links.contains(&link) {
                    chain.links.push(link);
                }
            }
            let older = &chain.newest;
            chain.newest = TokenRefreshEvent {
                config_id: if event.config_id.is_empty() {
                    older.config_id.clone()
                } else {
                    event.config_id.clone()
                },
                // Preserve the pre-rekey uuid that the config file still holds until a write lands.
                account_uuid: older
                    .account_uuid
                    .clone()
                    .or_else(|| event.account_uuid.clone()),
                ..event.clone()
            };
            chain.dirty = true;
        } else {
            let mut links = vec![previous];
            if !links.contains(&refreshed) {
                links.push(refreshed);
            }
            self.rotation_chain = Some(TokenRotationChain {
                links,
                newest: event.clone(),
                dirty: true,
            });
        }
    }

    /// True when `stored` holds any link of this account's unsaved rotation chain.
    fn holds_rotation_chain_link(&self, stored: &AccountConfig) -> bool {
        self.rotation_chain
            .as_ref()
            .is_some_and(|chain| holds_chain_link(stored, &chain.links))
    }

    /// The token endpoint already called the refresh token this account holds dead.
    fn refresh_token_refused(&self) -> bool {
        self.refused_refresh_token.is_some() && self.refused_refresh_token == self.refresh_token
    }

    /// Whether a refused refresh changes the account's state. The cause is tagged only on the
    /// transition: an account already parked by the request path (401, subscription) keeps its
    /// reason. A Codex scheduled cancellation that has come due still turns into "ended".
    fn refresh_refusal_is_news(&self, now: i64) -> bool {
        self.status != AccountStatus::Error
            || (self.provider == PoolKind::Codex
                && normalize_subscription_cancellation(self.subscription_cancellation.as_ref())
                    .is_some_and(|c| c.status == "scheduled" && cancellation_is_due(Some(&c), now)))
    }

    /// The access token's expiry has passed, or is not known.
    fn access_token_lapsed(&self, now: i64) -> bool {
        normalize_expires_at(self.expires_at).is_none_or(|e| now >= e)
    }

    /// Parked for a subscription reason (Codex "ended", Anthropic organization access denied),
    /// which only the subscription flags, never a new credential, can lift.
    fn subscription_parked(&self) -> bool {
        matches!(
            self.error_reason.as_deref(),
            Some("subscription-ended") | Some("subscription-disabled")
        ) || self.subscription_disabled
    }

    /// Take a stored (disk) OAuth credential unless it is unchanged or strictly staler than the
    /// live one. A new credential clears auth-failure evidence and the refresh backoff, and heals
    /// an error state other than `subscription-ended`. Returns true when the credential was taken.
    fn adopt_stored_credential(&mut self, da: &AccountConfig) -> bool {
        self.adopt_stored_credential_inner(da, true)
    }

    fn adopt_stored_credential_inner(&mut self, da: &AccountConfig, clear_chain: bool) -> bool {
        let Some(tok) = da.access_token.as_deref().filter(|s| !s.is_empty()) else {
            return false;
        };
        let disk_rt = da.refresh_token.as_deref().filter(|s| !s.is_empty());
        let changed = self.credential != tok
            || (disk_rt.is_some() && self.refresh_token.as_deref() != disk_rt);
        if !changed || disk_is_staler(da.expires_at, self.expires_at) {
            return false;
        }
        self.credential = tok.to_string();
        if let Some(rt) = disk_rt {
            self.refresh_token = Some(rt.to_string());
        }
        self.expires_at = normalize_expires_at(da.expires_at);
        // The id token and account id belong to the credential they were issued with.
        if let Some(idt) = da.id_token.as_deref().filter(|s| !s.is_empty()) {
            self.id_token = Some(idt.to_string());
        }
        if let Some(aid) = da.account_id.as_deref().filter(|s| !s.trim().is_empty()) {
            self.account_id = Some(aid.to_string());
        }
        // A new credential heals request/refresh parks, never a subscription state.
        if self.status == AccountStatus::Error && !self.subscription_parked() {
            self.status = AccountStatus::Active;
            self.error_reason = None;
            self.error_from_refresh = false;
            self.error_from_usage_poll = false;
        }
        self.auth_suspect_at = None;
        self.refresh_unhelpful = false;
        self.usage_auth_streak = 0;
        self.refresh_retry_at = None;
        self.refused_refresh_token = None;
        if clear_chain {
            // Disk already holds this credential, so any previous unsaved rotation chain is obsolete.
            self.rotation_chain = None;
        }
        true
    }
}

impl ManagerState {
    fn index_of_id(&self, id: u64) -> Option<usize> {
        self.accounts.iter().position(|a| a.id == id)
    }

    fn account_by_id(&self, id: u64) -> Option<&LiveAccount> {
        self.accounts.iter().find(|a| a.id == id)
    }

    fn account_by_id_mut(&mut self, id: u64) -> Option<&mut LiveAccount> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }

    fn has_capacity_by_id(&self, id: u64) -> bool {
        let Some(a) = self.account_by_id(id) else {
            return false;
        };
        if self.single_active_account {
            // A removed serving account's requests still run upstream: stay single-active.
            if self.draining_serving.is_some_and(|(_, n)| n > 0) {
                return false;
            }
            if let Some(serving_id) = self.serving_account_id {
                if serving_id != id {
                    let serving_busy = self
                        .account_by_id(serving_id)
                        .is_some_and(|s| s.inflight > 0);
                    if serving_busy {
                        return false;
                    }
                }
            }
        }
        a.inflight < a.max_concurrent
    }

    fn is_measured(&self, a: &LiveAccount) -> bool {
        // These pools have no per-response quota headers to wait for (Gateway is metered by
        // its credit poll), so an unmeasured account is never a warmup target.
        if matches!(
            a.provider,
            PoolKind::Agy | PoolKind::Grok | PoolKind::Cursor | PoolKind::Gateway
        ) {
            return true;
        }
        let q = &a.quota;
        // A Claude login is placed by its weekly reset, so a 5h reading alone does not measure it:
        // once its week ends it is measured again even while a 5h window is live or idle.
        let claude_login = a.provider == PoolKind::Anthropic && a.account_type == "oauth";
        (q.unified5h.is_some() && !claude_login)
            || q.unified7d.is_some()
            || q.tokens_limit.is_some()
            || q.requests_limit.is_some()
    }

    /// What is known of the account's place in the order: whether it is measured at all, and
    /// whether the end of its current week is known (not once that week ended, swept or not).
    fn place_known(&self, pos: usize, now: i64) -> [bool; 2] {
        let a = &self.accounts[pos];
        [self.is_measured(a), self.weekly_reset_time(a, None, now) != i64::MAX]
    }

    /// A reading just told either of those (`before` is [`Self::place_known`] ahead of it): the
    /// next request re-evaluates instead of waiting out `reeval_interval_ms`. The week covers a
    /// rollover on an account that never looked unmeasured; the measurement covers accounts that
    /// have no week (API keys).
    fn reevaluate_if_place_learned(&mut self, pos: usize, before: [bool; 2], now: i64) {
        let after = self.place_known(pos, now);
        if before.iter().zip(after).any(|(&was, is)| !was && is) {
            self.last_eval_at = 0;
        }
    }

    fn is_quota_stale(&self, a: &LiveAccount, now: i64) -> bool {
        let Some(updated) = a.quota.updated_at else {
            return false;
        };
        now - updated > self.quota_stale_ms
            && self.is_measured(a)
            && a.enabled
            && a.status != AccountStatus::Error
    }

    fn weekly_reset_time(&self, a: &LiveAccount, model: Option<&str>, now: i64) -> i64 {
        if matches!(a.provider, PoolKind::Grok | PoolKind::Cursor) {
            return i64::MAX;
        }
        let (u7, r7) = if a.provider == PoolKind::Agy && agy_model_group(model) == Some("3p") {
            match a.quota.agy_groups.as_ref() {
                Some(g) => (g.third_party.weekly.utilization, g.third_party.weekly.reset),
                None => (None, None),
            }
        } else {
            (a.quota.unified7d, a.quota.unified7d_reset)
        };
        match (u7, r7) {
            (Some(_), Some(r)) if r > now => r,
            _ => i64::MAX,
        }
    }

    fn session_reset_time(&self, a: &LiveAccount, model: Option<&str>, now: i64) -> i64 {
        if matches!(a.provider, PoolKind::Grok | PoolKind::Cursor) {
            return i64::MAX;
        }
        let r5 = if a.provider == PoolKind::Agy && agy_model_group(model) == Some("3p") {
            a.quota
                .agy_groups
                .as_ref()
                .and_then(|g| g.third_party.five_hour.reset)
        } else {
            a.quota
                .unified5h_reset
                .or_else(|| a.quota.resets_at.as_deref().and_then(parse_iso_ms))
        };
        match r5 {
            Some(r) if r > now => r,
            _ => i64::MAX,
        }
    }

    fn session_utilization(&self, a: &LiveAccount, model: Option<&str>) -> f64 {
        if matches!(a.provider, PoolKind::Grok | PoolKind::Cursor) {
            return 0.0;
        }
        if a.provider == PoolKind::Agy && agy_model_group(model) == Some("3p") {
            return a
                .quota
                .agy_groups
                .as_ref()
                .and_then(|g| g.third_party.five_hour.utilization)
                .unwrap_or(0.0);
        }
        if let Some(u) = a.quota.unified5h {
            return u;
        }
        if let (Some(lim), Some(rem)) = (a.quota.tokens_limit, a.quota.tokens_remaining) {
            if lim > 0 {
                return 1.0 - (rem as f64 / lim as f64);
            }
        }
        if let (Some(lim), Some(rem)) = (a.quota.requests_limit, a.quota.requests_remaining) {
            if lim > 0 {
                return 1.0 - (rem as f64 / lim as f64);
            }
        }
        0.0
    }

    fn selection_compare(
        &self,
        a: &LiveAccount,
        b: &LiveAccount,
        model: Option<&str>,
        now: i64,
    ) -> std::cmp::Ordering {
        let pa = a.priority.unwrap_or(i64::MAX);
        let pb = b.priority.unwrap_or(i64::MAX);
        if pa != pb {
            return pa.cmp(&pb);
        }
        let wa = self.weekly_reset_time(a, model, now);
        let wb = self.weekly_reset_time(b, model, now);
        if wa != wb {
            return wa.cmp(&wb);
        }
        let ra = self.session_reset_time(a, model, now);
        let rb = self.session_reset_time(b, model, now);
        if ra != rb {
            return ra.cmp(&rb);
        }
        let ua = self.session_utilization(a, model);
        let ub = self.session_utilization(b, model);
        ua.partial_cmp(&ub).unwrap_or(std::cmp::Ordering::Equal)
    }

    fn selection_order_ids(&self, model: Option<&str>, now: i64) -> Vec<u64> {
        let mut refs: Vec<&LiveAccount> = self.accounts.iter().collect();
        refs.sort_by(|a, b| self.selection_compare(a, b, model, now));
        refs.into_iter().map(|a| a.id).collect()
    }

    fn order_rank_by_id(&self, id: u64) -> Option<usize> {
        let p = self.account_by_id(id)?.priority?;
        let mut distinct: Vec<i64> = self
            .accounts
            .iter()
            .filter_map(|a| a.priority)
            .collect();
        distinct.sort_unstable();
        distinct.dedup();
        distinct.iter().position(|&v| v == p).map(|i| i + 1)
    }

    fn is_capacity_cooling(&self, a: &LiveAccount, model: Option<&str>, now: i64) -> bool {
        if let Some(m) = model {
            return a
                .capacity_cooldown
                .get(m)
                .is_some_and(|&until| until > now || a.inflight > 0);
        }
        a.capacity_cooldown
            .values()
            .any(|&until| until > now || a.inflight > 0)
    }

    fn is_capacity_cooling_active(&self, a: &LiveAccount, model: Option<&str>, now: i64) -> bool {
        if let Some(m) = model {
            return a
                .capacity_cooldown
                .get(m)
                .is_some_and(|&until| until > now);
        }
        a.capacity_cooldown.values().any(|&until| until > now)
    }

    fn is_window_near_by_id(&self, id: u64, label: &str, now: i64) -> bool {
        let Some(a) = self.account_by_id(id) else {
            return false;
        };
        a.quota.model_weekly.get(label).is_some_and(|w| {
            w.utilization.is_some_and(|u| u >= self.switch_threshold)
                && w.reset.is_some_and(|r| r > now)
        })
    }

    fn is_agy_group_near(&self, a: &LiveAccount, group: Option<&str>, now: i64) -> bool {
        let Some(grp) = group else {
            return false;
        };
        let Some(entry) = a.quota.agy_groups.as_ref().and_then(|g| g.get(grp)) else {
            return false;
        };
        if entry.blocked_until.is_some_and(|b| b > now) {
            return true;
        }
        [&entry.five_hour, &entry.weekly].iter().any(|w| {
            w.utilization.is_some_and(|u| u >= self.switch_threshold)
                && !w.reset.is_some_and(|r| r <= now)
        })
    }

    fn is_near_quota_by_id(&mut self, id: u64, model: Option<&str>, now: i64) -> bool {
        let threshold = self.switch_threshold;
        let Some(pos) = self.index_of_id(id) else {
            return true;
        };
        let a = &mut self.accounts[pos];
        let q = &mut a.quota;

        if q.unified5h_reset.is_some_and(|r| now >= r) {
            q.unified5h = None;
            q.unified5h_reset = None;
            a.partial_probes = 0;
            a.warmup_tries = 0;
        }
        if q.session_window_stated == Some(false) {
            q.unified5h = None;
            q.unified5h_reset = None;
        }
        if q.unified7d_reset.is_some_and(|r| now >= r) {
            q.unified7d = None;
            q.unified7d_reset = None;
            q.unified_status = None;
            a.partial_probes = 0;
            a.warmup_tries = 0;
        }
        let mut swept_mw = false;
        q.model_weekly.retain(|_, win| {
            if win.reset.is_some_and(|r| now >= r) {
                swept_mw = true;
                false
            } else {
                true
            }
        });
        if swept_mw {
            a.mw_probes = 0;
        }
        if let Some(ref mut agy) = q.agy_groups {
            for grp in [&mut agy.gemini, &mut agy.third_party] {
                if grp.blocked_until.is_some_and(|b| now >= b) {
                    clear_agy_block(grp);
                }
                for w in [&mut grp.five_hour, &mut grp.weekly] {
                    if w.reset.is_some_and(|r| now >= r) {
                        w.utilization = None;
                        w.reset = None;
                    }
                }
            }
        }

        let provider = a.provider;
        if provider == PoolKind::Agy {
            let a_ref = &self.accounts[pos];
            return self.is_agy_group_near(a_ref, agy_model_group(model), now);
        }
        if matches!(provider, PoolKind::Grok | PoolKind::Cursor) {
            return false;
        }

        if let Some(label) = model_quota_label(model) {
            if self.is_window_near_by_id(id, label, now) {
                return true;
            }
        }

        let a = &mut self.accounts[pos];
        let q = &mut a.quota;
        if q.tokens_reset
            .as_deref()
            .or(q.resets_at.as_deref())
            .and_then(parse_iso_ms)
            .is_some_and(|t| now >= t)
        {
            q.tokens_remaining = None;
            q.tokens_limit = None;
            q.tokens_reset = None;
        }
        if q.requests_reset
            .as_deref()
            .or(q.resets_at.as_deref())
            .and_then(parse_iso_ms)
            .is_some_and(|t| now >= t)
        {
            q.requests_remaining = None;
            q.requests_limit = None;
            q.requests_reset = None;
        }
        if q.resets_at
            .as_deref()
            .and_then(parse_iso_ms)
            .is_some_and(|t| now >= t)
        {
            let soonest_future = [q.tokens_reset.as_deref(), q.requests_reset.as_deref()]
                .into_iter()
                .flatten()
                .filter_map(parse_iso_ms)
                .filter(|&t| t > now)
                .min();
            q.resets_at = soonest_future.map(iso_from_ms);
        }

        if q.unified5h.is_some_and(|u| u >= threshold) {
            return true;
        }
        if q.unified7d.is_some_and(|u| u >= threshold) {
            return true;
        }
        if let (Some(lim), Some(rem)) = (q.tokens_limit, q.tokens_remaining) {
            if lim > 0 && (1.0 - rem as f64 / lim as f64) >= threshold {
                return true;
            }
        }
        if let (Some(lim), Some(rem)) = (q.requests_limit, q.requests_remaining) {
            if lim > 0 && (1.0 - rem as f64 / lim as f64) >= threshold {
                return true;
            }
        }
        false
    }

    /// The accounts a request for `path` may go to — the one rule of `routePrefixes`: when some
    /// account's prefix covers the path, only the accounts whose prefix does (turned off or
    /// resting ones included, so the request never leaks to an account of another kind);
    /// otherwise, and for `None`, only the accounts without a prefix.
    fn lane(&self, path: Option<&str>) -> Vec<u64> {
        self.claimed_lane(path).unwrap_or_else(|| {
            self.accounts.iter().filter(|a| !a.is_routed()).map(|a| a.id).collect()
        })
    }

    /// [`Self::lane`] when some account's prefix covers `path`.
    fn claimed_lane(&self, path: Option<&str>) -> Option<Vec<u64>> {
        let raw = path.filter(|_| self.accounts.iter().any(LiveAccount::is_routed))?;
        let path = canonical_byok_pathname(raw).unwrap_or_else(|| raw.to_string());
        let lane: Vec<u64> = self
            .accounts
            .iter()
            .filter(|a| a.route_prefixes.iter().any(|p| path_is_under(&path, p)))
            .map(|a| a.id)
            .collect();
        (!lane.is_empty()).then_some(lane)
    }

    /// Can the account take the pool's ordinary requests for `model` now? Everything that moves
    /// or follows the current account asks this, so an account with `routePrefixes` never becomes
    /// it; requests on such an account's path ask [`Self::can_serve_by_id`].
    fn is_available_by_id(&mut self, id: u64, model: Option<&str>, now: i64) -> bool {
        self.account_by_id(id).is_some_and(|a| !a.is_routed()) && self.can_serve_by_id(id, model, now)
    }

    fn can_serve_by_id(&mut self, id: u64, model: Option<&str>, now: i64) -> bool {
        let Some(pos) = self.index_of_id(id) else {
            return false;
        };
        if !self.accounts[pos].enabled {
            return false;
        }
        if self.accounts[pos].status == AccountStatus::Throttled {
            if self.accounts[pos]
                .rate_limited_until
                .is_some_and(|until| now < until)
            {
                return false;
            }
            self.accounts[pos].status = AccountStatus::Active;
            self.accounts[pos].rate_limited_until = None;
        }
        if self.accounts[pos].status == AccountStatus::Error {
            return false;
        }
        if self.accounts[pos].inflight == 0 {
            self.accounts[pos]
                .capacity_cooldown
                .retain(|_, &mut until| until > now);
        }
        if self.is_capacity_cooling(&self.accounts[pos], model, now) {
            return false;
        }
        if let Some(m) = model {
            if let Some(&until) = self.accounts[pos].unsupported_models.get(m) {
                if now < until {
                    return false;
                }
                self.accounts[pos].unsupported_models.remove(m);
            }
        }
        !self.is_near_quota_by_id(id, model, now)
    }

    fn is_usable_now_by_id(&mut self, id: u64, now: i64) -> bool {
        self.is_usable_now_for(id, None, now)
    }

    /// [`Self::is_usable_now_by_id`] for `model`: an agy account is judged on that model's group
    /// (`None` = the pool's `gemini` group) and only that model's capacity cooldown.
    fn is_usable_now_for(&mut self, id: u64, model: Option<&str>, now: i64) -> bool {
        let Some(pos) = self.index_of_id(id) else {
            return false;
        };
        if self.accounts[pos].status == AccountStatus::Throttled
            && self.accounts[pos]
                .rate_limited_until
                .is_none_or(|u| now >= u)
        {
            self.accounts[pos].status = AccountStatus::Active;
            self.accounts[pos].rate_limited_until = None;
        }
        if self.accounts[pos].inflight == 0 {
            self.accounts[pos]
                .capacity_cooldown
                .retain(|_, &mut until| until > now);
        }
        let a = &self.accounts[pos];
        let throttled = a.rate_limited_until.is_some_and(|u| now < u);
        if !a.enabled
            || a.status != AccountStatus::Active
            || throttled
            || self.is_capacity_cooling_active(a, model, now)
        {
            return false;
        }
        let agy_model = (a.provider == PoolKind::Agy)
            .then_some(model.filter(|m| !m.is_empty()).unwrap_or("gemini"));
        !self.is_near_quota_by_id(id, agy_model, now)
    }

    fn is_usable_view(&self, a: &LiveAccount, model: Option<&str>, now: i64) -> bool {
        let over = |u: Option<f64>| u.is_some_and(|v| v >= self.switch_threshold);
        let live = |r: Option<i64>| !r.is_some_and(|t| now >= t);
        let live_iso = |r: Option<&str>| !r.and_then(parse_iso_ms).is_some_and(|t| now >= t);
        let q = &a.quota;
        let near = match a.provider {
            PoolKind::Agy => self.is_agy_group_near(a, Some("gemini"), now),
            PoolKind::Grok | PoolKind::Cursor => false,
            _ => {
                (over(q.unified5h) && live(q.unified5h_reset) && q.session_window_stated != Some(false))
                    || (over(q.unified7d) && live(q.unified7d_reset))
                    || (q.tokens_limit.zip(q.tokens_remaining).is_some_and(|(l, r)| {
                        l > 0 && (1.0 - r as f64 / l as f64) >= self.switch_threshold
                    }) && live_iso(q.tokens_reset.as_deref().or(q.resets_at.as_deref())))
                    || (q.requests_limit.zip(q.requests_remaining).is_some_and(|(l, r)| {
                        l > 0 && (1.0 - r as f64 / l as f64) >= self.switch_threshold
                    }) && live_iso(q.requests_reset.as_deref().or(q.resets_at.as_deref())))
            }
        };
        let throttled = a.rate_limited_until.is_some_and(|u| now < u);
        let status_ok = a.status == AccountStatus::Active
            || (a.status == AccountStatus::Throttled && !throttled);
        if !a.enabled
            || !status_ok
            || throttled
            || self.is_capacity_cooling_active(a, model, now)
            || near
        {
            return false;
        }
        if let Some(m) = model {
            if a.unsupported_models.get(m).is_some_and(|&u| u > now) {
                return false;
            }
            if let Some(label) = model_quota_label(Some(m)) {
                if self.is_window_near_by_id(a.id, label, now) {
                    return false;
                }
            }
        }
        true
    }

    fn model_routes(&self, now: i64) -> Vec<Value> {
        let Some(primary) = self.accounts.get(self.current_index) else {
            return Vec::new();
        };
        if primary.provider != PoolKind::Anthropic || !self.is_usable_view(primary, None, now) {
            return Vec::new();
        }
        let mut routes = Vec::new();
        for (model, &until) in &primary.unsupported_models {
            if until <= now {
                continue;
            }
            let target = self
                .selection_order_ids(Some(model), now)
                .into_iter()
                .filter_map(|id| self.account_by_id(id))
                .find(|a| self.is_usable_view(a, Some(model), now));
            routes.push(json!({
                "model": model,
                "reason": "unsupported",
                "account": target.map(|a| a.name.clone()),
                "n": target.map(|a| a.index + 1),
            }));
        }
        for label in primary.quota.model_weekly.keys() {
            if !self.is_window_near_by_id(primary.id, label, now) {
                continue;
            }
            let target = self
                .selection_order_ids(None, now)
                .into_iter()
                .filter_map(|id| self.account_by_id(id))
                .find(|a| self.is_usable_view(a, None, now) && !self.is_window_near_by_id(a.id, label, now));
            routes.push(json!({
                "model": Value::Null,
                "window": label,
                "reason": "weekly",
                "account": target.map(|a| a.name.clone()),
                "n": target.map(|a| a.index + 1),
            }));
        }
        routes
    }

    fn manual_block(&mut self, id: u64, view_only: bool, now: i64) -> Option<&'static str> {
        let Some(pos) = self.index_of_id(id) else {
            return Some("removed");
        };
        if self.accounts[pos].is_routed() {
            return Some("route-only");
        }
        if !self.accounts[pos].enabled {
            return Some("disabled");
        }
        if self.accounts[pos].status == AccountStatus::Error {
            return Some("error");
        }
        let ok = if view_only {
            self.is_usable_view(&self.accounts[pos], None, now)
        } else {
            self.is_usable_now_by_id(id, now)
        };
        if ok {
            return None;
        }
        let a = &self.accounts[pos];
        if a.rate_limited_until.is_some_and(|u| now < u) {
            return Some("throttled");
        }
        if self.is_capacity_cooling_active(a, None, now) {
            return Some("cooling");
        }
        Some("limit")
    }

    fn primary_model(&self) -> Option<&'static str> {
        (self.provider == PoolKind::Agy).then_some("gemini")
    }

    fn release_manual_inner(&mut self, why: &str, repick: bool, now: i64) -> Option<String> {
        let id = self.manual_account_id.take()?;
        let name = self.account_by_id(id).map(|a| a.name.clone());
        if let Some(ref n) = name {
            info!(
                "[{}] Manual account \"{n}\" released: {why} — back to the automatic order",
                self.provider.display_title()
            );
        }
        if repick {
            let primary_model = self.primary_model();
            if let Some(best_id) = self.select_best(None, primary_model, now) {
                if let Some(idx) = self.index_of_id(best_id) {
                    self.current_index = idx;
                }
            }
            self.last_eval_at = now;
        }
        name
    }

    fn manual_now(&mut self, now: i64) -> Option<u64> {
        let id = self.manual_account_id?;
        if let Some(why) = self.manual_block(id, false, now) {
            let text = match why {
                "removed" => "removed",
                "route-only" => "it takes only its own paths now",
                "disabled" => "disabled",
                "error" => "error",
                "throttled" => "throttled",
                "cooling" => "capacity cooldown",
                _ => "at the switch threshold",
            };
            self.release_manual_inner(text, true, now);
            return None;
        }
        if let Some(idx) = self.index_of_id(id) {
            self.current_index = idx;
        }
        Some(id)
    }

    fn manual_for(&mut self, exclude: &HashSet<u64>, model: Option<&str>, now: i64) -> Option<u64> {
        let id = self.manual_now(now)?;
        if !exclude.contains(&id) && self.is_available_by_id(id, model, now) {
            Some(id)
        } else {
            None
        }
    }

    /// An unmeasured account that should get a measuring request: it has attempts left, or its
    /// last one is [`DEFAULT_REEVAL_INTERVAL_MS`] old (so running out is never for good).
    fn is_warmup_target(&mut self, id: u64, model: Option<&str>, now: i64) -> bool {
        if !self.is_available_by_id(id, model, now) {
            return false;
        }
        let Some(a) = self.account_by_id(id) else {
            return false;
        };
        !self.is_measured(a)
            && (a.warmup_tries < self.max_warmup_tries
                || now - a.warmup_last_at >= DEFAULT_REEVAL_INTERVAL_MS)
    }

    fn next_warmup(&mut self, model: Option<&str>, now: i64) -> Option<u64> {
        let n = self.accounts.len();
        for i in 0..n {
            let idx = (self.warmup_cursor + i) % n;
            let id = self.accounts[idx].id;
            if self.is_warmup_target(id, model, now) {
                self.warmup_cursor = idx + 1;
                self.accounts[idx].warmup_tries += 1;
                self.accounts[idx].warmup_last_at = now;
                return Some(id);
            }
        }
        None
    }

    fn recover_soonest(&mut self, model: Option<&str>, now: i64) -> Option<u64> {
        let mut soonest_id = None;
        let mut soonest_time = i64::MAX;
        for a in &self.accounts {
            if !a.enabled || a.status == AccountStatus::Error || a.is_routed() {
                continue;
            }
            if self.is_capacity_cooling(a, model, now) {
                continue;
            }
            // An agy account is held per group (block, spent window): still held = not revived.
            if a.provider == PoolKind::Agy && self.account_free_at(a, model, now).is_some() {
                continue;
            }
            if let Some(m) = model {
                if a.unsupported_models.get(m).is_some_and(|&u| u > now) {
                    continue;
                }
                if let Some(label) = model_quota_label(Some(m)) {
                    if self.is_window_near_by_id(a.id, label, now) {
                        continue;
                    }
                }
            }
            let reset_time = a
                .rate_limited_until
                .or(a.quota.unified5h_reset)
                .or(a.quota.unified7d_reset)
                .or_else(|| a.quota.resets_at.as_deref().and_then(parse_iso_ms));
            if let Some(rt) = reset_time {
                if rt < soonest_time {
                    soonest_time = rt;
                    soonest_id = Some(a.id);
                }
            }
        }
        if let Some(sid) = soonest_id {
            if soonest_time <= now {
                if let Some(pos) = self.index_of_id(sid) {
                    self.accounts[pos].status = AccountStatus::Active;
                    self.accounts[pos].rate_limited_until = None;
                    self.accounts[pos].error_reason = None;
                    self.current_index = pos;
                    return Some(sid);
                }
            }
        }
        None
    }

    fn select_best(
        &mut self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
        now: i64,
    ) -> Option<u64> {
        let ids: Vec<u64> = self.accounts.iter().map(|a| a.id).collect();
        let mut eligible_ids = Vec::new();
        for id in ids {
            if exclude.is_some_and(|e| e.contains(&id)) {
                continue;
            }
            if self.is_available_by_id(id, model, now) {
                eligible_ids.push(id);
            }
        }
        if eligible_ids.is_empty() {
            return if exclude.is_some() {
                None
            } else {
                self.recover_soonest(model, now)
            };
        }
        self.best_of(eligible_ids, model, now)
    }

    /// The first of `eligible_ids` in the usual order; a tie goes to the next one after the
    /// current account. Moves nothing.
    fn best_of(&self, mut eligible_ids: Vec<u64>, model: Option<&str>, now: i64) -> Option<u64> {
        eligible_ids.sort_by(|&ia, &ib| {
            let a = self.account_by_id(ia).unwrap();
            let b = self.account_by_id(ib).unwrap();
            self.selection_compare(a, b, model, now)
        });
        let top = self.account_by_id(*eligible_ids.first()?)?;
        let p0 = top.priority.unwrap_or(i64::MAX);
        let w0 = self.weekly_reset_time(top, model, now);
        let r0 = self.session_reset_time(top, model, now);
        let u0 = self.session_utilization(top, model);

        let mut tied: Vec<(usize, u64)> = eligible_ids
            .iter()
            .filter_map(|&id| {
                let a = self.account_by_id(id)?;
                if a.priority.unwrap_or(i64::MAX) == p0
                    && self.weekly_reset_time(a, model, now) == w0
                    && self.session_reset_time(a, model, now) == r0
                    && (self.session_utilization(a, model) - u0).abs() < f64::EPSILON
                {
                    Some((a.index, id))
                } else {
                    None
                }
            })
            .collect();
        tied.sort_by_key(|&(idx, _)| idx);
        if tied.len() <= 1 {
            return Some(eligible_ids[0]);
        }
        tied.iter()
            .find(|&&(idx, _)| idx > self.current_index)
            .or_else(|| tied.first())
            .map(|&(_, id)| id)
    }

    fn get_active_account_id(
        &mut self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
        measures_quota: bool,
        now: i64,
    ) -> Option<u64> {
        // A request that cannot measure stays on the measured accounts while one can take it
        // (a manual pick still decides for itself).
        if !measures_quota && self.manual_now(now).is_none() {
            let (measured, unmeasured): (Vec<u64>, Vec<u64>) = self
                .accounts
                .iter()
                .map(|a| a.id)
                .partition(|&id| self.account_by_id(id).is_some_and(|a| self.is_measured(a)));
            let mut ex = exclude.cloned().unwrap_or_default();
            if !unmeasured.is_empty()
                && measured
                    .into_iter()
                    .any(|id| !ex.contains(&id) && self.is_available_by_id(id, model, now))
            {
                ex.extend(unmeasured);
                return self.select_best(Some(&ex), model, now);
            }
        }
        if let Some(ex) = exclude.filter(|e| !e.is_empty()) {
            return self
                .manual_for(ex, model, now)
                .or_else(|| self.select_best(Some(ex), model, now));
        }
        if let Some(mid) = self.manual_now(now) {
            return if self.is_available_by_id(mid, model, now) {
                Some(mid)
            } else {
                self.select_best(None, model, now)
            };
        }
        if let Some(wid) = measures_quota.then(|| self.next_warmup(model, now)).flatten() {
            if let Some(idx) = self.index_of_id(wid) {
                self.current_index = idx;
            }
            return Some(wid);
        }

        let current_id = self.accounts.get(self.current_index).map(|a| a.id);
        let current_ok = current_id.is_some_and(|cid| self.is_available_by_id(cid, model, now));
        if !current_ok {
            let best = self.select_best(None, model, now);
            if current_id.is_some_and(|cid| self.keep_current_sticky(cid, model, now)) {
                return best;
            }
            if let Some(bid) = best {
                if let Some(idx) = self.index_of_id(bid) {
                    self.current_index = idx;
                }
                self.last_eval_at = now;
            }
            return best;
        }
        let cid = current_id.unwrap();
        let skip_3p_reeval = self
            .account_by_id(cid)
            .is_some_and(|a| a.provider == PoolKind::Agy && agy_model_group(model) == Some("3p"));
        if self.reeval_interval_ms > 0
            && now - self.last_eval_at >= self.reeval_interval_ms
            && !skip_3p_reeval
        {
            self.last_eval_at = now;
            if let Some(bid) = self.select_best(None, model, now) {
                if let Some(idx) = self.index_of_id(bid) {
                    if idx != self.current_index {
                        self.current_index = idx;
                        return Some(bid);
                    }
                }
            }
        }
        let measured = self.account_by_id(cid).is_some_and(|a| self.is_measured(a));
        if !measured {
            if let Some(bid) = self.select_best(None, model, now) {
                if let Some(idx) = self.index_of_id(bid) {
                    self.current_index = idx;
                }
                return Some(bid);
            }
        }
        Some(cid)
    }

    /// The current account cannot serve this `model` but still serves the pool's primary model:
    /// the request is routed around it for this model only and the current pick stays put.
    fn keep_current_sticky(&mut self, cid: u64, model: Option<&str>, now: i64) -> bool {
        if model.is_none() {
            return false;
        }
        let is_agy = self
            .account_by_id(cid)
            .is_some_and(|a| a.provider == PoolKind::Agy);
        if is_agy {
            agy_model_group(model) != Some("gemini")
                && self.is_available_by_id(cid, Some("gemini"), now)
        } else {
            self.is_available_by_id(cid, None, now)
        }
    }

    /// Single-active-account (Codex): settle the POOL's current pick and return it. It moves
    /// only for a real switch — a manual pick, a re-evaluation to a strictly better account
    /// (every `reeval_interval_ms`), or a current account that can no longer serve the pool.
    /// Per-request reasons — this request's `exclude` (a retry), or a model the current account
    /// does not serve (`keep_current_sticky`) — never move it; those requests get a one-off
    /// account from [`Self::single_active_target`].
    fn single_active_settle_current(&mut self, model: Option<&str>, now: i64) -> Option<u64> {
        if let Some(mid) = self.manual_now(now) {
            return Some(mid);
        }
        let cid = self.accounts.get(self.current_index).map(|a| a.id)?;
        if self.is_available_by_id(cid, model, now) {
            if self.reeval_interval_ms > 0 && now - self.last_eval_at >= self.reeval_interval_ms {
                self.last_eval_at = now;
                // Pool-level, so `exclude` plays no part. Switch only to a strictly better
                // account (as `reprioritize`): every switch costs a drain pause here, so a tie
                // never moves the pool.
                if let Some(bid) = self.select_best(None, model, now) {
                    let strictly_better = bid != cid
                        && match (self.account_by_id(bid), self.account_by_id(cid)) {
                            (Some(b), Some(c)) => {
                                self.selection_compare(b, c, model, now)
                                    == std::cmp::Ordering::Less
                            }
                            _ => false,
                        };
                    if strictly_better {
                        self.current_index = self.index_of_id(bid)?;
                        return Some(bid);
                    }
                }
            }
            return Some(cid);
        }
        if self.keep_current_sticky(cid, model, now) {
            return Some(cid);
        }
        let best = self.select_best(None, model, now)?;
        self.current_index = self.index_of_id(best)?;
        self.last_eval_at = now;
        Some(best)
    }

    /// Single-active-account: the account a request goes to when no account is busy — the
    /// current pick, or, when this request excludes it (a retry) or needs a model it does not
    /// serve, a one-off pick that leaves the current pick in place.
    fn single_active_target(
        &mut self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
        now: i64,
    ) -> Option<u64> {
        if let Some(cid) = self.single_active_settle_current(model, now) {
            if !exclude.is_some_and(|e| e.contains(&cid)) && self.is_available_by_id(cid, model, now)
            {
                return Some(cid);
            }
        }
        self.select_best(exclude, model, now)
    }

    /// Single-active-account: the serving account still has requests in flight.
    fn serving_busy_id(&self) -> Option<u64> {
        self.serving_account_id
            .filter(|&sid| self.account_by_id(sid).is_some_and(|a| a.inflight > 0))
    }

    /// Single-active-account: the busy serving account must drain — it takes no more requests,
    /// so it reaches idle even under steady load and the pool continues where it must go:
    /// - a manual pick changed *after* this serving period started and is not the serving
    ///   account (a manual pick that was already set before a one-off model bypass or retry
    ///   started still lets concurrent bypass traffic join the busy account);
    /// - without a manual pick, the current pick moved away from the pick the busy serving
    ///   period started under (re-evaluation, unusable current);
    /// - a queued request cannot be taken by the busy account (it excludes it, needs a model
    ///   it does not serve, or prefers another account): new requests joining it would starve
    ///   that request.
    fn single_active_switching(&mut self, now: i64) -> bool {
        let Some(sid) = self.serving_busy_id() else {
            return false;
        };
        let current_id = self.accounts.get(self.current_index).map(|a| a.id);
        let manual_moved = self
            .manual_account_id
            .is_some_and(|mid| self.manual_account_id != self.serving_manual && mid != sid);
        let home_moved = self.manual_account_id.is_none() && current_id != self.serving_home;
        if manual_moved || home_moved {
            return true;
        }
        let sid_uuid = self.account_by_id(sid).and_then(|a| a.account_uuid.clone());
        let mut models: Vec<Option<String>> = Vec::new();
        for w in self.waiters.iter().filter(|w| !w.tx.is_closed()) {
            if w.exclude.contains(&sid)
                || w
                    .preferred_uuid
                    .as_ref()
                    .is_some_and(|u| Some(u) != sid_uuid.as_ref())
            {
                return true;
            }
            if !models.contains(&w.model) {
                models.push(w.model.clone());
            }
        }
        models
            .iter()
            .any(|m| !self.is_available_by_id(sid, m.as_deref(), now))
    }

    /// Single-active-account: a request that found no slot may wait — a removed serving
    /// account is still draining, or the busy account cannot take this request (a switch is
    /// draining, it is excluded, it does not serve the model, or it is full) and some account
    /// can once it drains.
    fn single_active_switch_pending(
        &mut self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
        now: i64,
    ) -> bool {
        if !self.single_active_account {
            return false;
        }
        if self.draining_serving.is_some_and(|(_, n)| n > 0) {
            return true;
        }
        if self.serving_busy_id().is_none() {
            return false;
        }
        self.single_active_target(exclude, model, now).is_some()
    }

    /// Single-active-account: the busy account cannot take this request at all (not merely full),
    /// and another one will once the busy one has drained.
    fn single_active_waits_for_switch(
        &mut self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
        now: i64,
    ) -> bool {
        if !self.single_active_switch_pending(exclude, model, now) {
            return false;
        }
        let Some(sid) = self.serving_busy_id() else {
            // A removed serving account is still draining.
            return self.single_active_target(exclude, model, now).is_some();
        };
        exclude.is_some_and(|e| e.contains(&sid))
            || !self.is_available_by_id(sid, model, now)
            || self.single_active_switching(now)
    }

    /// Single-active-account: reserve a slot on `id`. An idle pool starts a new serving period
    /// under the current pick; a busy one is joined.
    fn single_active_serve(&mut self, id: u64) -> Option<AcquiredAccount> {
        let idx = self.index_of_id(id)?;
        if self.serving_busy_id().is_none() {
            self.serving_account_id = Some(id);
            self.serving_home = self.accounts.get(self.current_index).map(|a| a.id);
            self.serving_manual = self.manual_account_id;
        }
        self.accounts[idx].inflight += 1;
        Some(AcquiredAccount::from(&self.accounts[idx]))
    }

    /// See [`AccountManager::acquire_failure_reason`].
    fn acquire_failure_reason(
        &mut self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
        path: Option<&str>,
        now: i64,
    ) -> AcquireFailureReason {
        let lane = self.lane(path);
        if lane.is_empty() && !self.accounts.is_empty() {
            return AcquireFailureReason::NoRoute;
        }
        let enabled: Vec<(u64, bool)> = self
            .accounts
            .iter()
            .filter(|a| a.enabled && lane.contains(&a.id))
            .map(|a| (a.id, a.status == AccountStatus::Error))
            .collect();
        if enabled.is_empty() {
            return AcquireFailureReason::NoEnabledAccounts;
        }
        let live: Vec<u64> = enabled.iter().filter(|e| !e.1).map(|e| e.0).collect();
        if live.is_empty() {
            return AcquireFailureReason::AllAuthError;
        }
        if self.single_active_waits_for_switch(exclude, model, now) {
            return AcquireFailureReason::SwitchDraining;
        }
        // The accounts this request may still use; when it has excluded every one of them the
        // answer describes all of them.
        let mut candidates: Vec<u64> = live
            .iter()
            .copied()
            .filter(|id| !exclude.is_some_and(|e| e.contains(id)))
            .collect();
        if candidates.is_empty() {
            candidates = live;
        }
        let mut short_ms: Option<i64> = None;
        for &id in &candidates {
            // Servable but no free slot (or a lapsed cooldown still draining in-flight requests).
            if self.can_serve_by_id(id, model, now) {
                return AcquireFailureReason::AllCapped;
            }
            if self.is_near_quota_by_id(id, model, now) {
                continue;
            }
            // Not quota-held (by the same near rule as above, so a group the request does not
            // gate on never counts): only short holds can be what keeps it.
            match self
                .account_by_id(id)
                .and_then(|a| Self::short_hold_until(a, model, now))
            {
                Some(t) => short_ms = Some(short_ms.map_or(t - now, |s| s.min(t - now))),
                // No active hold: a lapsed capacity cooldown still draining in-flight requests.
                None => return AcquireFailureReason::AllCapped,
            }
        }
        match short_ms {
            Some(retry_ms) => AcquireFailureReason::ShortCooldown { retry_ms },
            None => AcquireFailureReason::QuotaExhausted,
        }
    }

    fn any_capped(
        &mut self,
        exclude: Option<&HashSet<u64>>,
        model: Option<&str>,
        path: Option<&str>,
        now: i64,
    ) -> bool {
        for id in self.lane(path) {
            if exclude.is_some_and(|e| e.contains(&id)) {
                continue;
            }
            if self.can_serve_by_id(id, model, now) && !self.has_capacity_by_id(id) {
                return true;
            }
        }
        false
    }

    fn try_acquire(
        &mut self,
        exclude: Option<&HashSet<u64>>,
        affinity_key: Option<&str>,
        model: Option<&str>,
        preferred_uuid: Option<&str>,
        kind: RequestKind<'_>,
        now: i64,
    ) -> Option<AcquiredAccount> {
        let measures_quota = kind.measures_quota;
        if let Some(mut lane) = self.claimed_lane(kind.path) {
            // Beside the pool's order: the current account, a manual pick and the connection's
            // affinity are about the other requests and stay as they are.
            lane.retain(|&id| {
                !exclude.is_some_and(|e| e.contains(&id))
                    && self.can_serve_by_id(id, model, now)
                    && self.has_capacity_by_id(id)
            });
            let id = self.best_of(lane, model, now)?;
            let a = self.account_by_id_mut(id)?;
            a.inflight += 1;
            return Some(AcquiredAccount::from(&*a));
        }
        if self.single_active_account {
            // One account serves at a time (Codex sequential routing, dd2445e): while an account
            // is busy a request joins it or waits for it to drain — a failover retry or a
            // model bypass never starts a second account alongside it. A switch (see
            // `single_active_switching`: a manual pick elsewhere, a moved current pick, or a
            // queued request the busy account cannot take) stops new requests from joining
            // the busy account, so it drains even under steady load instead of starving the
            // switch. Queued requests: see `single_active_switch_pending`.
            if self.draining_serving.is_some_and(|(_, n)| n > 0) {
                return None;
            }
            let chosen_id = if let Some(uuid) = preferred_uuid {
                self.accounts
                    .iter()
                    .find(|a| a.account_uuid.as_deref() == Some(uuid))
                    .map(|a| a.id)?
            } else if let Some(sid) = self.serving_busy_id() {
                self.single_active_settle_current(model, now);
                if self.single_active_switching(now) {
                    return None;
                }
                sid
            } else {
                self.single_active_target(exclude, model, now)?
            };
            if self.serving_busy_id().is_some_and(|sid| sid != chosen_id)
                || !self.is_available_by_id(chosen_id, model, now)
                || exclude.is_some_and(|e| e.contains(&chosen_id))
                || !self.has_capacity_by_id(chosen_id)
            {
                return None;
            }
            return self.single_active_serve(chosen_id);
        }

        if let Some(uuid) = preferred_uuid {
            let pid = self
                .accounts
                .iter()
                .find(|a| a.account_uuid.as_deref() == Some(uuid))
                .map(|a| a.id)?;
            if !self.is_available_by_id(pid, model, now)
                || exclude.is_some_and(|e| e.contains(&pid))
                || !self.has_capacity_by_id(pid)
            {
                return None;
            }
            let idx = self.index_of_id(pid)?;
            self.accounts[idx].inflight += 1;
            if let Some(key) = affinity_key {
                self.set_affinity(key, pid);
            }
            return Some(AcquiredAccount::from(&self.accounts[idx]));
        }

        // Soft connection/session affinity (deferred until cold-start warmup finishes)
        let ids_snapshot: Vec<u64> = self.accounts.iter().map(|a| a.id).collect();
        let any_warmup = measures_quota
            && ids_snapshot
                .iter()
                .any(|&id| self.is_warmup_target(id, model, now));
        if let Some(key) = affinity_key.filter(|_| !any_warmup) {
            if let Some(&home_id) = self.affinity.get(key) {
                let home_ok = self.account_by_id(home_id).is_some_and(|a| self.is_measured(a))
                    && self.is_available_by_id(home_id, model, now)
                    && self.has_capacity_by_id(home_id)
                    && !exclude.is_some_and(|e| e.contains(&home_id));
                if home_ok {
                    // Move once to a strictly ahead primary or manual pick.
                    if let Some(primary_id) =
                        self.get_active_account_id(None, model, measures_quota, now)
                    {
                        let is_manual = self.manual_account_id == Some(primary_id);
                        let strictly_ahead = primary_id != home_id
                            && (is_manual
                                || match (self.account_by_id(primary_id), self.account_by_id(home_id)) {
                                    (Some(p), Some(h)) => {
                                        self.selection_compare(p, h, model, now)
                                            == std::cmp::Ordering::Less
                                    }
                                    _ => false,
                                });
                        if strictly_ahead
                            && self.accounts.get(self.current_index).map(|a| a.id) == Some(primary_id)
                            && self.is_available_by_id(primary_id, model, now)
                            && self.has_capacity_by_id(primary_id)
                            && !exclude.is_some_and(|e| e.contains(&primary_id))
                        {
                            self.set_affinity(key, primary_id);
                            let idx = self.index_of_id(primary_id)?;
                            self.accounts[idx].inflight += 1;
                            return Some(AcquiredAccount::from(&self.accounts[idx]));
                        }
                    }
                    let idx = self.index_of_id(home_id)?;
                    self.accounts[idx].inflight += 1;
                    return Some(AcquiredAccount::from(&self.accounts[idx]));
                }
            }
        }

        // Fold capped accounts into effective exclude set.
        let mut eff = exclude.cloned().unwrap_or_default();
        for id in ids_snapshot {
            if eff.contains(&id) {
                continue;
            }
            if self.is_available_by_id(id, model, now) && !self.has_capacity_by_id(id) {
                eff.insert(id);
            }
        }
        let chosen_id = if eff.is_empty() {
            self.get_active_account_id(None, model, measures_quota, now)
        } else {
            self.get_active_account_id(Some(&eff), model, measures_quota, now)
        }?;
        if !self.is_available_by_id(chosen_id, model, now)
            || !self.has_capacity_by_id(chosen_id)
            || eff.contains(&chosen_id)
        {
            return None;
        }
        let idx = self.index_of_id(chosen_id)?;
        self.accounts[idx].inflight += 1;
        if let Some(key) = affinity_key {
            let home_usable = self
                .affinity
                .get(key)
                .copied()
                .is_some_and(|hid| self.is_available_by_id(hid, model, now));
            if !home_usable {
                self.set_affinity(key, chosen_id);
            }
        }
        Some(AcquiredAccount::from(&self.accounts[idx]))
    }

    fn drain_waiters(&mut self, now: i64) {
        // One pass in FIFO order: each waiter is popped, tried, and (if it keeps waiting) put
        // back at the end, so while one is tried every other queued waiter stays visible to
        // `single_active_switching` — a waiter the busy account cannot take keeps later ones
        // from joining it in this same pass.
        for _ in 0..self.waiters.len() {
            let Some(waiter) = self.waiters.pop_front() else {
                break;
            };
            if waiter.tx.is_closed() {
                continue;
            }
            let ex = (!waiter.exclude.is_empty()).then_some(&waiter.exclude);
            if let Some(acct) = self.try_acquire(
                ex,
                waiter.affinity_key.as_deref(),
                waiter.model.as_deref(),
                waiter.preferred_uuid.as_deref(),
                RequestKind { measures_quota: waiter.measures_quota, path: waiter.path.as_deref() },
                now,
            ) {
                let id = acct.id;
                if waiter.tx.send(Some(acct)).is_err() {
                    // The waiter went away between the closed check and the send: undo the slot
                    // try_acquire reserved, including a serving claim it made for this waiter.
                    let idle = if let Some(a) = self.account_by_id_mut(id) {
                        a.inflight = a.inflight.saturating_sub(1);
                        a.inflight == 0
                    } else {
                        false
                    };
                    if idle && self.serving_account_id == Some(id) {
                        self.serving_account_id = None;
                    }
                }
                continue;
            }
            let can_wait = match waiter.preferred_uuid.as_deref() {
                None => {
                    self.any_capped(ex, waiter.model.as_deref(), waiter.path.as_deref(), now)
                        || self.single_active_switch_pending(ex, waiter.model.as_deref(), now)
                }
                Some(uuid) => self
                    .accounts
                    .iter()
                    .find(|a| a.account_uuid.as_deref() == Some(uuid))
                    .map(|a| a.id)
                    .is_some_and(|id| {
                        self.is_available_by_id(id, waiter.model.as_deref(), now)
                            && !self.has_capacity_by_id(id)
                            && !waiter.exclude.contains(&id)
                    }),
            };
            if !can_wait {
                let _ = waiter.tx.send(None);
            } else {
                self.waiters.push_back(waiter);
            }
        }
    }

    fn reprioritize(&mut self, now: i64) {
        if self.manual_now(now).is_some() {
            return;
        }
        let primary_model = self.primary_model();
        let Some(best_id) = self.select_best(None, primary_model, now) else {
            return;
        };
        let best_idx = self.index_of_id(best_id).unwrap();
        if best_idx == self.current_index {
            return;
        }
        let cur_id = self.accounts.get(self.current_index).map(|a| a.id);
        let cur_avail = cur_id.is_some_and(|cid| self.is_available_by_id(cid, primary_model, now));
        let strictly_better = cur_id.is_some_and(|cid| {
            let best = self.account_by_id(best_id).unwrap();
            let cur = self.account_by_id(cid).unwrap();
            self.selection_compare(best, cur, primary_model, now) == std::cmp::Ordering::Less
        });
        if cur_avail && !strictly_better {
            return;
        }
        self.current_index = best_idx;
        self.last_eval_at = now;
    }

    fn reprioritize_if_current_unusable(&mut self, now: i64) {
        if let Some(cur_id) = self.accounts.get(self.current_index).map(|a| a.id) {
            if !self.is_usable_now_by_id(cur_id, now) {
                self.reprioritize(now);
            }
        }
    }

    fn has_other_available_by_id(&mut self, account_id: u64, now: i64) -> bool {
        // An account kept to its own paths cannot stand in for the others, nor they for it.
        let routed = self.account_by_id(account_id).is_some_and(LiveAccount::is_routed);
        let ids: Vec<u64> = self
            .accounts
            .iter()
            .filter(|a| a.id != account_id && a.is_routed() == routed)
            .map(|a| a.id)
            .collect();
        ids.into_iter().any(|id| self.can_serve_by_id(id, None, now))
    }

    fn mark_auth_error_by_id(&mut self, account_id: u64, reason: &str, now: i64) {
        let Some(pos) = self.index_of_id(account_id) else {
            return;
        };
        let a = &mut self.accounts[pos];
        if a.provider == PoolKind::Codex {
            if let Some(c) = normalize_subscription_cancellation(a.subscription_cancellation.as_ref())
            {
                if c.status == "ended" {
                    a.status = AccountStatus::Error;
                    a.error_reason = Some("subscription-ended".to_string());
                    a.error_from_refresh = false;
                    return;
                }
                if c.status == "scheduled" && cancellation_is_due(Some(&c), now) {
                    let ended = SubscriptionCancellation {
                        status: "ended".to_string(),
                        recorded_at: c.recorded_at,
                        ends_at: c.ends_at,
                        ended_at: Some(iso_from_ms(now)),
                        evidence: Some("auth-failure-after-cancellation".to_string()),
                    };
                    a.subscription_cancellation = Some(ended.clone());
                    a.status = AccountStatus::Error;
                    a.error_reason = Some("subscription-ended".to_string());
                    a.error_from_refresh = false;
                    self.queue_meta(pos, AccountMetaChange::SubscriptionCancellation(Some(ended)));
                    return;
                }
            }
        }
        a.status = AccountStatus::Error;
        a.error_reason = Some(reason.to_string());
        a.error_from_refresh = reason == "refresh-failed";
        a.error_from_usage_poll = false;
    }

    /// Automatic reset-credit eligibility (JS `codexResetCreditEligibility`). `Ok(in_flight)`
    /// when eligible; `Err(reason)` otherwise. An in-flight redemption is joinable, so its ledger
    /// guards (credits/reserve/pending/cooldown) are skipped; the request-side guards (can the
    /// account serve the model, is it actually exhausted) always apply. Exhausted = a live
    /// exhaustion throttle, an upstream `unified_status == "rejected"`, or measured near-quota.
    fn reset_credit_eligibility(
        &mut self,
        id: u64,
        elig: &ResetCreditEligibility<'_>,
        in_flight: bool,
        now: i64,
    ) -> Result<bool, &'static str> {
        let Some(a) = self.account_by_id(id) else {
            return Err("removed");
        };
        if a.provider != PoolKind::Codex || a.account_type != "oauth" {
            return Err("not-codex-oauth");
        }
        if !a.enabled {
            return Err("disabled");
        }
        if a.status == AccountStatus::Error {
            return Err("error");
        }
        if a.credential.is_empty() {
            return Err("no-credential");
        }
        if !in_flight {
            let Some(credits) = a.quota.codex_reset_credits else {
                return Err("credits-unknown");
            };
            if credits <= elig.cfg.reserve as i64 {
                return Err(if credits == 0 { "no-credits" } else { "reserved" });
            }
            if is_codex_reset_credit_pending(
                a.quota.codex_reset_credit_last_outcome.as_deref(),
                a.quota.codex_reset_credit_last_at,
                a.quota.codex_reset_credits_at,
                now,
            ) {
                return Err("pending");
            }
            let last_at = a.quota.codex_reset_credit_last_at.unwrap_or(0);
            if elig.cfg.cooldown_ms > 0 && now - last_at < elig.cfg.cooldown_ms as i64 {
                return Err("cooldown");
            }
        }
        if let Some(m) = elig.model {
            if a.unsupported_models.get(m).is_some_and(|&u| u > now) {
                return Err("cannot-serve");
            }
        }
        let throttled = a.status == AccountStatus::Throttled
            && a.rate_limited_until.is_some_and(|u| u > now);
        let rejected = a.quota.unified_status.as_deref() == Some("rejected");
        if !(throttled || rejected || self.is_near_quota_by_id(id, None, now)) {
            return Err("not-exhausted");
        }
        Ok(in_flight)
    }

    /// When every currently active block on `a` (for `model`) has lifted: the latest block end,
    /// or `None` when no block with a known end is active.
    fn account_free_at(&self, a: &LiveAccount, model: Option<&str>, now: i64) -> Option<i64> {
        let thr = self.switch_threshold;
        let over = |u: Option<f64>| u.is_some_and(|v| v.is_finite() && v >= thr);
        let mut free_at: Option<i64> = None;
        let mut block_until = |t: Option<i64>| {
            if let Some(t) = t.filter(|&t| t > now) {
                free_at = Some(free_at.map_or(t, |f| f.max(t)));
            }
        };
        block_until(Self::short_hold_until(a, model, now));
        let q = &a.quota;
        if a.provider == PoolKind::Agy {
            let group = agy_model_group(model).unwrap_or("gemini");
            if let Some(entry) = q.agy_groups.as_ref().and_then(|g| g.get(group)) {
                block_until(entry.blocked_until);
                for w in [&entry.five_hour, &entry.weekly] {
                    if over(w.utilization) {
                        block_until(w.reset);
                    }
                }
            }
        } else if !matches!(a.provider, PoolKind::Grok | PoolKind::Cursor) {
            if over(q.unified5h) && q.session_window_stated != Some(false) {
                block_until(q.unified5h_reset);
            }
            if over(q.unified7d) {
                block_until(q.unified7d_reset);
            }
            let ratio_over = |lim: Option<i64>, rem: Option<i64>| {
                lim.zip(rem)
                    .is_some_and(|(l, r)| l > 0 && (1.0 - r as f64 / l as f64) >= thr)
            };
            if ratio_over(q.tokens_limit, q.tokens_remaining) {
                block_until(
                    q.tokens_reset
                        .as_deref()
                        .or(q.resets_at.as_deref())
                        .and_then(parse_iso_ms),
                );
            }
            if ratio_over(q.requests_limit, q.requests_remaining) {
                block_until(
                    q.requests_reset
                        .as_deref()
                        .or(q.resets_at.as_deref())
                        .and_then(parse_iso_ms),
                );
            }
            if let Some(label) = model_quota_label(model) {
                if let Some(w) = q.model_weekly.get(label) {
                    if over(w.utilization) {
                        block_until(w.reset);
                    }
                }
            }
        }
        free_at
    }

    /// When the short holds on `a` for `model` lift (`rate_limited_until`, capacity cooldown,
    /// model quarantine): the latest still-active end, `None` when none is active.
    fn short_hold_until(a: &LiveAccount, model: Option<&str>, now: i64) -> Option<i64> {
        let model_holds = match model {
            Some(m) => [
                a.capacity_cooldown.get(m).copied(),
                a.unsupported_models.get(m).copied(),
            ],
            None => [a.capacity_cooldown.values().copied().max(), None],
        };
        std::iter::once(a.rate_limited_until)
            .chain(model_holds)
            .flatten()
            .filter(|&t| t > now)
            .max()
    }

    /// Queue a metadata transition of the account at `pos` for the `on_account_meta_change` hook.
    fn queue_meta(&mut self, pos: usize, change: AccountMetaChange) {
        let Some(a) = self.accounts.get(pos) else {
            return;
        };
        self.meta_events.push(AccountMetaEvent {
            account_id: a.id,
            config_id: a.config_id.clone(),
            account_uuid: a.account_uuid.clone(),
            name: a.name.clone(),
            change,
        });
    }

    /// Drop affinity entries pointing at accounts that no longer exist, then keep the map
    /// within [`AFFINITY_MAX_ENTRIES`] (evicting arbitrary surplus entries; affinity is soft).
    fn prune_affinity(&mut self) {
        let live: HashSet<u64> = self.accounts.iter().map(|a| a.id).collect();
        self.affinity.retain(|_, id| live.contains(id));
        if self.affinity.len() > AFFINITY_MAX_ENTRIES {
            let surplus = self.affinity.len() - AFFINITY_MAX_ENTRIES;
            let drop_keys: Vec<String> = self.affinity.keys().take(surplus).cloned().collect();
            for k in drop_keys {
                self.affinity.remove(&k);
            }
        }
    }

    /// Record an affinity home, bounded by [`AFFINITY_MAX_ENTRIES`].
    fn set_affinity(&mut self, key: &str, id: u64) {
        if !self.affinity.contains_key(key) && self.affinity.len() >= AFFINITY_MAX_ENTRIES {
            self.prune_affinity();
            if self.affinity.len() >= AFFINITY_MAX_ENTRIES {
                if let Some(k) = self.affinity.keys().next().cloned() {
                    self.affinity.remove(&k);
                }
            }
        }
        self.affinity.insert(key.to_string(), id);
    }

    /// A new OAuth client for `pool` is new evidence for every refresh it refused: lift the
    /// failed-refresh backoff of that pool's accounts so the next sweep retries them at once.
    fn clear_refresh_backoff(&mut self, pool: PoolKind) {
        for a in self.accounts.iter_mut().filter(|a| a.provider == pool) {
            a.refresh_retry_at = None;
            a.refused_refresh_token = None;
        }
    }

    /// Remove the account at `pos`, re-index the rest, and fix up every index/id reference
    /// (current pick, manual pick, Codex serving account, affinity).
    fn remove_at(&mut self, pos: usize) -> LiveAccount {
        let removed = self.accounts.remove(pos);
        for (i, a) in self.accounts.iter_mut().enumerate() {
            a.index = i;
        }
        if self.current_index > pos {
            self.current_index -= 1;
        }
        if self.current_index >= self.accounts.len() {
            self.current_index = self.accounts.len().saturating_sub(1);
        }
        if self.manual_account_id == Some(removed.id) {
            self.manual_account_id = None;
            info!(
                "[{}] Manual account \"{}\" released: removed — back to the automatic order",
                self.provider.display_title(),
                removed.name
            );
        }
        if self.serving_account_id == Some(removed.id) {
            self.serving_account_id = None;
            if removed.inflight > 0 {
                self.draining_serving = Some((removed.id, removed.inflight));
            }
        }
        self.affinity.retain(|_, id| *id != removed.id);
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teamproxy_testkit::{never_finishes, wait_until, wait_until_blocking, within, HANG_GUARD};

    /// Queue wait for an acquire the test releases a slot for: generous, so it never times out.
    const QUEUED_MS: u64 = HANG_GUARD.as_millis() as u64;

    /// A request whose answer carries no quota headers.
    const UNMEASURING: RequestKind<'static> = RequestKind { measures_quota: false, path: None };

    fn make_agy_account(name: &str, enabled: Option<bool>, priority: Option<i64>) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            account_type: "oauth".to_string(),
            provider: Some("agy".to_string()),
            account_uuid: Some(format!("uuid-{name}")),
            access_token: Some(format!("tok-{name}")),
            refresh_token: Some(format!("rt-{name}")),
            enabled,
            priority,
            ..Default::default()
        }
    }

    fn make_agy_groups(gemini_util: f64, third_party_util: f64, reset_ms: i64) -> AgyGroups {
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(gemini_util),
                    reset: Some(reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(gemini_util),
                    reset: Some(reset_ms + 86_400_000),
                },
                blocked_until: None,
                blocked_reason: None,
                blocked_set_at: None,
                measured_at: None,
            },
            third_party: AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: Some(third_party_util),
                    reset: Some(reset_ms),
                },
                weekly: AgyWindow {
                    utilization: Some(third_party_util),
                    reset: Some(reset_ms + 86_400_000),
                },
                blocked_until: None,
                blocked_reason: None,
                blocked_set_at: None,
                measured_at: None,
            },
        }
    }

    /// Unranked Claude logins with these names.
    fn claude_pool(names: &[&str]) -> AccountManager {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.accounts = names
            .iter()
            .map(|n| AccountConfig {
                provider: Some("anthropic".to_string()),
                ..make_agy_account(n, None, None)
            })
            .collect();
        AccountManager::from_config(&cfg)
    }

    fn id_of(am: &AccountManager, name: &str) -> u64 {
        am.list_all_accounts().iter().find(|a| a.name == name).unwrap().id
    }

    /// Fold an accepted answer whose weekly window ends in `days` days.
    fn measure_weekly(am: &AccountManager, name: &str, days: i64) {
        let mut h = HeaderMap::new();
        h.insert("anthropic-ratelimit-unified-7d-utilization", "0.4".parse().unwrap());
        let reset = now_ms() / 1000 + days * 86_400;
        h.insert("anthropic-ratelimit-unified-7d-reset", reset.to_string().parse().unwrap());
        am.update_quota(id_of(am, name), &h, Some(200));
    }

    fn pick(am: &AccountManager) -> String {
        am.get_active_account(None, None).unwrap().name
    }

    #[test]
    fn an_account_measured_again_after_its_weekly_reset_is_ranked_on_the_next_request() {
        let am = claude_pool(&["late", "soon"]);
        measure_weekly(&am, "late", 6);
        measure_weekly(&am, "soon", 5);
        assert_eq!(pick(&am), "soon");
        {
            // `late`'s weekly window rolls over right after a re-evaluation.
            let mut st = am.state.lock().unwrap();
            st.last_eval_at = now_ms();
            st.accounts[0].quota.unified7d_reset = Some(now_ms() - 1);
        }
        assert_eq!(pick(&am), "late", "one request measures it");
        measure_weekly(&am, "late", 7);
        assert_eq!(pick(&am), "soon", "not five minutes later");
    }

    /// Two members of one ChatGPT workspace, who share its account UUID.
    fn workspace_members() -> TeamProxyConfig {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.accounts = ["alice", "bob"]
            .map(|n| AccountConfig {
                id: format!("acc-{n}"),
                provider: Some("codex".to_string()),
                account_uuid: Some("ws-1".to_string()),
                ..make_agy_account(n, None, None)
            })
            .to_vec();
        cfg
    }

    #[test]
    fn disk_sync_and_quota_snapshot_keep_workspace_members_apart() {
        let mut cfg = workspace_members();
        let am = AccountManager::from_config(&cfg);
        am.state.lock().unwrap().accounts[1].quota.unified7d = Some(0.7);
        let snap = am.export_quota_snapshot(None);

        cfg.accounts[1].access_token = Some("tok-bob-2".to_string());
        assert_eq!(am.sync_accounts_from_disk(&cfg), 0);
        {
            let st = am.state.lock().unwrap();
            let held: Vec<_> = st.accounts.iter().map(|a| (a.name.as_str(), a.credential.as_str())).collect();
            assert_eq!(held, [("alice", "tok-alice"), ("bob", "tok-bob-2")]);
        }
        let restored = AccountManager::from_config(&cfg);
        restored.import_quota_snapshot(&snap);
        let st = restored.state.lock().unwrap();
        assert_eq!([st.accounts[0].quota.unified7d, st.accounts[1].quota.unified7d], [None, Some(0.7)]);
    }

    /// The member that failed is the one serving, not the first with that UUID.
    #[test]
    fn rotation_by_a_shared_uuid_leaves_the_current_member() {
        let am = AccountManager::from_config(&workspace_members());
        am.state.lock().unwrap().current_index = 1;
        let res = am.rotate_active_account(None, Some("ws-1"));
        assert_eq!((&res["previousAccount"], &res["currentAccount"]), (&json!("bob"), &json!("alice")), "{res}");
    }

    /// `late` (6 days) is the current pick and was just evaluated; `other`'s week has just ended.
    fn pool_with_a_lapsed_week() -> AccountManager {
        let am = claude_pool(&["late", "other"]);
        measure_weekly(&am, "late", 6);
        measure_weekly(&am, "other", 7);
        assert_eq!(pick(&am), "late");
        {
            let mut st = am.state.lock().unwrap();
            st.last_eval_at = now_ms();
            st.accounts[1].quota.unified7d_reset = Some(now_ms() - 1);
        }
        am
    }

    /// The answer that opens the new week was in flight while the old one ended: no pick in
    /// between ever saw the account unmeasured.
    #[test]
    fn a_week_that_rolls_over_in_flight_is_ranked_on_the_next_request() {
        let am = pool_with_a_lapsed_week();
        measure_weekly(&am, "other", 5);
        assert_eq!(pick(&am), "other");
    }

    /// An API key has no week: its first reading (token limits) re-evaluates all the same, so the
    /// pool does not stay on the key it just measured.
    #[test]
    fn a_measured_api_key_hands_back_to_the_login_on_the_next_request() {
        let am = claude_pool(&["login", "key"]);
        measure_weekly(&am, "login", 5);
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[1].account_type = "apikey".to_string();
            st.last_eval_at = now_ms();
        }
        assert_eq!(pick(&am), "key", "one request measures it");
        let mut h = HeaderMap::new();
        h.insert("anthropic-ratelimit-tokens-limit", "1000".parse().unwrap());
        h.insert("anthropic-ratelimit-tokens-remaining", "900".parse().unwrap());
        h.insert("anthropic-ratelimit-tokens-reset", iso_from_ms(now_ms() + 60_000).parse().unwrap());
        am.update_quota(id_of(&am, "key"), &h, Some(200));
        assert_eq!([pick(&am), pick(&am)], ["login", "login"]);
    }

    /// A reading of the same week (its reset drifting by a second) starts no re-evaluation.
    #[test]
    fn another_reading_of_the_same_week_waits_for_the_interval() {
        let am = claude_pool(&["a"]);
        measure_weekly(&am, "a", 5);
        let evaluated = now_ms();
        {
            let mut st = am.state.lock().unwrap();
            st.last_eval_at = evaluated;
            st.accounts[0].quota.unified7d_reset = Some(now_ms() + 5 * 86_400_000 - 1_500);
        }
        measure_weekly(&am, "a", 5);
        assert_eq!(am.state.lock().unwrap().last_eval_at, evaluated);
    }

    #[test]
    fn a_lapsed_week_is_measured_again_while_a_five_hour_window_is_still_there() {
        for reset_5h in [Some(now_ms() + 3_600_000), None] {
            let am = pool_with_a_lapsed_week();
            {
                let mut st = am.state.lock().unwrap();
                let q = &mut st.accounts[1].quota;
                q.session_window_stated = Some(true);
                q.unified5h = Some(if reset_5h.is_some() { 0.1 } else { 0.0 });
                q.unified5h_reset = reset_5h;
            }
            assert_eq!(pick(&am), "other", "{reset_5h:?}: one request measures the new week");
            let q = am.account_quota(id_of(&am, "other")).unwrap();
            assert!(q.unified5h.is_some() && q.unified7d.is_none(), "only the week lapsed: {q:?}");
            measure_weekly(&am, "other", 7);
            assert_eq!(pick(&am), "late", "{reset_5h:?}: and the order follows at once");
        }
    }

    #[tokio::test]
    async fn a_codex_account_measured_by_the_usage_poll_is_ranked_on_the_next_request() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.accounts = ["late", "soon"]
            .map(|n| AccountConfig {
                provider: Some("codex".to_string()),
                ..make_agy_account(n, None, None)
            })
            .to_vec();
        let am = AccountManager::from_config(&cfg);
        let poll = |name: &str, days: i64| {
            let payload = json!({ "rate_limit": { "secondary_window": {
                "window_minutes": CODEX_WEEKLY_WINDOW_MINUTES, "used_percent": 10.0,
                "reset_after_seconds": days * 86_400 } } });
            assert!(am.update_codex_usage(id_of(&am, name), &payload));
        };
        poll("late", 6);
        am.state.lock().unwrap().last_eval_at = now_ms();
        let a = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(a.name, "late");
        am.release_account(a.id);
        poll("soon", 5);
        let a = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(a.name, "soon");
    }

    #[tokio::test]
    async fn a_queued_unmetered_request_spends_no_measuring_attempt() {
        let am = claude_pool(&["only"]);
        am.state.lock().unwrap().accounts[0].max_concurrent = 1;
        let held = am.acquire_account_for(None, 0, None, None, None, UNMEASURING).await.unwrap();
        let mut queued = Box::pin(am.acquire_account_for(None, QUEUED_MS, None, None, None, UNMEASURING));
        never_finishes("an acquire while the only slot is held", &mut queued).await;
        am.release_account(held.id);
        assert_eq!(queued.await.unwrap().name, "only");
        assert_eq!(am.state.lock().unwrap().accounts[0].warmup_tries, 0);
    }

    #[test]
    fn spent_measuring_attempts_come_back_one_at_a_time_every_five_minutes() {
        let am = claude_pool(&["late", "soon"]);
        measure_weekly(&am, "late", 6);
        for _ in 0..3 {
            assert_eq!(pick(&am), "soon");
            // A 429 without quota headers measures nothing.
            am.update_quota(id_of(&am, "soon"), &HeaderMap::new(), Some(429));
        }
        let age_last_attempt = |ms: i64| am.state.lock().unwrap().accounts[1].warmup_last_at -= ms;
        assert_eq!([pick(&am), pick(&am)], ["late", "late"], "attempts spent");
        age_last_attempt(DEFAULT_REEVAL_INTERVAL_MS - 60_000);
        assert_eq!(pick(&am), "late", "four minutes later");
        age_last_attempt(60_000);
        assert_eq!([pick(&am), pick(&am)], ["soon", "late"], "one more attempt, not three");
        age_last_attempt(DEFAULT_REEVAL_INTERVAL_MS);
        assert_eq!(pick(&am), "soon");
        measure_weekly(&am, "soon", 5);
        assert_eq!([pick(&am), pick(&am)], ["soon", "soon"], "measured: resets first");
    }

    #[tokio::test]
    async fn unmetered_requests_use_measured_accounts_and_no_measuring_attempts() {
        let am = claude_pool(&["unmeasured", "late", "soon"]);
        // Even a top-ranked account is passed over until it is measured.
        assert!(am.set_priority("unmeasured", Some(1)));
        measure_weekly(&am, "late", 6);
        measure_weekly(&am, "soon", 5);
        let tries = |am: &AccountManager| am.state.lock().unwrap().accounts[0].warmup_tries;
        for key in [None, Some("conn"), Some("conn")] {
            let a = am.acquire_account_for(None, 0, key, None, None, UNMEASURING).await.unwrap();
            assert_eq!(a.name, "soon");
            am.release_account(a.id);
        }
        assert_eq!(tries(&am), 0);
        let a = am.acquire_account(None, 0, Some("conn"), None, None).await.unwrap();
        assert_eq!((a.name.as_str(), tries(&am)), ("unmeasured", 1));
        am.release_account(a.id);
        // A manual pick is the operator's: it serves these requests even when unmeasured.
        am.use_account("unmeasured");
        let a = am.acquire_account_for(None, 0, None, None, None, UNMEASURING).await.unwrap();
        assert_eq!(a.name, "unmeasured");
        am.release_account(a.id);
        // With nothing measured at all the request is still served.
        let am = claude_pool(&["a", "b"]);
        assert!(am.acquire_account_for(None, 0, None, None, None, UNMEASURING).await.is_some());
        assert_eq!(tries(&am), 0);
    }

    #[test]
    fn session_window_is_reported_only_while_a_reading_is_live() {
        let am = claude_pool(&["a"]);
        let id = id_of(&am, "a");
        let stated = |am: &AccountManager| am.get_status(true)["accounts"][0]["quota"]["sessionWindowStated"].clone();
        assert_eq!(stated(&am), json!(false), "never measured");
        let mut h = HeaderMap::new();
        h.insert("anthropic-ratelimit-unified-5h-utilization", "0.0".parse().unwrap());
        am.update_quota(id, &h, Some(200));
        assert_eq!(stated(&am), json!(true), "an idle window has no reset");
        {
            // Shown, but it must not pass for a measurement: the weekly reset is still unknown.
            let st = am.state.lock().unwrap();
            assert!(!st.is_measured(&st.accounts[0]));
        }
        let reset = now_ms() / 1000 + 3_600;
        h.insert("anthropic-ratelimit-unified-5h-reset", reset.to_string().parse().unwrap());
        am.update_quota(id, &h, Some(200));
        assert_eq!(stated(&am), json!(true));
        am.state.lock().unwrap().accounts[0].quota.unified5h_reset = Some(now_ms() - 1);
        assert_eq!(stated(&am), json!(false), "the window ended and nothing was served since");

        // Only Claude logins answer the question; every other account keeps `null`.
        for (pool, kind) in [(PoolKind::Codex, "oauth"), (PoolKind::Agy, "oauth"), (PoolKind::Anthropic, "apikey")] {
            let mut cfg = TeamProxyConfig::create_default(pool);
            let mut acct = make_agy_account("x", None, None);
            acct.provider = Some(pool.as_provider_str().to_string());
            acct.account_type = kind.to_string();
            cfg.accounts = vec![acct];
            assert_eq!(stated(&AccountManager::from_config(&cfg)), Value::Null, "{pool:?} {kind}");
        }
    }

    #[test]
    fn agy_gemini_exhausted_reports_usable_current_account_and_advances_current_index() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.accounts = vec![
            make_agy_account("agy-1", None, None),
            make_agy_account("agy-2", None, None),
        ];
        let am = AccountManager::from_config(&cfg);
        let accts = am.list_all_accounts();
        let reset_ms = now_ms() + 3_600_000;

        // agy-1: gemini 100% exhausted, 3p available; agy-2: both available.
        am.update_agy_quota(accts[0].id, make_agy_groups(1.0, 0.1, reset_ms), None);
        am.update_agy_quota(accts[1].id, make_agy_groups(0.2, 0.2, reset_ms), None);

        // Exhausting the current account immediately reprioritizes to agy-2.
        assert_eq!(am.state.lock().unwrap().current_index, 1);
        let status = am.get_status(true);
        assert_eq!(status["currentAccount"], "agy-2");
        assert_eq!(status["currentAccountUuid"], "uuid-agy-2");
        assert_eq!(status["usableCount"], 1);
        assert_eq!(status["accounts"][0]["usable"], false);
        assert_eq!(status["accounts"][1]["usable"], true);

        // Even if current_index is stuck on 0 (e.g. restored snapshot before any request),
        // get_status still reports agy-2, and a gemini request advances current_index to 1.
        am.state.lock().unwrap().current_index = 0;
        assert_eq!(am.get_status(true)["currentAccount"], "agy-2");
        let active = am
            .get_active_account(None, Some("gemini-2.5-pro"))
            .expect("agy-2 should serve gemini-2.5-pro");
        assert_eq!(active.name, "agy-2");
        assert_eq!(am.state.lock().unwrap().current_index, 1);
        assert_eq!(am.get_status(true)["currentAccount"], "agy-2");
    }

    #[test]
    fn agy_3p_only_exhausted_routes_3p_without_moving_current_account() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.accounts = vec![
            make_agy_account("agy-1", None, None),
            make_agy_account("agy-2", None, None),
        ];
        let am = AccountManager::from_config(&cfg);
        let accts = am.list_all_accounts();
        let reset_ms = now_ms() + 3_600_000;

        // agy-1: gemini available, 3p 100% exhausted; agy-2: both available.
        am.update_agy_quota(accts[0].id, make_agy_groups(0.1, 1.0, reset_ms), None);
        am.update_agy_quota(accts[1].id, make_agy_groups(0.2, 0.2, reset_ms), None);

        // 3p request bypasses to agy-2, while current_index and currentAccount stay pinned on agy-1.
        let routed = am
            .get_active_account(None, Some("claude-sonnet-4"))
            .expect("agy-2 should serve claude-sonnet-4");
        assert_eq!(routed.name, "agy-2");
        assert_eq!(am.state.lock().unwrap().current_index, 0);
        assert_eq!(am.get_status(true)["currentAccount"], "agy-1");
    }

    #[test]
    fn agy_all_gemini_exhausted_reports_null_current_account() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.accounts = vec![
            make_agy_account("agy-1", None, None),
            make_agy_account("agy-2", None, None),
        ];
        let am = AccountManager::from_config(&cfg);
        let accts = am.list_all_accounts();
        let reset_ms = now_ms() + 3_600_000;

        am.update_agy_quota(accts[0].id, make_agy_groups(1.0, 0.1, reset_ms), None);
        am.update_agy_quota(accts[1].id, make_agy_groups(1.0, 0.1, reset_ms), None);

        let status = am.get_status(true);
        assert!(status["currentAccount"].is_null());
        assert!(status["currentAccountUuid"].is_null());
        assert_eq!(status["usableCount"], 0);
    }

    #[test]
    fn apply_startup_priority_moves_off_unusable_zero_account() {
        let reset_ms = now_ms() + 3_600_000;

        // Case 1: AGY index-0 has gemini exhausted, index-1 is usable with equal priority.
        let mut cfg_exhausted = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg_exhausted.accounts = vec![
            make_agy_account("agy-1", None, None),
            make_agy_account("agy-2", None, None),
        ];
        let am_exhausted = AccountManager::from_config(&cfg_exhausted);
        let accts = am_exhausted.list_all_accounts();
        am_exhausted.update_agy_quota(accts[0].id, make_agy_groups(1.0, 0.1, reset_ms), None);
        am_exhausted.update_agy_quota(accts[1].id, make_agy_groups(0.2, 0.2, reset_ms), None);
        // Simulate startup snapshot restoring current_index on exhausted index-0.
        am_exhausted.state.lock().unwrap().current_index = 0;

        assert!(am_exhausted.apply_startup_priority());
        assert_eq!(am_exhausted.state.lock().unwrap().current_index, 1);
        assert_eq!(am_exhausted.get_status(true)["currentAccount"], "agy-2");

        // Case 2: index-0 is disabled, index-1 is enabled and usable with equal priority.
        let mut cfg_disabled = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg_disabled.accounts = vec![
            make_agy_account("agy-1", Some(false), None),
            make_agy_account("agy-2", Some(true), None),
        ];
        let am_disabled = AccountManager::from_config(&cfg_disabled);
        assert!(am_disabled.apply_startup_priority());
        assert_eq!(am_disabled.state.lock().unwrap().current_index, 1);
        assert_eq!(am_disabled.get_status(true)["currentAccount"], "agy-2");

        // Case 3: both usable with equal priority -> keeps index 0 (no unnecessary churn).
        let mut cfg_both_ok = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg_both_ok.accounts = vec![
            make_agy_account("agy-1", None, None),
            make_agy_account("agy-2", None, None),
        ];
        let am_both_ok = AccountManager::from_config(&cfg_both_ok);
        assert!(!am_both_ok.apply_startup_priority());
        assert_eq!(am_both_ok.state.lock().unwrap().current_index, 0);
    }

    #[test]
    fn hold_utilization_keeps_later_reset_and_releases_on_earlier_or_expired_reset() {
        let now = 1_000_000i64;
        let prev_reset = Some(now + 60_000);
        let threshold = 0.99;

        // Same reset window: holds previous >= threshold within QUOTA_RELEASE_MARGIN.
        assert_eq!(
            hold_utilization(Some(0.995), Some(0.985), prev_reset, prev_reset, threshold, now),
            Some(0.995)
        );
        // Reset timestamp drifts later (+1s or +5h while old window is still live): same window, keeps hold (JS ae43942).
        assert_eq!(
            hold_utilization(
                Some(0.9903),
                Some(0.989),
                prev_reset,
                Some(now + 61_000),
                threshold,
                now
            ),
            Some(0.9903)
        );
        assert_eq!(
            hold_utilization(
                Some(0.995),
                Some(0.985),
                prev_reset,
                Some(now + 18_000_000),
                threshold,
                now
            ),
            Some(0.995)
        );
        // Reset timestamp moves earlier (nr < pr): new window, releases hold.
        assert_eq!(
            hold_utilization(
                Some(0.995),
                Some(0.985),
                prev_reset,
                Some(now + 30_000),
                threshold,
                now
            ),
            Some(0.985)
        );
        // Previous reset already expired (pr <= now): new window, releases hold.
        assert_eq!(
            hold_utilization(
                Some(0.995),
                Some(0.985),
                Some(now - 1),
                prev_reset,
                threshold,
                now
            ),
            Some(0.985)
        );
        // Clear drop below release margin (0.975 < 0.98): releases hold even on same window.
        assert_eq!(
            hold_utilization(Some(0.995), Some(0.975), prev_reset, prev_reset, threshold, now),
            Some(0.975)
        );
    }

    #[test]
    fn expired_throttled_recovers_to_active_in_get_status_and_is_usable_now() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.accounts = vec![
            make_agy_account("agy-1", None, None),
            make_agy_account("agy-2", None, None),
        ];
        let am = AccountManager::from_config(&cfg);
        let now = now_ms();

        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0].status = AccountStatus::Throttled;
            st.accounts[0].rate_limited_until = Some(now - 1_000);
            st.accounts[1].status = AccountStatus::Throttled;
            st.accounts[1].rate_limited_until = Some(now + 60_000);

            // Read-only view is already consistent with recovery for expired Throttled.
            assert!(st.is_usable_view(&st.accounts[0], None, now));
            assert!(!st.is_usable_view(&st.accounts[1], None, now));
        }

        let status = am.get_status(true);
        assert_eq!(status["accounts"][0]["status"], "active");
        assert_eq!(status["accounts"][0]["usable"], true);
        assert!(status["accounts"][0]["rateLimitedUntil"].is_null());
        assert_eq!(status["accounts"][1]["status"], "throttled");
        assert_eq!(status["accounts"][1]["usable"], false);
        assert_eq!(status["usableCount"], 1);
        assert_eq!(status["currentAccount"], "agy-1");

        // Also verify direct is_usable_now_by_id recovery when rate_limited_until is None.
        {
            let mut st = am.state.lock().unwrap();
            let id0 = st.accounts[0].id;
            st.accounts[0].status = AccountStatus::Throttled;
            st.accounts[0].rate_limited_until = None;
            assert!(st.is_usable_now_by_id(id0, now));
            assert_eq!(st.accounts[0].status, AccountStatus::Active);
            assert!(st.accounts[0].rate_limited_until.is_none());
        }
    }

    #[test]
    fn expired_capacity_cooldown_with_inflight_stays_usable_and_prunes_when_idle() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.accounts = vec![make_agy_account("agy-1", None, None)];
        let am = AccountManager::from_config(&cfg);
        let now = now_ms();
        let id = am.list_all_accounts()[0].id;

        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0]
                .capacity_cooldown
                .insert("gemini-2.5-pro".to_string(), now - 1_000);
            st.accounts[0].inflight = 1;

            // Usability reports true (no active cooldown), while routing serialization stays active.
            assert!(st.is_usable_view(&st.accounts[0], None, now));
            assert!(st.is_usable_now_by_id(id, now));
            assert!(!st.is_available_by_id(id, Some("gemini-2.5-pro"), now));
            assert_eq!(st.accounts[0].capacity_cooldown.len(), 1);
        }

        let st_busy = am.get_status(true);
        assert_eq!(st_busy["accounts"][0]["usable"], true);
        assert_eq!(st_busy["usableCount"], 1);

        // Once inflight drops to 0, expired cooldown entries are pruned.
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0].inflight = 0;
            assert!(st.is_usable_now_by_id(id, now));
            assert!(st.accounts[0].capacity_cooldown.is_empty());
        }

        // An active (future) cooldown still marks the account unusable.
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0]
                .capacity_cooldown
                .insert("gemini-2.5-pro".to_string(), now + 60_000);
            assert!(!st.is_usable_view(&st.accounts[0], None, now));
            assert!(!st.is_usable_now_by_id(id, now));
        }
        assert_eq!(am.get_status(true)["accounts"][0]["usable"], false);
    }

    // ── OAuth refresh hook, background sweep, and disk-credential adoption ──

    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Maps the posted `refresh_token` to an HTTP status and JSON body.
    type TokenHandler = Arc<dyn Fn(&str) -> (u16, String) + Send + Sync>;

    /// Read one HTTP/1.1 request and return its body (the token form).
    async fn read_request_body(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return String::new();
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
        let content_length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf[header_end..]).into_owned()
    }

    /// Loopback-only OAuth token endpoint. Returns its URL, a request counter, and the task to abort.
    async fn spawn_token_server(
        handler: TokenHandler,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let body = read_request_body(&mut sock).await;
                counter.fetch_add(1, Ordering::SeqCst);
                let rt = url::form_urlencoded::parse(body.as_bytes())
                    .find(|(k, _)| k == "refresh_token")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default();
                let (status, json) = handler(&rt);
                let resp = format!(
                    "HTTP/1.1 {status} Mock\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/oauth2/token"), hits, task)
    }

    fn make_grok_account(name: &str, at: &str, rt: &str, expires_at: i64) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            account_type: "oauth".to_string(),
            provider: Some("grok".to_string()),
            account_uuid: Some(format!("uuid-{name}")),
            access_token: Some(at.to_string()),
            refresh_token: Some(rt.to_string()),
            expires_at: Some(expires_at),
            ..Default::default()
        }
    }

    fn grok_manager(token_url: Option<&str>, accounts: Vec<AccountConfig>) -> AccountManager {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        cfg.grok_token_url = token_url.map(str::to_string);
        cfg.accounts = accounts;
        AccountManager::from_config(&cfg)
    }

    /// xAI-style rotating token endpoint: rt-1 -> at-2/rt-2 once; any reused refresh token is
    /// rejected with `invalid_grant`, like the real single-use rotation.
    fn rotating_handler() -> TokenHandler {
        let used = Arc::new(Mutex::new(HashSet::<String>::new()));
        Arc::new(move |rt: &str| {
            if !used.lock().unwrap().insert(rt.to_string()) || rt != "rt-1" {
                return (400, r#"{"error":"invalid_grant"}"#.to_string());
            }
            (
                200,
                r#"{"access_token":"at-2","refresh_token":"rt-2","expires_in":3600,"token_type":"Bearer"}"#
                    .to_string(),
            )
        })
    }

    #[tokio::test]
    async fn grok_refresh_rotation_fires_token_refresh_hook_once() {
        let (url, hits, server) = spawn_token_server(rotating_handler()).await;
        let am = grok_manager(
            Some(&url),
            vec![make_grok_account("grok-1", "at-1", "rt-1", now_ms() - 1000)],
        );
        let id = am.list_all_accounts()[0].id;
        let events = Arc::new(Mutex::new(Vec::<TokenRefreshEvent>::new()));
        let sink = events.clone();
        am.on_token_refresh(move |e| sink.lock().unwrap().push(e));

        let before = now_ms();
        let tokens = am.ensure_token_fresh(id, false).await.unwrap().unwrap();
        assert_eq!(tokens.access_token, "at-2");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt-2"));
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            let e = &ev[0];
            assert_eq!(e.account_id, id);
            assert_eq!(e.name, "grok-1");
            assert_eq!(e.account_uuid.as_deref(), Some("uuid-grok-1"));
            assert_eq!(e.previous_access_token, "at-1");
            assert_eq!(e.previous_refresh_token.as_deref(), Some("rt-1"));
            assert_eq!(e.new_tokens.access_token, "at-2");
            assert_eq!(e.new_tokens.refresh_token.as_deref(), Some("rt-2"));
            let exp = e.new_tokens.expires_at.unwrap();
            assert!(exp >= before + 3_590_000 && exp <= now_ms() + 3_600_000);
        }
        assert!(am.still_holds_tokens(id, "at-2", Some("rt-2")));

        // Now fresh: no second refresh, no second hook call.
        assert!(am.ensure_token_fresh(id, false).await.unwrap().is_none());
        assert_eq!(events.lock().unwrap().len(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // A second process still holding the consumed rt-1 gets invalid_grant: terminal, no hook.
        let other = grok_manager(
            Some(&url),
            vec![make_grok_account("grok-1", "at-1", "rt-1", now_ms() - 1000)],
        );
        let other_events = Arc::new(Mutex::new(0usize));
        let other_sink = other_events.clone();
        other.on_token_refresh(move |_| *other_sink.lock().unwrap() += 1);
        let other_id = other.list_all_accounts()[0].id;
        let err = other.ensure_token_fresh(other_id, false).await.unwrap_err();
        assert!(err.terminal_authentication);
        assert_eq!(*other_events.lock().unwrap(), 0);
        {
            let st = other.state.lock().unwrap();
            assert_eq!(st.accounts[0].status, AccountStatus::Error);
            assert_eq!(st.accounts[0].error_reason.as_deref(), Some("refresh-failed"));
        }
        // It recovers by adopting the credential the first process persisted.
        let disk = make_grok_account("grok-1", "at-2", "rt-2", tokens.expires_at.unwrap());
        assert!(other.adopt_disk_tokens(other_id, &disk));
        assert!(other.still_holds_tokens(other_id, "at-2", Some("rt-2")));
        assert_eq!(other.state.lock().unwrap().accounts[0].status, AccountStatus::Active);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn token_refresh_hook_keeps_unrotated_refresh_token() {
        let handler: TokenHandler = Arc::new(|_rt: &str| {
            (200, r#"{"access_token":"at-2","expires_in":3600}"#.to_string())
        });
        let (url, hits, server) = spawn_token_server(handler).await;
        let am = grok_manager(
            Some(&url),
            vec![make_grok_account("grok-1", "at-1", "rt-1", now_ms() - 1000)],
        );
        let id = am.list_all_accounts()[0].id;
        let events = Arc::new(Mutex::new(Vec::<TokenRefreshEvent>::new()));
        let sink = events.clone();
        am.on_token_refresh(move |e| sink.lock().unwrap().push(e));
        am.ensure_token_fresh(id, false).await.unwrap().unwrap();
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].new_tokens.access_token, "at-2");
        assert_eq!(ev[0].new_tokens.refresh_token.as_deref(), Some("rt-1"));
        assert!(am.still_holds_tokens(id, "at-2", Some("rt-1")));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    /// Issue #65: when `sync_accounts_from_disk` runs in the window after `ensure_token_fresh`
    /// unlocks `ManagerState` and before `on_token_refresh` reaches any persister — with unknown
    /// expiry (`None`) or an equal expiry (same-second JWT `exp`) — the live account must never
    /// roll back to the spent credential still on disk.
    #[tokio::test]
    async fn sync_accounts_from_disk_before_refresh_hook_never_rolls_back_rotated_token() {
        // 1. Unknown expiry (`expires_at: None`).
        let handler_none: TokenHandler = Arc::new(|rt: &str| {
            assert_eq!(rt, "rt-1");
            (
                200,
                r#"{"access_token":"at-2","refresh_token":"rt-2"}"#.to_string(),
            )
        });
        let (url, _hits, server) = spawn_token_server(handler_none).await;
        let mut disk_acct = make_grok_account("grok-1", "at-1", "rt-1", 0);
        disk_acct.expires_at = None;
        let mut disk_cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        disk_cfg.grok_token_url = Some(url);
        disk_cfg.accounts = vec![disk_acct];
        let am = AccountManager::from_config(&disk_cfg);
        let id = am.list_all_accounts()[0].id;

        // Inject `sync_accounts_from_disk` right inside `on_token_refresh` (after `drop(st)`,
        // before any external persister has observed the refresh).
        let am_hook = am.clone();
        let disk_hook = disk_cfg.clone();
        am.on_token_refresh(move |_| {
            am_hook.sync_accounts_from_disk(&disk_hook);
        });

        let rotated = am.ensure_token_fresh(id, true).await.unwrap().unwrap();
        assert_eq!(rotated.access_token, "at-2");
        assert_eq!(rotated.refresh_token.as_deref(), Some("rt-2"));
        assert!(
            am.still_holds_tokens(id, "at-2", Some("rt-2")),
            "unknown-expiry disk sync in the post-unlock window rolled back to spent at-1/rt-1"
        );
        server.abort();

        // 2. Equal expiry (same-second JWT `exp`: `disk_is_staler` returns false).
        use base64::Engine;
        const EXP_SECS: i64 = 2_000_000_000;
        let jwt = |n: u32| -> String {
            let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(format!(r#"{{"exp":{EXP_SECS},"n":{n}}}"#));
            format!("e30.{payload}.sig")
        };
        let jwt1 = jwt(1);
        let jwt2 = jwt(2);
        let jwt2_resp = jwt2.clone();
        let handler_same: TokenHandler = Arc::new(move |rt: &str| {
            assert_eq!(rt, "rt-1");
            (
                200,
                format!(r#"{{"access_token":"{jwt2_resp}","refresh_token":"rt-2"}}"#),
            )
        });
        let (url, _hits, server) = spawn_token_server(handler_same).await;
        let disk_acct = make_grok_account("grok-1", &jwt1, "rt-1", EXP_SECS * 1000);
        let mut disk_cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        disk_cfg.grok_token_url = Some(url);
        disk_cfg.accounts = vec![disk_acct];
        let am = AccountManager::from_config(&disk_cfg);
        let id = am.list_all_accounts()[0].id;

        let am_hook = am.clone();
        let disk_hook = disk_cfg.clone();
        am.on_token_refresh(move |_| {
            am_hook.sync_accounts_from_disk(&disk_hook);
        });

        am.ensure_token_fresh(id, true).await.unwrap().unwrap();
        assert!(
            am.still_holds_tokens(id, &jwt2, Some("rt-2")),
            "equal-expiry disk sync in the post-unlock window rolled back to spent jwt1/rt-1"
        );
        server.abort();
    }

    #[tokio::test]
    async fn refresh_lapsed_tokens_respects_backoff_and_single_flight() {
        let handler: TokenHandler =
            Arc::new(|_rt: &str| (500, r#"{"error":"server_error"}"#.to_string()));
        let (url, hits, server) = spawn_token_server(handler).await;
        let am = grok_manager(
            Some(&url),
            vec![
                make_grok_account("grok-1", "at-1", "rt-1", now_ms() - 1000),
                // Valid for an hour and healthy: never a sweep target.
                make_grok_account("grok-fresh", "at-f", "rt-f", now_ms() + 3_600_000),
            ],
        );

        assert_eq!(am.refresh_lapsed_tokens().await, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        {
            let st = am.state.lock().unwrap();
            assert!(st.accounts[0].refresh_retry_at.is_some_and(|t| t > now_ms()));
            // A 500 is not terminal: the account is parked by backoff, not errored.
            assert_eq!(st.accounts[0].status, AccountStatus::Active);
            assert!(st.accounts[1].refresh_retry_at.is_none());
        }

        // Inside the backoff window the failed account is skipped: no second token call.
        assert_eq!(am.refresh_lapsed_tokens().await, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Once the backoff lapses, an overlapping sweep is a no-op (single flight).
        am.state.lock().unwrap().accounts[0].refresh_retry_at = Some(now_ms() - 1);
        am.sweep_in_flight.store(true, Ordering::SeqCst);
        assert_eq!(am.refresh_lapsed_tokens().await, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        am.sweep_in_flight.store(false, Ordering::SeqCst);
        assert_eq!(am.refresh_lapsed_tokens().await, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        // The flag is released after every sweep.
        assert!(!am.sweep_in_flight.load(Ordering::SeqCst));
        server.abort();
    }

    /// A refresh token the endpoint called dead (`invalid_grant`) is never sent again until the
    /// account holds another one: not by a later sweep, nor by a poll that wants a fresh token.
    #[tokio::test]
    async fn a_refused_refresh_token_is_not_sent_again_until_it_changes() {
        let handler: TokenHandler = Arc::new(|rt: &str| {
            if rt == "rt-new" {
                return (200, r#"{"access_token":"at-3","refresh_token":"rt-3","expires_in":3600}"#.to_string());
            }
            (400, r#"{"error":"invalid_grant"}"#.to_string())
        });
        let (url, hits, server) = spawn_token_server(handler).await;
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        cfg.grok_token_url = Some(url);
        cfg.accounts = vec![make_grok_account("grok-1", "at-1", "rt-dead", now_ms() - 1000)];
        let am = AccountManager::from_config(&cfg);
        let id = ids_of(&am)[0];

        assert_eq!(am.refresh_lapsed_tokens().await, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // The backoff is over: a sweep, a quota poll and a forced refresh all know the answer.
        am.state.lock().unwrap().accounts[0].refresh_retry_at = Some(now_ms() - 1);
        assert_eq!(am.refresh_lapsed_tokens().await, 0, "a refused token is no sweep target");
        for force in [false, true] {
            assert!(am.ensure_token_fresh(id, force).await.unwrap_err().terminal_authentication);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the refused token was sent again");
        assert_eq!(am.state.lock().unwrap().accounts[0].error_reason.as_deref(), Some("refresh-failed"));

        // A new login lands on disk, its access token already lapsed: the refresh runs again.
        let mut disk = cfg.clone();
        disk.accounts[0].access_token = Some("at-2".to_string());
        disk.accounts[0].refresh_token = Some("rt-new".to_string());
        disk.accounts[0].expires_at = Some(now_ms() - 500);
        am.sync_accounts_from_disk(&disk);
        assert_eq!(am.refresh_lapsed_tokens().await, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(am.still_holds_tokens(id, "at-3", Some("rt-3")));
        assert_eq!(am.state.lock().unwrap().accounts[0].status, AccountStatus::Active);
        server.abort();
    }

    /// Claude accounts follow the other pools' rule: only a refusal of the login itself parks the
    /// account. A token endpoint that cannot be reached says nothing about it.
    #[tokio::test]
    async fn an_anthropic_refresh_that_cannot_reach_the_endpoint_never_parks_the_account() {
        let mut a = acct("anthropic", "a");
        a.refresh_token = Some("rt-a".to_string());
        a.expires_at = Some(now_ms() - 60_000);
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.anthropic_token_url = Some(format!("http://127.0.0.1:{}/token", teamproxy_testkit::closed_port()));
        cfg.accounts = vec![a];
        let am = AccountManager::from_config(&cfg);
        let id = ids_of(&am)[0];
        assert!(!am.ensure_token_fresh(id, false).await.unwrap_err().terminal_authentication);
        {
            let st = am.state.lock().unwrap();
            assert_eq!(st.accounts[0].status, AccountStatus::Active, "{:?}", st.accounts[0].error_reason);
        }

        // The endpoint answers again, and refuses the login: now it needs a new one.
        let handler: TokenHandler = Arc::new(|_| (400, r#"{"error":"invalid_grant"}"#.to_string()));
        let (url, hits, server) = spawn_token_server(handler).await;
        am.set_endpoints(RefreshEndpoints { anthropic_token_url: Some(url), ..Default::default() });
        assert!(am.ensure_token_fresh(id, false).await.unwrap_err().terminal_authentication);
        assert_eq!(am.state.lock().unwrap().accounts[0].error_reason.as_deref(), Some("refresh-failed"));
        assert!(am.ensure_token_fresh(id, false).await.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the refused token was sent again");
        server.abort();
    }

    #[test]
    fn adopt_disk_tokens_heals_newer_and_rejects_staler() {
        let now = now_ms();
        let am = grok_manager(
            None,
            vec![make_grok_account("grok-1", "at-1", "rt-1", now + 3_600_000)],
        );
        let id = am.list_all_accounts()[0].id;
        am.mark_authentication_error(id, "refresh-failed");
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0].error_from_refresh = true;
            st.accounts[0].refresh_retry_at = Some(now + 60_000);
            assert_eq!(st.accounts[0].status, AccountStatus::Error);
        }

        // Newer disk credential: taken, account healed, backoff cleared.
        let newer = make_grok_account("grok-1", "at-2", "rt-2", now + 7_200_000);
        assert!(am.adopt_disk_tokens(id, &newer));
        {
            let st = am.state.lock().unwrap();
            let a = &st.accounts[0];
            assert_eq!(a.credential, "at-2");
            assert_eq!(a.refresh_token.as_deref(), Some("rt-2"));
            assert_eq!(a.expires_at, Some(now + 7_200_000));
            assert_eq!(a.status, AccountStatus::Active);
            assert_eq!(a.error_reason, None);
            assert!(!a.error_from_refresh);
            assert_eq!(a.refresh_retry_at, None);
        }

        // Unchanged or staler disk credential: refused, live credential kept.
        assert!(!am.adopt_disk_tokens(id, &newer));
        let staler = make_grok_account("grok-1", "at-old", "rt-old", now + 1_800_000);
        assert!(!am.adopt_disk_tokens(id, &staler));
        assert!(am.still_holds_tokens(id, "at-2", Some("rt-2")));

        // subscription-ended stays an error even when a newer credential is taken.
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0].status = AccountStatus::Error;
            st.accounts[0].error_reason = Some("subscription-ended".to_string());
        }
        let newest = make_grok_account("grok-1", "at-3", "rt-3", now + 10_800_000);
        assert!(am.adopt_disk_tokens(id, &newest));
        {
            let st = am.state.lock().unwrap();
            assert_eq!(st.accounts[0].credential, "at-3");
            assert_eq!(st.accounts[0].status, AccountStatus::Error);
            assert_eq!(st.accounts[0].error_reason.as_deref(), Some("subscription-ended"));
        }

        // Unknown account id.
        assert!(!am.adopt_disk_tokens(id + 999, &newest));
    }

    #[test]
    fn adopt_disk_tokens_never_overwrites_valid_refresh_token_with_empty_string() {
        let now = now_ms();
        let am = grok_manager(
            None,
            vec![make_grok_account("grok-1", "at-1", "rt-valid", now + 3_600_000)],
        );
        let id = am.list_all_accounts()[0].id;

        // Same accessToken + empty refreshToken on disk: no real change, valid rt kept.
        let mut same_at_empty_rt = make_grok_account("grok-1", "at-1", "", now + 3_600_000);
        same_at_empty_rt.refresh_token = Some(String::new());
        assert!(!am.adopt_disk_tokens(id, &same_at_empty_rt));
        assert!(am.still_holds_tokens(id, "at-1", Some("rt-valid")));

        // Newer accessToken + empty refreshToken on disk: adopts accessToken, preserves valid rt.
        let mut newer_at_empty_rt = make_grok_account("grok-1", "at-2", "", now + 7_200_000);
        newer_at_empty_rt.refresh_token = Some(String::new());
        assert!(am.adopt_disk_tokens(id, &newer_at_empty_rt));
        assert!(am.still_holds_tokens(id, "at-2", Some("rt-valid")));
    }

    #[test]
    fn still_holds_tokens_matches_exact_live_pair() {
        let am = grok_manager(
            None,
            vec![make_grok_account("grok-1", "at-1", "rt-1", now_ms() + 3_600_000)],
        );
        let id = am.list_all_accounts()[0].id;
        assert!(am.still_holds_tokens(id, "at-1", Some("rt-1")));
        assert!(!am.still_holds_tokens(id, "at-2", Some("rt-1")));
        assert!(!am.still_holds_tokens(id, "at-1", Some("rt-2")));
        assert!(!am.still_holds_tokens(id, "at-1", None));
        assert!(!am.still_holds_tokens(id + 999, "at-1", Some("rt-1")));
    }

    #[test]
    fn update_grok_user_meta_fills_tier_email_team_and_unset_uuid_only() {
        let now = now_ms();
        let am = grok_manager(
            None,
            vec![
                make_grok_account("grok-1", "at-1", "rt-1", now + 3_600_000),
                make_grok_account("grok-2", "at-2", "rt-2", now + 3_600_000),
            ],
        );
        let ids: Vec<u64> = am.list_all_accounts().iter().map(|a| a.id).collect();
        am.state.lock().unwrap().accounts[0].account_uuid = None;
        let user = GrokUser {
            user_id: Some("user-1".to_string()),
            email: Some("g@example.com".to_string()),
            team_id: Some("team-1".to_string()),
            tier: Some("SuperGrok".to_string()),
            has_grok_code_access: Some(true),
        };
        am.update_grok_user_meta(ids[0], &user);
        am.update_grok_user_meta(ids[1], &user);
        {
            let st = am.state.lock().unwrap();
            for a in &st.accounts {
                assert_eq!(a.plan_type.as_deref(), Some("SuperGrok"));
                assert_eq!(a.email.as_deref(), Some("g@example.com"));
                assert_eq!(a.team_id.as_deref(), Some("team-1"));
            }
            assert_eq!(st.accounts[0].account_uuid.as_deref(), Some("user-1"));
            // An existing identity is never re-keyed by the user lookup.
            assert_eq!(st.accounts[1].account_uuid.as_deref(), Some("uuid-grok-2"));
        }

        // Blank or missing values keep what is stored.
        let blank = GrokUser {
            user_id: Some("user-other".to_string()),
            email: None,
            team_id: Some("  ".to_string()),
            tier: Some(" ".to_string()),
            has_grok_code_access: None,
        };
        am.update_grok_user_meta(ids[0], &blank);
        {
            let st = am.state.lock().unwrap();
            let a = &st.accounts[0];
            assert_eq!(a.plan_type.as_deref(), Some("SuperGrok"));
            assert_eq!(a.email.as_deref(), Some("g@example.com"));
            assert_eq!(a.team_id.as_deref(), Some("team-1"));
            assert_eq!(a.account_uuid.as_deref(), Some("user-1"));
        }
        // Unknown id is ignored.
        am.update_grok_user_meta(ids[1] + 999, &user);
    }

    // ---- audit regressions (account_manager) -------------------------------------------

    fn acct(provider: &str, name: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            account_type: "oauth".to_string(),
            provider: Some(provider.to_string()),
            account_uuid: Some(format!("uuid-{name}")),
            access_token: Some(format!("tok-{name}")),
            refresh_token: Some(format!("rt-{name}")),
            expires_at: Some(now_ms() + 3_600_000),
            ..Default::default()
        }
    }

    fn manager(pool: PoolKind, accounts: Vec<AccountConfig>) -> AccountManager {
        let mut cfg = TeamProxyConfig::create_default(pool);
        cfg.accounts = accounts;
        AccountManager::from_config(&cfg)
    }

    fn ids_of(am: &AccountManager) -> Vec<u64> {
        am.list_all_accounts().iter().map(|a| a.id).collect()
    }

    fn inflight_of(am: &AccountManager, id: u64) -> usize {
        am.state
            .lock()
            .unwrap()
            .account_by_id(id)
            .map(|a| a.inflight)
            .unwrap_or(0)
    }

    fn capture_meta(am: &AccountManager) -> Arc<Mutex<Vec<AccountMetaEvent>>> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        am.on_account_meta_change(move |e| sink.lock().unwrap().push(e));
        events
    }

    #[tokio::test]
    async fn dropped_acquire_waiter_never_leaks_a_slot() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.max_concurrent_per_account = Some(1);
        cfg.overflow_queue_max_depth = Some(1);
        cfg.accounts = vec![acct("anthropic", "a")];
        let am = AccountManager::from_config(&cfg);
        let held = am
            .acquire_account(None, 0, None, None, None)
            .await
            .expect("first slot");

        // A caller that gives up (client disconnect / request timeout) drops the acquire
        // future: its waiter leaves the queue at once, so the depth cap frees.
        never_finishes(
            "an acquire while the only slot is held",
            am.acquire_account(None, 60_000, None, None, None),
        )
        .await;
        assert_eq!(am.state.lock().unwrap().waiters.len(), 0);

        // A slot handed to a waiter whose future is dropped before it received it is returned.
        let mut fut = Box::pin(am.acquire_account(None, 60_000, None, None, None));
        never_finishes("an acquire while the only slot is held", &mut fut).await;
        assert_eq!(am.state.lock().unwrap().waiters.len(), 1);
        am.release_account(held.id); // drain_waiters sends the freed slot to the waiter
        assert_eq!(inflight_of(&am, held.id), 1);
        drop(fut);
        assert_eq!(inflight_of(&am, held.id), 0);
        assert_eq!(am.state.lock().unwrap().waiters.len(), 0);

        // The inner acquire timeout path also leaves nothing behind.
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert!(am
            .acquire_account(None, 20, None, None, None)
            .await
            .is_none());
        assert_eq!(am.state.lock().unwrap().waiters.len(), 0);
        am.release_account(held.id);
        assert_eq!(inflight_of(&am, held.id), 0);
        assert!(am.acquire_account(None, 0, None, None, None).await.is_some());
    }

    #[tokio::test]
    async fn acquire_depth_cap_ignores_dead_waiters() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.max_concurrent_per_account = Some(1);
        cfg.overflow_queue_max_depth = Some(1);
        cfg.accounts = vec![acct("anthropic", "a")];
        let am = AccountManager::from_config(&cfg);
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        // A dead waiter left in the queue (its receiver gone without the guard's cleanup).
        {
            let (tx, rx) = oneshot::channel();
            drop(rx);
            am.state.lock().unwrap().waiters.push_back(Waiter {
                exclude: HashSet::new(),
                affinity_key: None,
                model: None,
                preferred_uuid: None,
                measures_quota: true,
                path: None,
                tx,
            });
        }
        let mut fut = Box::pin(am.acquire_account(None, 60_000, None, None, None));
        never_finishes("an acquire while the only slot is held", &mut fut).await;
        assert_eq!(am.state.lock().unwrap().waiters.len(), 1, "live waiter queued");
        am.release_account(held.id);
        let got = fut.await.expect("queued waiter gets the slot");
        assert_eq!(got.id, held.id);
        am.release_account(got.id);
        assert_eq!(inflight_of(&am, held.id), 0);
    }

    #[tokio::test]
    async fn codex_removed_serving_account_keeps_pool_single_active_until_drained() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.accounts = vec![acct("codex", "a"), acct("codex", "b")];
        let am = AccountManager::from_config(&cfg);
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(held.name, "a");
        let mut disk = cfg.clone();
        disk.accounts.retain(|a| a.name == "b");
        am.sync_accounts_from_disk(&disk);
        // `a` is gone but its request still runs upstream: no second account serves meanwhile.
        assert!(am.acquire_account(None, 0, None, None, None).await.is_none());
        am.release_account(held.id);
        let next = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(next.name, "b");
        assert!(am.state.lock().unwrap().draining_serving.is_none());
    }

    #[test]
    fn accounts_removed_hook_sees_every_removal_path() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.accounts = vec![acct("codex", "a"), acct("codex", "b"), acct("codex", "c")];
        let am = AccountManager::from_config(&cfg);
        let ids = ids_of(&am);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        am.on_accounts_removed(move |removed| sink.lock().unwrap().push(removed.to_vec()));
        // Control API / CLI removal.
        assert!(am.remove_account_by_index(0));
        // Reload from disk dropping `b`; a reload removing nothing does not call the hook.
        let mut disk = cfg.clone();
        disk.accounts.retain(|a| a.name == "c");
        am.sync_accounts_from_disk(&disk);
        am.sync_accounts_from_disk(&disk);
        assert_eq!(*seen.lock().unwrap(), vec![vec![ids[0]], vec![ids[1]]]);
    }

    #[tokio::test]
    async fn affinity_is_bounded_and_cleaned() {
        let am = manager(
            PoolKind::Anthropic,
            vec![acct("anthropic", "a"), acct("anthropic", "b")],
        );
        // Measured accounts so affinity applies (no warmup round).
        for id in ids_of(&am) {
            am.state
                .lock()
                .unwrap()
                .account_by_id_mut(id)
                .unwrap()
                .quota
                .unified5h = Some(0.1);
        }
        let got = am
            .acquire_account(None, 0, Some("conn-1"), None, None)
            .await
            .unwrap();
        am.release_account(got.id);
        assert_eq!(am.state.lock().unwrap().affinity.get("conn-1"), Some(&got.id));
        am.forget_affinity("conn-1");
        assert!(am.state.lock().unwrap().affinity.is_empty());

        {
            let mut st = am.state.lock().unwrap();
            for i in 0..AFFINITY_MAX_ENTRIES + 50 {
                st.set_affinity(&format!("k{i}"), got.id);
            }
            assert!(st.affinity.len() <= AFFINITY_MAX_ENTRIES);
        }
        let pos = am.state.lock().unwrap().index_of_id(got.id).unwrap();
        am.remove_account_by_index(pos);
        assert!(am.state.lock().unwrap().affinity.is_empty());
    }

    #[test]
    fn removing_the_manual_pick_reprioritizes() {
        let mut a = acct("anthropic", "a");
        a.priority = Some(1);
        let mut b = acct("anthropic", "b");
        b.priority = Some(5);
        let mut c = acct("anthropic", "c");
        c.priority = Some(9);
        let am = manager(PoolKind::Anthropic, vec![a, b, c]);
        assert!(am.use_account("c").ok);
        assert_eq!(am.state.lock().unwrap().current_index, 2);
        assert!(am.remove_account_by_index(2));
        let st = am.state.lock().unwrap();
        assert!(st.manual_account_id.is_none());
        assert_eq!(st.accounts[st.current_index].name, "a");
    }

    type FormHandler = Arc<dyn Fn(&HashMap<String, String>) -> (u16, String) + Send + Sync>;

    /// Loopback token endpoint that sees the whole form (agy needs `client_secret`).
    async fn spawn_form_token_server(
        handler: FormHandler,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let body = read_request_body(&mut sock).await;
                counter.fetch_add(1, Ordering::SeqCst);
                let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
                    .into_owned()
                    .collect();
                let (status, json) = handler(&form);
                let resp = format!(
                    "HTTP/1.1 {status} Mock\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/token"), hits, task)
    }

    fn agy_client_handler() -> FormHandler {
        Arc::new(|form: &HashMap<String, String>| {
            if form.get("client_secret").map(String::as_str) == Some("good") {
                (
                    200,
                    r#"{"access_token":"at-new","expires_in":3600,"token_type":"Bearer"}"#.to_string(),
                )
            } else {
                (401, r#"{"error":"invalid_client"}"#.to_string())
            }
        })
    }

    fn agy_manager(url: &str, secret: &str) -> (AccountManager, TeamProxyConfig) {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.agy_token_url = Some(url.to_string());
        cfg.agy_oauth_client_id = Some("cid".to_string());
        cfg.agy_oauth_client_secret = Some(secret.to_string());
        let mut a = acct("agy", "a");
        a.expires_at = Some(now_ms() - 1_000);
        let mut b = acct("agy", "b");
        b.expires_at = Some(now_ms() - 1_000);
        cfg.accounts = vec![a, b];
        (AccountManager::from_config(&cfg), cfg)
    }

    #[tokio::test]
    async fn agy_invalid_client_recovers_once_across_accounts_and_retries() {
        let (url, hits, server) = spawn_form_token_server(agy_client_handler()).await;
        let (am, _cfg) = agy_manager(&url, "bad");
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        am.set_agy_oauth_recover(move |rejected| {
            seen.fetch_add(1, Ordering::SeqCst);
            assert_eq!(rejected.as_deref(), Some("bad"));
            let hits = hits.clone();
            async move {
                // Hold the recovery until both callers' refresh reached the token endpoint with
                // the bad secret, so the second one is rejected while (or after) this one recovers.
                wait_until("both refreshes reached the token server", || {
                    hits.load(Ordering::SeqCst) >= 2
                })
                .await;
                Ok(AgyOAuthClientPair {
                    client_id: "cid".to_string(),
                    client_secret: "good".to_string(),
                })
            }
        });
        let ids = ids_of(&am);
        let (r1, r2) = tokio::join!(
            am.ensure_token_fresh(ids[0], false),
            am.ensure_token_fresh(ids[1], false)
        );
        assert!(matches!(r1, Ok(Some(_))), "{r1:?}");
        assert!(matches!(r2, Ok(Some(_))), "{r2:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "recovery is single-flight");
        assert_eq!(
            am.agy_oauth_client(),
            (Some("cid".to_string()), Some("good".to_string()))
        );
        let st = am.state.lock().unwrap();
        assert!(st.accounts.iter().all(|a| a.credential == "at-new"));
        server.abort();
    }

    #[tokio::test]
    async fn agy_failed_recovery_pauses_then_disk_client_heals() {
        let (url, hits, server) = spawn_form_token_server(agy_client_handler()).await;
        let (am, cfg) = agy_manager(&url, "bad");
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        am.set_agy_oauth_recover(move |_rejected| {
            seen.fetch_add(1, Ordering::SeqCst);
            async move { Err(anyhow::anyhow!("no agy binary")) }
        });
        let id = ids_of(&am)[0];
        let err = am.ensure_token_fresh(id, false).await.unwrap_err();
        assert!(err.invalid_client);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        {
            // The token had lapsed: a refused client parks it as refresh-caused.
            let st = am.state.lock().unwrap();
            assert_eq!(st.accounts[0].status, AccountStatus::Error);
            assert_eq!(st.accounts[0].error_reason.as_deref(), Some("refresh-failed"));
        }
        // Inside the pause: no second recovery attempt.
        assert!(am.ensure_token_fresh(id, true).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A client written to disk (login, hand edit) is adopted and lifts the pause.
        let mut disk = cfg.clone();
        disk.agy_oauth_client_secret = Some("good".to_string());
        am.sync_accounts_from_disk(&disk);
        assert_eq!(am.agy_oauth_client().1.as_deref(), Some("good"));
        let before = hits.load(Ordering::SeqCst);
        assert!(matches!(am.ensure_token_fresh(id, true).await, Ok(Some(_))));
        assert_eq!(hits.load(Ordering::SeqCst), before + 1);
        let st = am.state.lock().unwrap();
        assert_eq!(st.accounts[0].status, AccountStatus::Active, "refresh success heals");
        server.abort();
    }

    #[tokio::test]
    async fn failed_refresh_keeps_park_reason_and_ignores_replaced_credential() {
        let slot: Arc<Mutex<Option<AccountManager>>> = Arc::new(Mutex::new(None));
        let swap = slot.clone();
        // Grok endpoint that, while the refresh is in flight, has another path install a newer
        // credential, then refuses the old refresh token.
        let handler: TokenHandler = Arc::new(move |rt: &str| {
            if rt == "rt-swapped" {
                if let Some(am) = swap.lock().unwrap().as_ref() {
                    let mut st = am.state.lock().unwrap();
                    st.accounts[0].credential = "at-disk".to_string();
                    st.accounts[0].refresh_token = Some("rt-disk".to_string());
                }
            }
            (400, r#"{"error":"invalid_grant"}"#.to_string())
        });
        let (url, _hits, server) = spawn_token_server(handler).await;
        let am = grok_manager(
            Some(&url),
            vec![make_grok_account("g", "at-old", "rt-swapped", now_ms() - 1_000)],
        );
        *slot.lock().unwrap() = Some(am.clone());
        let id = ids_of(&am)[0];
        assert!(am.ensure_token_fresh(id, false).await.is_err());
        {
            let st = am.state.lock().unwrap();
            assert_eq!(st.accounts[0].status, AccountStatus::Active, "stale failure ignored");
            assert_eq!(st.accounts[0].credential, "at-disk");
            assert!(st.accounts[0].refresh_retry_at.is_none());
        }

        // An account already parked by the request path keeps its cause.
        let am2 = grok_manager(
            Some(&url),
            vec![make_grok_account("h", "at-h", "rt-h", now_ms() - 1_000)],
        );
        let id2 = ids_of(&am2)[0];
        am2.mark_authentication_error(id2, "auth-revoked");
        assert!(am2.ensure_token_fresh(id2, false).await.is_err());
        let st = am2.state.lock().unwrap();
        assert_eq!(st.accounts[0].status, AccountStatus::Error);
        assert_eq!(st.accounts[0].error_reason.as_deref(), Some("auth-revoked"));
        drop(st);
        server.abort();
    }

    #[test]
    fn codex_cancellation_transitions_are_persisted_and_success_revives() {
        let mut a = acct("codex", "a");
        a.subscription_cancellation = Some(SubscriptionCancellation {
            status: "scheduled".to_string(),
            recorded_at: "2026-01-01T00:00:00.000Z".to_string(),
            ends_at: Some("2026-02-01T00:00:00.000Z".to_string()),
            ended_at: None,
            evidence: None,
        });
        let am = manager(PoolKind::Codex, vec![a, acct("codex", "b")]);
        let events = capture_meta(&am);
        let id = ids_of(&am)[0];
        am.mark_authentication_error(id, "auth-revoked");
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].name, "a");
            assert!(matches!(
                &ev[0].change,
                AccountMetaChange::SubscriptionCancellation(Some(c)) if c.status == "ended"
            ));
        }
        assert_eq!(
            am.state.lock().unwrap().accounts[0].error_reason.as_deref(),
            Some("subscription-ended")
        );

        am.mark_account_success(id);
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 2);
        assert!(matches!(
            &ev[1].change,
            AccountMetaChange::SubscriptionCancellation(Some(c)) if c.status == "scheduled"
        ));
        let st = am.state.lock().unwrap();
        assert_eq!(st.accounts[0].status, AccountStatus::Active);
        assert!(st.accounts[0].error_reason.is_none());
    }

    #[test]
    fn subscription_disabled_flag_parks_heals_and_notifies_once() {
        let am = manager(PoolKind::Anthropic, vec![acct("anthropic", "a")]);
        let events = capture_meta(&am);
        let id = ids_of(&am)[0];
        assert!(am.set_subscription_disabled(id, true));
        assert!(!am.set_subscription_disabled(id, true));
        assert_eq!(
            am.state.lock().unwrap().accounts[0].error_reason.as_deref(),
            Some("subscription-disabled")
        );
        assert!(am.set_subscription_disabled(id, false));
        assert_eq!(am.state.lock().unwrap().accounts[0].status, AccountStatus::Active);
        let ev = events.lock().unwrap();
        assert_eq!(
            ev.iter().map(|e| e.change.clone()).collect::<Vec<_>>(),
            vec![
                AccountMetaChange::SubscriptionDisabled(true),
                AccountMetaChange::SubscriptionDisabled(false)
            ]
        );
    }

    fn headers(pairs: &[(&str, String)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.append(
                http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        map
    }

    #[test]
    fn model_weekly_holds_on_the_previous_reset_pair_and_is_bounded() {
        let am = manager(PoolKind::Anthropic, vec![acct("anthropic", "a")]);
        let id = ids_of(&am)[0];
        let r1 = (now_ms() + 5 * 86_400_000) / 1000;
        let r_later = r1 + 60;
        let r_earlier = r1 - 86_400;
        let mw = |am: &AccountManager| {
            am.state.lock().unwrap().accounts[0]
                .quota
                .model_weekly
                .get("7d_oi")
                .cloned()
                .unwrap()
        };
        am.update_quota(
            id,
            &headers(&[
                ("anthropic-ratelimit-unified-7d_oi-utilization", "0.995".into()),
                ("anthropic-ratelimit-unified-7d_oi-reset", r1.to_string()),
            ]),
            Some(200),
        );
        assert_eq!(mw(&am).utilization, Some(0.995));
        // Same window, reset slid later: an in-band dip is held.
        am.update_quota(
            id,
            &headers(&[
                ("anthropic-ratelimit-unified-7d_oi-reset", r_later.to_string()),
                ("anthropic-ratelimit-unified-7d_oi-utilization", "0.985".into()),
            ]),
            Some(200),
        );
        assert_eq!(mw(&am).utilization, Some(0.995));
        // Reset moved earlier: a new window, the reading is taken whatever the header order.
        am.update_quota(
            id,
            &headers(&[
                ("anthropic-ratelimit-unified-7d_oi-utilization", "0.985".into()),
                ("anthropic-ratelimit-unified-7d_oi-reset", r_earlier.to_string()),
            ]),
            Some(200),
        );
        assert_eq!(mw(&am).utilization, Some(0.985));
        assert_eq!(mw(&am).reset, Some(r_earlier * 1000));

        // Bounded label set; malformed labels ignored.
        for i in 0..(MODEL_WEEKLY_MAX_ENTRIES + 10) {
            am.update_quota(
                id,
                &headers(&[(
                    &format!("anthropic-ratelimit-unified-7d_m{i}-utilization"),
                    "0.1".into(),
                )]),
                Some(200),
            );
        }
        am.update_quota(
            id,
            &headers(&[("anthropic-ratelimit-unified-7d_-utilization", "0.1".into())]),
            Some(200),
        );
        let st = am.state.lock().unwrap();
        let map = &st.accounts[0].quota.model_weekly;
        assert!(map.len() <= MODEL_WEEKLY_MAX_ENTRIES);
        assert!(!map.contains_key("7d_"));
    }

    #[test]
    fn grok_meter_merge_keeps_the_meter_a_response_omitted() {
        let am = manager(PoolKind::Grok, vec![acct("grok", "g")]);
        let id = ids_of(&am)[0];
        am.update_quota(
            id,
            &headers(&[
                ("x-ratelimit-limit-requests", "100".into()),
                ("x-ratelimit-remaining-requests", "20".into()),
            ]),
            Some(200),
        );
        am.update_quota(
            id,
            &headers(&[
                ("x-ratelimit-limit-tokens", "1000".into()),
                ("x-ratelimit-remaining-tokens", "900".into()),
            ]),
            Some(200),
        );
        let st = am.state.lock().unwrap();
        let rl = st.accounts[0].quota.grok_rate_limit.clone().unwrap();
        assert_eq!(rl.requests_limit, Some(100));
        assert_eq!(rl.requests_remaining, Some(20));
        assert_eq!(rl.tokens_limit, Some(1000));
        let u = rl.utilization.unwrap();
        assert!((u - 0.8).abs() < 1e-9, "fuller meter wins: {u}");
        assert_eq!(st.accounts[0].quota.unified5h, Some(u));
    }

    #[test]
    fn soonest_recovery_waits_for_every_block_on_an_account() {
        let am = manager(
            PoolKind::Anthropic,
            vec![acct("anthropic", "a"), acct("anthropic", "b")],
        );
        let now = now_ms();
        {
            let mut st = am.state.lock().unwrap();
            let a = &mut st.accounts[0];
            a.quota.unified5h = Some(1.0);
            a.quota.unified5h_reset = Some(now + 3_600_000);
            a.quota.unified7d = Some(1.0);
            a.quota.unified7d_reset = Some(now + 5 * 3_600_000);
            let b = &mut st.accounts[1];
            b.status = AccountStatus::Throttled;
            b.rate_limited_until = Some(now + 2 * 3_600_000);
            b.capacity_cooldown.insert("m".to_string(), now + 60_000);
        }
        let (ms, _) = am.soonest_recovery_ms(None).unwrap();
        assert!(
            (2 * 3_600_000 - 5_000..=2 * 3_600_000).contains(&ms),
            "a frees in 5h, b in 2h: {ms}"
        );
    }

    #[test]
    fn sync_from_disk_keeps_references_and_mirrors_disk_fields() {
        let mut c = acct("anthropic", "c");
        c.max_concurrent = Some(2);
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.accounts = vec![acct("anthropic", "a"), acct("anthropic", "b"), c];
        let am = AccountManager::from_config(&cfg);
        am.state.lock().unwrap().current_index = 2;

        let mut disk = cfg.clone();
        disk.accounts.remove(0);
        disk.accounts[1].max_concurrent = None;
        am.sync_accounts_from_disk(&disk);
        {
            let st = am.state.lock().unwrap();
            assert_eq!(st.accounts[st.current_index].name, "c", "current follows the re-index");
            assert_eq!(st.accounts[1].max_concurrent, st.max_concurrent_default);
        }

        // A lapsed subscription on disk is not healed by a newer credential in the same file.
        let mut disk2 = disk.clone();
        disk2.accounts[0].subscription_disabled = Some(true);
        disk2.accounts[0].access_token = Some("tok-b-new".to_string());
        disk2.accounts[0].expires_at = Some(now_ms() + 7_200_000);
        am.sync_accounts_from_disk(&disk2);
        {
            let st = am.state.lock().unwrap();
            assert_eq!(st.accounts[0].credential, "tok-b-new");
            assert_eq!(st.accounts[0].status, AccountStatus::Error);
            assert_eq!(st.accounts[0].error_reason.as_deref(), Some("subscription-disabled"));
        }
    }

    #[test]
    fn sync_from_disk_new_api_key_clears_auth_doubt_and_gateway_fields() {
        let mut k = acct("gateway", "k");
        k.account_type = "apikey".to_string();
        k.access_token = None;
        k.api_key = Some("key-1".to_string());
        k.base_url = Some("https://example.invalid/api/v1".to_string());
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Gateway);
        cfg.accounts = vec![k];
        let am = AccountManager::from_config(&cfg);
        let id = ids_of(&am)[0];
        am.mark_authentication_error(id, "auth-revoked");
        am.state.lock().unwrap().accounts[0].auth_suspect_at = Some(now_ms());
        let mut disk = cfg.clone();
        disk.accounts[0].api_key = Some("key-2".to_string());
        disk.accounts[0].base_url = None;
        am.sync_accounts_from_disk(&disk);
        let st = am.state.lock().unwrap();
        let a = &st.accounts[0];
        assert_eq!(a.credential, "key-2");
        assert_eq!(a.status, AccountStatus::Active);
        assert!(a.auth_suspect_at.is_none());
        assert!(a.base_url.is_none(), "gateway routing follows the disk");
    }

    /// The pool-wide limits of a reloaded config apply like the per-account ones do.
    #[test]
    fn sync_from_disk_applies_the_pool_wide_limits() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.accounts = vec![acct("anthropic", "a")];
        let am = AccountManager::from_config(&cfg);
        let id = ids_of(&am)[0];
        am.state.lock().unwrap().accounts[0].quota.unified5h = Some(0.6);
        assert!(!am.is_near_quota(id));

        let mut disk = cfg.clone();
        disk.switch_threshold = Some(0.5);
        disk.max_concurrent_per_account = Some(1);
        disk.reeval_interval_ms = Some(1_234);
        disk.overflow_queue_max_depth = Some(7);
        disk.quota_max_age_ms = Some(60_000);
        am.sync_accounts_from_disk(&disk);
        assert!(am.is_near_quota(id), "the new switchThreshold is live");
        let st = am.state.lock().unwrap();
        assert_eq!(st.switch_threshold, 0.5);
        assert_eq!(st.accounts[0].max_concurrent, 1);
        assert_eq!(st.reeval_interval_ms, 1_234);
        assert_eq!(st.max_queue_depth, 7);
        assert_eq!(st.quota_stale_ms, quota_stale_after_ms(Some(60_000)));
    }

    /// An account whose login on disk changed kind (API key ↔ OAuth) is served as the new kind.
    #[test]
    fn sync_from_disk_follows_the_account_type() {
        let mut key = acct("anthropic", "work");
        key.account_type = "apikey".to_string();
        key.access_token = None;
        key.api_key = Some("key-1".to_string());
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.accounts = vec![key];
        let am = AccountManager::from_config(&cfg);
        let mut oauth = cfg.clone();
        oauth.accounts[0].account_type = "oauth".to_string();
        oauth.accounts[0].api_key = None;
        oauth.accounts[0].access_token = Some("oauth-at".to_string());
        oauth.accounts[0].refresh_token = Some("oauth-rt".to_string());
        oauth.accounts[0].expires_at = Some(now_ms() + 3_600_000);

        am.sync_accounts_from_disk(&oauth);
        let live = am.list_all_accounts().remove(0);
        assert_eq!((live.account_type.as_str(), live.credential.as_str()), ("oauth", "oauth-at"));
        assert_eq!(live.refresh_token.as_deref(), Some("oauth-rt"));

        // Back to a key: nothing of the OAuth login is left to refresh or expire.
        am.sync_accounts_from_disk(&cfg);
        let live = am.list_all_accounts().remove(0);
        assert_eq!((live.account_type.as_str(), live.credential.as_str()), ("apikey", "key-1"));
        assert_eq!((live.refresh_token, live.expires_at), (None, None));

        // A disk entry without a credential of its kind changes nothing.
        let mut blank = oauth.clone();
        blank.accounts[0].access_token = None;
        am.sync_accounts_from_disk(&blank);
        assert_eq!(am.list_all_accounts()[0].account_type, "apikey");
    }

    #[test]
    fn sync_from_disk_adopts_changed_oauth_clients() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        cfg.accounts = vec![acct("grok", "g")];
        cfg.grok_oauth_client_id = Some("old-client".to_string());
        let am = AccountManager::from_config(&cfg);
        let mut disk = cfg.clone();
        disk.grok_oauth_client_id = Some("new-client".to_string());
        am.sync_accounts_from_disk(&disk);
        assert_eq!(
            am.state.lock().unwrap().endpoints.grok_client_id.as_deref(),
            Some("new-client")
        );
        // A blank value on disk never wipes a working client.
        disk.grok_oauth_client_id = Some("  ".to_string());
        am.sync_accounts_from_disk(&disk);
        assert_eq!(
            am.state.lock().unwrap().endpoints.grok_client_id.as_deref(),
            Some("new-client")
        );
    }

    #[test]
    fn quota_snapshot_tolerates_nulls_and_missing_sections() {
        let snap: QuotaSnapshot = serde_json::from_value(json!({
            "currentAccount": null,
            "manualAccount": null,
            "accounts": [{
                "name": "a",
                "accountUuid": null,
                "quota": {
                    "modelWeekly": null,
                    "codexResetCreditsConsumed": null,
                    "agyGroups": { "gemini": null },
                    "grokRateLimit": "garbage"
                },
                "usage": { "totalRequests": null }
            }]
        }))
        .unwrap();
        assert_eq!(snap.accounts.len(), 1);
        assert!(snap.accounts[0].quota.model_weekly.is_empty());
        assert_eq!(snap.accounts[0].quota.codex_reset_credits_consumed, 0);
        assert!(snap.accounts[0].quota.grok_rate_limit.is_none());
        assert_eq!(snap.accounts[0].usage.total_requests, 0);
        let empty: QuotaSnapshot = serde_json::from_value(json!({ "accounts": null })).unwrap();
        assert!(empty.accounts.is_empty());
        let bare: QuotaSnapshot = serde_json::from_str("{}").unwrap();
        assert!(bare.accounts.is_empty());
    }

    #[test]
    fn gateway_credit_without_limit_clears_utilization_and_counts_as_measured() {
        let am = manager(PoolKind::Gateway, vec![acct("gateway", "g")]);
        let id = ids_of(&am)[0];
        {
            let mut st = am.state.lock().unwrap();
            assert!(!st.is_warmup_target(id, None, now_ms()), "gateway is never warmed up");
        }
        am.update_gateway_credit(
            id,
            GatewayCreditInfo {
                utilization: Some(0.995),
                ..Default::default()
            },
        );
        assert_eq!(am.state.lock().unwrap().accounts[0].quota.unified7d, Some(0.995));
        am.update_gateway_credit(id, GatewayCreditInfo::default());
        assert_eq!(am.state.lock().unwrap().accounts[0].quota.unified7d, None);
        assert!(am.is_measured_for_test(id));
    }

    impl AccountManager {
        fn is_measured_for_test(&self, id: u64) -> bool {
            let st = self.state.lock().unwrap();
            st.account_by_id(id).is_some_and(|a| st.is_measured(a))
        }
    }

    #[test]
    fn real_agy_exhaustion_outlasting_a_near_hold_becomes_a_hard_block() {
        let am = manager(PoolKind::Agy, vec![make_agy_account("x", None, None)]);
        let id = ids_of(&am)[0];
        let now = now_ms();
        let near = |am: &AccountManager, until: i64| {
            let mut st = am.state.lock().unwrap();
            let g = st.accounts[0].quota.agy_groups.get_or_insert_with(AgyGroups::default);
            g.gemini.blocked_until = Some(until);
            g.gemini.blocked_reason = Some("near".to_string());
        };
        let gemini = |am: &AccountManager| {
            am.state.lock().unwrap().accounts[0]
                .quota
                .agy_groups
                .clone()
                .unwrap()
                .gemini
        };
        // Retry delay inside the near hold (near-limit capacity path): the near hold governs.
        near(&am, now + 3_600_000);
        am.block_agy_group(id, "gemini", 5_000);
        assert_eq!(gemini(&am).blocked_reason.as_deref(), Some("near"));
        // A real exhaustion that outlasts it is a hard block.
        am.block_agy_group(id, "gemini", 2 * 3_600_000);
        let g = gemini(&am);
        assert!(g.blocked_reason.is_none());
        assert!(g.blocked_until.unwrap() >= now + 2 * 3_600_000);
    }

    fn reset_cfg() -> CodexResetCreditsConfig {
        CodexResetCreditsConfig {
            enabled: true,
            policy: "fleet".to_string(),
            cooldown_ms: 0,
            reserve: 0,
            timeout_ms: 1_000,
        }
    }

    fn reset_outcome(code: &str) -> ResetCreditOutcome {
        ResetCreditOutcome {
            ok: code == "reset",
            code: code.to_string(),
            windows_reset: Some(2),
            status: Some(200),
            redeem_request_id: "test".to_string(),
            error: None,
        }
    }

    #[tokio::test]
    async fn reset_credit_redemption_is_single_flight_and_includes_rejected() {
        let am = manager(PoolKind::Codex, vec![acct("codex", "a")]);
        let id = ids_of(&am)[0];
        {
            let mut st = am.state.lock().unwrap();
            let q = &mut st.accounts[0].quota;
            q.codex_reset_credits = Some(3);
            q.unified_status = Some("rejected".to_string());
        }
        let cfg = reset_cfg();
        assert_eq!(am.rank_codex_reset_credit_candidates(&cfg, None).len(), 1);
        let consumed = Arc::new(AtomicUsize::new(0));
        let ledger = Arc::new(AtomicUsize::new(0));
        let redeem = || {
            let consumed = consumed.clone();
            let ledger = ledger.clone();
            let am = am.clone();
            let cfg = cfg.clone();
            async move {
                am.redeem_codex_reset_credit(
                    id,
                    Some(ResetCreditEligibility {
                        cfg: &cfg,
                        model: None,
                    }),
                    move |acct| {
                        let consumed = consumed.clone();
                        async move {
                            assert_eq!(acct.credential, "tok-a");
                            consumed.fetch_add(1, Ordering::SeqCst);
                            // Yield mid-consume: `join!` polls the other caller now, and it
                            // joins this flight instead of starting its own.
                            tokio::task::yield_now().await;
                            reset_outcome("reset")
                        }
                    },
                    move || {
                        ledger.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .await
            }
        };
        let (r1, r2) = tokio::join!(redeem(), redeem());
        let (r1, r2) = (r1.unwrap(), r2.unwrap());
        assert_eq!(consumed.load(Ordering::SeqCst), 1, "one consume POST");
        assert!(r1.reset && r2.reset);
        assert_ne!(r1.joined, r2.joined, "the second caller shares the first redemption");
        assert_eq!(ledger.load(Ordering::SeqCst), 2, "pending + outcome persisted once");
        {
            let st = am.state.lock().unwrap();
            assert_eq!(st.accounts[0].quota.codex_reset_credits, Some(2));
            assert_eq!(
                st.accounts[0].quota.codex_reset_credit_last_outcome.as_deref(),
                Some("reset")
            );
        }
        // No longer exhausted: an automatic redemption is not attempted.
        let again = am
            .redeem_codex_reset_credit(
                id,
                Some(ResetCreditEligibility {
                    cfg: &cfg,
                    model: None,
                }),
                |_| async { panic!("must not consume") },
                || {},
            )
            .await;
        assert!(again.is_none());
    }

    #[tokio::test]
    async fn candidate_queries_split_usable_capped_and_dead_end() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.max_concurrent_per_account = Some(1);
        cfg.accounts = vec![acct("anthropic", "a"), acct("anthropic", "b")];
        let am = AccountManager::from_config(&cfg);
        let ids = ids_of(&am);
        let only_a: HashSet<u64> = [ids[1]].into_iter().collect();
        assert!(am.any_usable(Some(&only_a), None, None));
        let held = am.acquire_account(Some(&only_a), 0, None, None, None).await.unwrap();
        assert_eq!(held.id, ids[0]);
        assert!(!am.any_usable(Some(&only_a), None, None));
        assert!(am.any_capped(Some(&only_a), None));
        assert!(am.has_candidate(Some(&only_a), None), "a capped account is still a candidate");
        am.mark_model_unsupported(ids[0], "m", 60_000);
        assert!(am.is_model_unsupported(ids[0], "m"));
        assert!(!am.has_candidate(Some(&only_a), Some("m")), "dead end for that model");
        am.release_account(held.id);
    }

    #[test]
    fn warmup_quota_helpers_read_and_clear_without_side_effects() {
        let am = manager(PoolKind::Anthropic, vec![acct("anthropic", "a")]);
        let id = ids_of(&am)[0];
        {
            let mut st = am.state.lock().unwrap();
            let q = &mut st.accounts[0].quota;
            q.unified_status = Some("rejected".to_string());
            q.unified5h = Some(0.2);
            q.codex_reset_credit_reset_at = Some(123);
        }
        assert!(!am.is_near_quota(id), "rejected alone is not near-quota");
        assert!(am.is_exhausted(id));
        am.clear_unified_status(id);
        assert!(am.account_quota(id).unwrap().unified_status.is_none());
        assert_eq!(am.codex_reset_credit_reset_at(id), Some(123));
        assert!(am.account_quota(id + 99).is_none());
    }

    #[test]
    fn codex_usage_watchdog_consumes_streak_and_never_overrides_parks() {
        let am = manager(PoolKind::Codex, vec![acct("codex", "a"), acct("codex", "b")]);
        let id = ids_of(&am)[0];
        assert!(!am.record_codex_usage_auth_failure(id, 2, 0));
        assert!(am.record_codex_usage_auth_failure(id, 2, 0));
        // Consumed: the next escalation needs a fresh streak.
        assert!(!am.record_codex_usage_auth_failure(id, 2, 0));
        assert_eq!(am.state.lock().unwrap().accounts[0].usage_auth_streak, 1);

        // A request-path park while the confirmation ran is never re-marked or re-tagged.
        am.mark_authentication_error(id, "auth-revoked");
        assert!(!am.record_codex_usage_auth_failure(id, 1, 0), "parked: not counted");
        assert!(am.claim_refresh_park_for_usage_poll(id));
        assert!(!am.park_from_codex_usage_watchdog(id, "usage-auth"));
        {
            let st = am.state.lock().unwrap();
            assert_eq!(st.accounts[0].error_reason.as_deref(), Some("auth-revoked"));
            assert!(!st.accounts[0].error_from_usage_poll);
        }
        // A refresh-caused park is claimed by the escalation (poll success can heal it).
        am.mark_authentication_error(id, "refresh-failed");
        assert!(am.claim_refresh_park_for_usage_poll(id));
        assert!(am.state.lock().unwrap().accounts[0].error_from_usage_poll);
        am.mark_account_success(id);
        assert_eq!(am.state.lock().unwrap().accounts[0].status, AccountStatus::Active);
        // A live account is parked by the confirmation (b is still available).
        assert!(!am.claim_refresh_park_for_usage_poll(id));
        assert!(am.park_from_codex_usage_watchdog(id, "usage-auth"));
    }

    #[test]
    fn async_entry_points_stay_send_for_tokio_spawn() {
        fn assert_send<T: Send>(_: &T) {}
        let am = manager(PoolKind::Codex, vec![acct("codex", "a")]);
        let cfg = reset_cfg();
        let acquire = am.acquire_account(None, 0, None, None, None);
        assert_send(&acquire);
        let refresh = am.ensure_token_fresh(1, false);
        assert_send(&refresh);
        let redeem = am.redeem_codex_reset_credit(
            1,
            Some(ResetCreditEligibility {
                cfg: &cfg,
                model: None,
            }),
            |_| async { reset_outcome("reset") },
            || {},
        );
        assert_send(&redeem);
    }

    #[tokio::test]
    async fn reset_credit_operator_path_refuses_an_unusable_credential() {
        let am = manager(PoolKind::Codex, vec![acct("codex", "a"), acct("codex", "b")]);
        let id = ids_of(&am)[0];
        am.mark_authentication_error(id, "auth-revoked");
        let r = am
            .redeem_codex_reset_credit(id, None, |_| async { panic!("must not consume") }, || {})
            .await
            .unwrap();
        assert!(!r.reset);
        assert_eq!(r.outcome.code, "token_refresh_failed");
        assert_eq!(r.kind, ResetCreditOutcomeKind::NoSpend);
        assert_eq!(
            am.state.lock().unwrap().accounts[0]
                .quota
                .codex_reset_credit_last_outcome
                .as_deref(),
            Some("token_refresh_failed")
        );
    }

    // ---- 2nd-pass audit regressions (hardening lane, items 11, 12, 14, 16) ------------------

    #[tokio::test]
    async fn concurrent_401s_rotate_the_refresh_token_once() {
        // Rotating endpoint. On this single-threaded runtime the first caller holds the account's
        // refresh lock across its network round trip, so the other callers pile up on it.
        let used = Arc::new(Mutex::new(HashSet::<String>::new()));
        let handler: TokenHandler = Arc::new(move |rt: &str| {
            if !used.lock().unwrap().insert(rt.to_string()) || rt != "rt-1" {
                return (400, r#"{"error":"invalid_grant"}"#.to_string());
            }
            (
                200,
                r#"{"access_token":"at-2","refresh_token":"rt-2","expires_in":3600}"#.to_string(),
            )
        });
        let (url, hits, server) = spawn_token_server(handler).await;
        let am = grok_manager(
            Some(&url),
            vec![make_grok_account("grok-1", "at-1", "rt-1", now_ms() + 3_600_000)],
        );
        let id = ids_of(&am)[0];
        let events = Arc::new(AtomicUsize::new(0));
        let sink = events.clone();
        am.on_token_refresh(move |_| {
            sink.fetch_add(1, Ordering::SeqCst);
        });

        // N requests that all went out with at-1 and all got a 401 back.
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let am = am.clone();
                tokio::spawn(async move { am.ensure_token_fresh_if_matching(id, "at-1").await })
            })
            .collect();
        for t in tasks {
            let got = t.await.unwrap().expect("no caller sees a reused-token failure");
            assert_eq!(got.expect("tokens").access_token, "at-2");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one network refresh for N 401s");
        assert_eq!(events.load(Ordering::SeqCst), 1, "one persist event");
        assert!(am.still_holds_tokens(id, "at-2", Some("rt-2")));
        assert_eq!(
            am.state.lock().unwrap().accounts[0].status,
            AccountStatus::Active,
            "a reused refresh token never parked the account"
        );

        // A late 401 for the old token is answered from memory; a 401 for the current one
        // forces a refresh as `ensure_token_fresh(id, true)` does (rt-2 is refused here).
        let late = am.ensure_token_fresh_if_matching(id, "at-1").await.unwrap();
        assert_eq!(late.unwrap().refresh_token.as_deref(), Some("rt-2"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(am.ensure_token_fresh_if_matching(id, "at-2").await.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
    }

    /// A refresh or redemption that panics ends for good: its caller sees the panic, and neither
    /// the account's lock nor the count a shutdown waits on outlives it.
    #[tokio::test]
    async fn a_panicking_refresh_or_redemption_never_locks_the_account() {
        let handler: TokenHandler = Arc::new(|rt: &str| {
            let n: u32 = rt.trim_start_matches("rt-").parse().unwrap();
            (200, format!(r#"{{"access_token":"at-{0}","refresh_token":"rt-{0}","expires_in":3600}}"#, n + 1))
        });
        let (url, _hits, server) = spawn_token_server(handler).await;
        let am = grok_manager(
            Some(&url),
            vec![make_grok_account("grok-1", "at-1", "rt-1", now_ms() + 3_600_000)],
        );
        let id = ids_of(&am)[0];
        am.on_token_refresh(|_| panic!("persister bug"));
        let panicked = tokio::spawn({
            let am = am.clone();
            async move { am.ensure_token_fresh(id, true).await }
        });
        assert!(within("the panicking refresh", panicked).await.unwrap_err().is_panic());
        assert_eq!(am.running_work(), 0);
        am.on_token_refresh(|_| {});
        let next = within("the refresh after a panic", am.ensure_token_fresh(id, true)).await;
        assert_eq!(next.unwrap().unwrap().refresh_token.as_deref(), Some("rt-3"));
        server.abort();

        let am = manager(PoolKind::Codex, vec![acct("codex", "a")]);
        let id = ids_of(&am)[0];
        let panicked = tokio::spawn({
            let am = am.clone();
            async move { am.redeem_codex_reset_credit(id, None, |_| async { panic!("client bug") }, || {}).await }
        });
        assert!(within("the panicking redemption", panicked).await.unwrap_err().is_panic());
        assert_eq!(am.running_work(), 0);
        let next = within(
            "the redemption after a panic",
            am.redeem_codex_reset_credit(id, None, |_| async { reset_outcome("reset") }, || {}),
        )
        .await;
        assert!(next.is_some_and(|r| r.reset && !r.joined));
    }

    #[test]
    fn update_quota_observed_folds_quota_without_counting_a_request() {
        let am = manager(PoolKind::Anthropic, vec![acct("anthropic", "a")]);
        let id = ids_of(&am)[0];
        let h = headers(&[
            ("anthropic-ratelimit-unified-5h-utilization", "0.3".to_string()),
            ("anthropic-ratelimit-unified-7d-utilization", "0.2".to_string()),
        ]);
        am.update_quota_observed(id, &h, Some(200));
        {
            let st = am.state.lock().unwrap();
            assert_eq!(st.accounts[0].quota.unified5h, Some(0.3));
            assert_eq!(st.accounts[0].quota.unified7d, Some(0.2));
            assert_eq!(st.accounts[0].usage.total_requests, 0);
            assert!(st.accounts[0].usage.last_used.is_none());
        }
        am.update_quota(id, &h, Some(200));
        let st = am.state.lock().unwrap();
        assert_eq!(st.accounts[0].usage.total_requests, 1);
        assert!(st.accounts[0].usage.last_used.is_some());
    }

    #[test]
    fn update_quota_observed_never_counts_grok_or_cursor_requests() {
        for (pool, provider) in [(PoolKind::Grok, "grok"), (PoolKind::Cursor, "cursor")] {
            let am = manager(pool, vec![acct(provider, "a")]);
            let id = ids_of(&am)[0];
            am.update_quota_observed(id, &HeaderMap::new(), Some(200));
            assert_eq!(am.state.lock().unwrap().accounts[0].usage.total_requests, 0);
            am.update_quota(id, &HeaderMap::new(), Some(200));
            assert_eq!(am.state.lock().unwrap().accounts[0].usage.total_requests, 1);
        }
    }

    fn codex_pool() -> AccountManager {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.max_concurrent_per_account = Some(3);
        cfg.accounts = vec![acct("codex", "a"), acct("codex", "b")];
        AccountManager::from_config(&cfg)
    }

    #[tokio::test]
    async fn codex_manual_switch_is_not_starved_by_a_busy_serving_account() {
        let am = codex_pool();
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(held.name, "a");
        assert!(am.use_account("b").ok);
        // Steady load: no new request lands on the busy old account, so it can drain.
        for _ in 0..3 {
            assert!(am.acquire_account(None, 0, None, None, None).await.is_none());
        }
        assert_eq!(inflight_of(&am, held.id), 1);
        // A request that may wait is queued and served by the new pick once `a` drains.
        let am2 = am.clone();
        let queued =
            tokio::spawn(async move { am2.acquire_account(None, QUEUED_MS, None, None, None).await });
        wait_until("the request is queued", || am.state.lock().unwrap().waiters.len() == 1).await;
        am.release_account(held.id);
        let got = queued.await.unwrap().expect("served after the drain");
        assert_eq!(got.name, "b");
        assert_eq!(am.state.lock().unwrap().serving_account_id, Some(got.id));
        // b serves alone now: more requests join it up to its capacity.
        let more = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(more.name, "b");
    }

    #[tokio::test]
    async fn codex_queued_retry_excluding_the_busy_account_is_not_starved() {
        let am = codex_pool();
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        let held2 = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!((held.name.as_str(), held2.id), ("a", held.id));
        // A failover retry that must not go back to `a` waits for `a` to drain.
        let exclude_a: HashSet<u64> = [held.id].into_iter().collect();
        let am2 = am.clone();
        let retry = tokio::spawn(async move {
            am2.acquire_account(Some(&exclude_a), QUEUED_MS, None, None, None)
                .await
        });
        wait_until("the request is queued", || am.state.lock().unwrap().waiters.len() == 1).await;
        // Steady load: new requests stop joining `a`, so it can drain.
        for _ in 0..3 {
            assert!(am.acquire_account(None, 0, None, None, None).await.is_none());
        }
        assert_eq!(inflight_of(&am, held.id), 2);
        // A request queued behind the retry waits too, and does not refill `a` when one of
        // its slots frees.
        let am3 = am.clone();
        let normal =
            tokio::spawn(async move { am3.acquire_account(None, QUEUED_MS, None, None, None).await });
        wait_until("both requests are queued", || am.state.lock().unwrap().waiters.len() == 2).await;
        am.release_account(held2.id);
        assert_eq!(inflight_of(&am, held.id), 1, "a partial release does not refill a");
        assert_eq!(am.state.lock().unwrap().waiters.len(), 2);
        am.release_account(held.id);
        let got = retry.await.unwrap().expect("retry served once `a` drained");
        assert_eq!(got.name, "b");
        let after = normal.await.unwrap().expect("queued request served after the drain");
        am.release_account(after.id);
        am.release_account(got.id);
    }

    #[tokio::test]
    async fn codex_manual_pick_away_from_a_busy_bypass_account_drains_it() {
        let am = codex_pool();
        let ids = ids_of(&am);
        // A one-off retry excluding the current pick `a` serves on `b`.
        let exclude_a: HashSet<u64> = [ids[0]].into_iter().collect();
        let bypass = am
            .acquire_account(Some(&exclude_a), 0, None, None, None)
            .await
            .unwrap();
        assert_eq!(bypass.name, "b");
        // The user picks `a` by hand while `b` is busy: new requests stop joining `b`.
        assert!(am.use_account("a").ok);
        for _ in 0..3 {
            assert!(am.acquire_account(None, 0, None, None, None).await.is_none());
        }
        assert_eq!(inflight_of(&am, bypass.id), 1);
        let am2 = am.clone();
        let queued =
            tokio::spawn(async move { am2.acquire_account(None, QUEUED_MS, None, None, None).await });
        wait_until("the request is queued", || am.state.lock().unwrap().waiters.len() == 1).await;
        am.release_account(bypass.id);
        let got = queued.await.unwrap().expect("served after the drain");
        assert_eq!(got.name, "a");
        assert_eq!(am.state.lock().unwrap().serving_account_id, Some(got.id));
        let more = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(more.name, "a");
    }

    #[tokio::test]
    async fn codex_manual_pick_model_bypass_is_still_joined() {
        let am = manager(
            PoolKind::Codex,
            vec![acct("codex", "a"), acct("codex", "b"), acct("codex", "c")],
        );
        let ids = ids_of(&am);
        // User already manually pinned `a`, which does not support `gpt-x`.
        assert!(am.use_account("a").ok);
        am.mark_model_unsupported(ids[0], "gpt-x", 60_000);

        let first = am
            .acquire_account(None, 0, None, Some("gpt-x"), None)
            .await
            .unwrap();
        assert_eq!(first.name, "b");
        // Concurrent `gpt-x` (and any other request `b` can serve) must join `b` instead of
        // serializing to concurrency 1 behind the pre-existing manual pick on `a`.
        let second = am
            .acquire_account(None, 0, None, Some("gpt-x"), None)
            .await
            .expect("second bypass request joins busy bypass account");
        assert_eq!(second.name, "b");
        assert_eq!(inflight_of(&am, first.id), 2);

        // Changing the manual pick *after* the bypass started (to `c`) drains `b` immediately.
        assert!(am.use_account("c").ok);
        assert!(am
            .acquire_account(None, 0, None, Some("gpt-x"), None)
            .await
            .is_none());
        am.release_account(first.id);
        am.release_account(second.id);
        let after = am
            .acquire_account(None, 0, None, None, None)
            .await
            .unwrap();
        assert_eq!(after.name, "c");
    }

    #[tokio::test]
    async fn codex_reevaluation_switches_after_the_serving_account_drains() {
        let am = codex_pool();
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(held.name, "a");
        {
            // b became strictly better; the re-evaluation interval has passed.
            let mut st = am.state.lock().unwrap();
            st.accounts[1].priority = Some(1);
            st.last_eval_at = 0;
        }
        assert!(am.acquire_account(None, 0, None, None, None).await.is_none());
        assert_eq!(am.state.lock().unwrap().current_index, 1, "re-evaluated to b");
        am.release_account(held.id);
        let next = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(next.name, "b");
    }

    #[tokio::test]
    async fn codex_reevaluation_tie_never_moves_the_pool() {
        let am = codex_pool();
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        am.state.lock().unwrap().last_eval_at = 0;
        let second = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(second.id, held.id, "equal accounts: the busy one keeps serving");
        assert_eq!(am.state.lock().unwrap().current_index, 0);
    }

    #[tokio::test]
    async fn codex_model_bypass_keeps_the_current_pick() {
        let am = codex_pool();
        let ids = ids_of(&am);
        am.mark_model_unsupported(ids[0], "gpt-x", 60_000);
        let bypass = am
            .acquire_account(None, 0, None, Some("gpt-x"), None)
            .await
            .unwrap();
        assert_eq!(bypass.name, "b");
        assert_eq!(
            am.state.lock().unwrap().current_index,
            0,
            "a model-only bypass does not move the current pick"
        );
        am.release_account(bypass.id);
        let normal = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(normal.name, "a");
    }

    #[tokio::test]
    async fn codex_usage_over_limit_moves_the_pick_and_drains_toward_it() {
        let am = codex_pool();
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(held.name, "a");
        let payload = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 100.0,
                    "window_minutes": CODEX_SESSION_WINDOW_MINUTES,
                    "reset_after_seconds": 3600
                }
            }
        });
        assert!(am.update_codex_usage(held.id, &payload));
        assert_eq!(am.state.lock().unwrap().current_index, 1, "moved off the spent account");
        let am2 = am.clone();
        let queued =
            tokio::spawn(async move { am2.acquire_account(None, QUEUED_MS, None, None, None).await });
        wait_until("the request is queued", || am.state.lock().unwrap().waiters.len() == 1).await;
        am.release_account(held.id);
        assert_eq!(queued.await.unwrap().expect("served").name, "b");
    }

    #[tokio::test]
    async fn agy_refused_reresolved_client_pauses_recovery() {
        let (url, _hits, server) = spawn_form_token_server(agy_client_handler()).await;
        let (am, _cfg) = agy_manager(&url, "bad");
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        am.set_agy_oauth_recover(move |_rejected| {
            seen.fetch_add(1, Ordering::SeqCst);
            async move {
                Ok(AgyOAuthClientPair {
                    client_id: "cid".to_string(),
                    client_secret: "also-bad".to_string(),
                })
            }
        });
        let id = ids_of(&am)[0];
        let err = am.ensure_token_fresh(id, true).await.unwrap_err();
        assert!(err.invalid_client);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(am.state.lock().unwrap().agy_recover_paused_until > now_ms());
        // Inside the pause the re-resolved (refused) client is not re-resolved again.
        assert!(am.ensure_token_fresh(id, true).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[test]
    fn sync_from_disk_new_oauth_client_lifts_the_refresh_backoff() {
        // agy: a new client id/secret pair.
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Agy);
        cfg.agy_oauth_client_id = Some("cid".to_string());
        cfg.agy_oauth_client_secret = Some("old".to_string());
        cfg.accounts = vec![acct("agy", "a"), acct("agy", "b")];
        let am = AccountManager::from_config(&cfg);
        for a in am.state.lock().unwrap().accounts.iter_mut() {
            a.refresh_retry_at = Some(now_ms() + REFRESH_SWEEP_RETRY_MS);
        }
        am.sync_accounts_from_disk(&cfg);
        assert!(
            am.state.lock().unwrap().accounts.iter().all(|a| a.refresh_retry_at.is_some()),
            "an unchanged client keeps the backoff"
        );
        let mut disk = cfg.clone();
        disk.agy_oauth_client_secret = Some("new".to_string());
        am.sync_accounts_from_disk(&disk);
        assert!(am.state.lock().unwrap().accounts.iter().all(|a| a.refresh_retry_at.is_none()));

        // grok: a new client id.
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Grok);
        cfg.accounts = vec![acct("grok", "g")];
        let am = AccountManager::from_config(&cfg);
        am.state.lock().unwrap().accounts[0].refresh_retry_at = Some(now_ms() + 60_000);
        let mut disk = cfg.clone();
        disk.grok_oauth_client_id = Some("new-client".to_string());
        am.sync_accounts_from_disk(&disk);
        assert!(am.state.lock().unwrap().accounts[0].refresh_retry_at.is_none());
    }

    #[test]
    fn refreshed_tokens_are_normalized_like_the_disk_copy() {
        let raw = RefreshedTokens {
            access_token: "at".to_string(),
            refresh_token: Some(String::new()),
            id_token: Some(String::new()),
            account_id: Some(String::new()),
            email: Some(String::new()),
            plan_type: Some("plus".to_string()),
            expires_at: Some(1_900_000_000), // seconds
        };
        let n = normalized_tokens(&raw);
        assert_eq!(n.refresh_token, None);
        assert_eq!(n.id_token, None);
        assert_eq!(n.account_id, None);
        assert_eq!(n.email, None);
        assert_eq!(n.plan_type.as_deref(), Some("plus"));
        assert_eq!(n.expires_at, Some(1_900_000_000_000));
        // The stored copy agrees field for field.
        let mut disk = acct("codex", "a");
        crate::config::apply_oauth_tokens(&mut disk, &raw);
        assert_eq!(disk.refresh_token.as_deref(), Some("rt-a"));
        assert_eq!(disk.expires_at, n.expires_at);
        assert_eq!(normalized_tokens(&n).expires_at, n.expires_at, "idempotent");
    }

    #[test]
    fn import_quota_snapshot_uses_the_shared_identity_rule() {
        let mut a = acct("anthropic", "a");
        a.account_uuid = None; // live account that never learned its uuid
        let am = manager(PoolKind::Anthropic, vec![a, acct("anthropic", "b")]);
        let saved = |uuid: &str, name: &str, util: f64| SavedAccountQuota {
            id: None,
            account_uuid: Some(uuid.to_string()),
            name: name.to_string(),
            quota: QuotaState {
                unified5h: Some(util),
                ..Default::default()
            },
            rate_limited_until: None,
            usage: UsageStats::default(),
        };
        let snap = QuotaSnapshot {
            current_account: None,
            manual_account: Some(SavedManualAccount {
                id: None,
                name: "a".to_string(),
                account_uuid: Some("uuid-from-elsewhere".to_string()),
            }),
            accounts: vec![
                // uuid only on the snapshot side: matched by name.
                saved("uuid-from-elsewhere", "a", 0.4),
                // uuid on both sides and different: a different account despite the name.
                saved("uuid-other", "b", 0.9),
            ],
            probe_template: None,
            ..Default::default()
        };
        am.import_quota_snapshot(&snap);
        let st = am.state.lock().unwrap();
        assert_eq!(st.accounts[0].quota.unified5h, Some(0.4));
        assert_eq!(st.accounts[1].quota.unified5h, None);
        assert_eq!(st.manual_account_id, Some(st.accounts[0].id));
    }

    #[tokio::test]
    async fn removed_accounts_drop_their_refresh_and_reset_credit_entries() {
        let am = manager(
            PoolKind::Codex,
            vec![acct("codex", "a"), acct("codex", "b"), acct("codex", "c")],
        );
        let ids = ids_of(&am);
        for &id in &ids {
            let _ = am.refresh_lock(id);
            let _ = am.reset_credit_flight(id);
        }
        assert!(am.remove_account_by_index(0));
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        cfg.accounts = vec![acct("codex", "c")];
        am.sync_accounts_from_disk(&cfg);
        let locks: HashSet<u64> = am.refresh_locks.lock().unwrap().keys().copied().collect();
        let flights: HashSet<u64> =
            am.reset_credit_flights.lock().unwrap().keys().copied().collect();
        assert_eq!(locks, HashSet::from([ids[2]]));
        assert_eq!(flights, HashSet::from([ids[2]]));
    }

    // ---- audit atpssco-9u7awp: M3, M4, lows 13 / 17 / 18 ----------------------------------

    #[tokio::test]
    async fn codex_retry_excluding_the_busy_account_waits_and_keeps_the_pool() {
        let am = codex_pool();
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(held.name, "a");
        let ex = HashSet::from([held.id]);
        // The retry does not start a second account next to the busy one, and does not move
        // the pool either: ordinary requests keep joining `a`.
        assert!(am.acquire_account(Some(&ex), 0, None, None, None).await.is_none());
        assert_eq!(am.state.lock().unwrap().current_index, 0);
        let joined = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(joined.name, "a");
        // Queued, the retry is served on `b` once `a` drains — as a one-off.
        let am2 = am.clone();
        let ex2 = ex.clone();
        let retry =
            tokio::spawn(async move { am2.acquire_account(Some(&ex2), QUEUED_MS, None, None, None).await });
        wait_until("the request is queued", || am.state.lock().unwrap().waiters.len() == 1).await;
        am.release_account(held.id);
        am.release_account(joined.id);
        let served = retry.await.unwrap().expect("served after the drain");
        assert_eq!(served.name, "b");
        assert_eq!(am.state.lock().unwrap().current_index, 0, "the pool stays on a");
        am.release_account(served.id);
        let next = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(next.name, "a");
    }

    #[tokio::test]
    async fn codex_busy_model_bypass_is_joined_instead_of_blocking_the_pool() {
        let am = codex_pool();
        let ids = ids_of(&am);
        am.mark_model_unsupported(ids[0], "gpt-x", 60_000);
        let bypass = am
            .acquire_account(None, 0, None, Some("gpt-x"), None)
            .await
            .unwrap();
        assert_eq!(bypass.name, "b");
        // A request `b` can also serve joins it at once (one account at a time, no stall).
        let plain = am
            .acquire_account(None, 0, None, Some("gpt-y"), None)
            .await
            .expect("not blocked behind the bypass");
        assert_eq!(plain.name, "b");
        assert_eq!(am.state.lock().unwrap().current_index, 0, "the pick stays on a");
        am.release_account(bypass.id);
        am.release_account(plain.id);
        assert_eq!(
            am.acquire_account(None, 0, None, Some("gpt-y"), None)
                .await
                .unwrap()
                .name,
            "a"
        );
    }

    #[tokio::test]
    async fn codex_model_bypass_waits_for_the_busy_account_then_runs_one_off() {
        let am = codex_pool();
        let ids = ids_of(&am);
        let held = am.acquire_account(None, 0, None, None, None).await.unwrap();
        assert_eq!(held.name, "a");
        am.mark_model_unsupported(ids[0], "gpt-x", 60_000);
        // `a` cannot serve gpt-x: the bypass waits for it instead of running `b` alongside.
        assert!(am
            .acquire_account(None, 0, None, Some("gpt-x"), None)
            .await
            .is_none());
        let am2 = am.clone();
        let queued = tokio::spawn(async move {
            am2.acquire_account(None, QUEUED_MS, None, Some("gpt-x"), None).await
        });
        wait_until("the request is queued", || am.state.lock().unwrap().waiters.len() == 1).await;
        am.release_account(held.id);
        assert_eq!(queued.await.unwrap().expect("served").name, "b");
        assert_eq!(am.state.lock().unwrap().current_index, 0);
    }

    #[tokio::test]
    async fn codex_reevaluation_ignores_the_request_exclude() {
        let am = codex_pool();
        let ids = ids_of(&am);
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[1].priority = Some(1); // b strictly better
            st.last_eval_at = 0;
        }
        // The pool moves to b, but this request excludes b: it still gets an account.
        let ex = HashSet::from([ids[1]]);
        let got = am.acquire_account(Some(&ex), 0, None, None, None).await.unwrap();
        assert_eq!(got.name, "a");
        assert_eq!(am.state.lock().unwrap().current_index, 1);
    }

    #[test]
    fn removed_account_late_callers_leave_no_flight_entries() {
        let am = manager(PoolKind::Codex, vec![acct("codex", "a"), acct("codex", "b")]);
        let gone = ids_of(&am)[0];
        assert!(am.remove_account_by_index(0));
        let _ = am.refresh_lock(gone);
        let _ = am.reset_credit_flight(gone);
        assert!(!am.refresh_locks.lock().unwrap().contains_key(&gone));
        assert!(!am.reset_credit_flights.lock().unwrap().contains_key(&gone));
        // A live account still gets its shared entry.
        let live = ids_of(&am)[0];
        assert!(Arc::ptr_eq(&am.refresh_lock(live), &am.refresh_lock(live)));
    }

    #[test]
    fn import_quota_snapshot_prefers_an_exact_uuid_over_an_earlier_name_match() {
        let mut first = acct("anthropic", "a");
        first.account_uuid = None;
        let mut second = acct("anthropic", "a");
        second.account_uuid = Some("u-a".to_string());
        let am = manager(PoolKind::Anthropic, vec![first, second]);
        let snap = QuotaSnapshot {
            accounts: vec![SavedAccountQuota {
                account_uuid: Some("u-a".to_string()),
                name: "a".to_string(),
                quota: QuotaState {
                    unified5h: Some(0.7),
                    ..Default::default()
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        am.import_quota_snapshot(&snap);
        let st = am.state.lock().unwrap();
        assert_eq!(st.accounts[0].quota.unified5h, None);
        assert_eq!(st.accounts[1].quota.unified5h, Some(0.7));
    }

    #[test]
    fn async_if_matching_entry_point_stays_send() {
        fn assert_send<T: Send>(_: &T) {}
        let am = manager(PoolKind::Grok, vec![acct("grok", "a")]);
        let fut = am.ensure_token_fresh_if_matching(1, "tok-a");
        assert_send(&fut);
    }

    // ---- v2.0.21 agy 429 hardening (B-1 … B-6) ------------------------------------------

    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;

    fn agy_window(u: Option<f64>, r: Option<i64>) -> AgyWindow {
        AgyWindow {
            utilization: u,
            reset: r,
        }
    }

    /// `gemini` = (5h, weekly), `3p` all clear.
    fn gemini_groups(five: AgyWindow, weekly: AgyWindow) -> AgyGroups {
        AgyGroups {
            gemini: AgyGroupQuota {
                five_hour: five,
                weekly,
                ..Default::default()
            },
            third_party: AgyGroupQuota {
                five_hour: agy_window(Some(0.1), Some(now_ms() + HOUR)),
                weekly: agy_window(Some(0.1), Some(now_ms() + DAY)),
                ..Default::default()
            },
        }
    }

    fn agy_gemini(am: &AccountManager, pos: usize) -> AgyGroupQuota {
        am.state.lock().unwrap().accounts[pos]
            .quota
            .agy_groups
            .clone()
            .unwrap_or_default()
            .gemini
    }

    fn agy_pool(n: usize) -> (AccountManager, Vec<u64>) {
        let names: Vec<String> = (0..n).map(|i| format!("agy-{i}")).collect();
        let am = manager(
            PoolKind::Agy,
            names.iter().map(|n| make_agy_account(n, None, None)).collect(),
        );
        let ids = ids_of(&am);
        (am, ids)
    }

    // ---- gateway `routePrefixes` -------------------------------------------------------

    fn gateway_cfg(accounts: Value) -> TeamProxyConfig {
        serde_json::from_value(json!({ "provider": "gateway", "accounts": accounts })).unwrap()
    }

    fn gateway_key(name: &str, routes: &[&str]) -> Value {
        json!({ "name": name, "type": "apikey", "apiKey": format!("key-{name}"), "maxConcurrent": 1,
                "routePrefixes": routes })
    }

    fn on_path(path: &str) -> RequestKind<'_> {
        RequestKind { measures_quota: true, path: Some(path) }
    }

    /// A request waiting for a busy account keeps to its path when an account of the other kind is
    /// added meanwhile — the very moment a video account is registered on a busy pool.
    #[tokio::test]
    async fn a_queued_request_never_moves_to_an_account_of_another_path() {
        let (chat, video) = (gateway_key("chat", &[]), gateway_key("video", &["/v1/videos"]));
        for (first, own, second) in [(&chat, "/v1/chat/completions", &video), (&video, "/v1/videos", &chat)] {
            let am = AccountManager::from_config(&gateway_cfg(json!([first])));
            let held = am.acquire_account_for(None, 0, None, None, None, on_path(own)).await.unwrap();
            let mut queued =
                Box::pin(am.acquire_account_for(None, QUEUED_MS, Some("conn"), None, None, on_path(own)));
            never_finishes("an acquire while the only slot of its path is held", &mut queued).await;

            assert_eq!(am.sync_accounts_from_disk(&gateway_cfg(json!([first, second]))), 1);
            never_finishes("an acquire offered an account of another path", &mut queued).await;
            am.release_account(held.id);
            assert_eq!(within("the freed slot", queued).await.unwrap().id, held.id, "{own}");
        }
    }

    /// The setting follows the config file while the pool runs: an account that starts taking only
    /// its own paths stops being the current one and the manual pick, and comes back when it ends.
    #[test]
    fn route_prefixes_follow_the_config_and_give_up_the_current_place() {
        let open = json!([gateway_key("a", &[]), gateway_key("b", &[])]);
        let routed = json!([gateway_key("a", &["/v1/videos/"]), gateway_key("b", &[])]);
        let am = AccountManager::from_config(&gateway_cfg(open.clone()));
        assert!(am.use_account("a").ok);
        let seen = |am: &AccountManager| {
            let st = am.get_status(true);
            (st["currentAccount"].clone(), st["manualAccount"]["name"].clone(), st["accounts"][0]["routePrefixes"].clone())
        };
        assert_eq!(seen(&am), (json!("a"), json!("a"), Value::Null));

        am.sync_accounts_from_disk(&gateway_cfg(routed.clone()));
        assert_eq!(seen(&am), (json!("b"), Value::Null, json!(["/v1/videos"])));
        assert_eq!(am.use_account("a").reason, Some("route-only"));
        assert_eq!(am.get_active_account(None, None).unwrap().name, "b");
        assert_eq!(am.rotate_active_account(None, None)["rotated"], false, "nothing to rotate to");

        // A saved snapshot of when `a` was in use does not bring it back.
        let mut snap = am.export_quota_snapshot(None);
        snap.current_account_id = None;
        snap.current_account = Some("a".to_string());
        let restarted = AccountManager::from_config(&gateway_cfg(routed));
        restarted.import_quota_snapshot(&snap);
        restarted.apply_startup_priority();
        assert_eq!(seen(&restarted).0, json!("b"));

        am.sync_accounts_from_disk(&gateway_cfg(open));
        assert!(am.use_account("a").ok);
        assert_eq!(seen(&am).0, json!("a"));
    }

    #[test]
    fn failure_reasons_and_recovery_are_judged_within_the_path() {
        let am = AccountManager::from_config(&gateway_cfg(json!([
            gateway_key("chat", &[]),
            gateway_key("video", &["/v1/videos"]),
        ])));
        let ids = ids_of(&am);
        let (chat, video) = (Some("/v1/models"), Some("/v1/videos/1"));
        am.mark_rate_limited(ids[1], 600);
        assert!(matches!(
            am.acquire_failure_reason(None, None, video),
            AcquireFailureReason::ShortCooldown { retry_ms } if retry_ms > 500_000
        ));
        assert_eq!(am.soonest_recovery_ms_on(chat, None), None);
        assert!(am.soonest_recovery_ms_on(video, None).is_some_and(|(ms, _)| ms > 500_000));
        assert!(!am.has_candidate_on(video, None, None) && am.has_candidate_on(chat, None, None));
        assert!(!am.any_usable(None, None, video) && am.any_usable(None, None, chat));
        // Neither stands in for the other when the last account is about to be parked.
        assert!(!am.has_other_available_account(ids[0]) && !am.has_other_available_account(ids[1]));

        am.set_enabled("chat", false);
        assert_eq!(am.acquire_failure_reason(None, None, chat), AcquireFailureReason::NoEnabledAccounts);
        let only_video = AccountManager::from_config(&gateway_cfg(json!([gateway_key("v", &["/v1/videos"])])));
        assert_eq!(only_video.acquire_failure_reason(None, None, chat), AcquireFailureReason::NoRoute);
        let empty = AccountManager::from_config(&gateway_cfg(json!([])));
        assert_eq!(empty.acquire_failure_reason(None, None, chat), AcquireFailureReason::NoEnabledAccounts);
    }

    /// Only the gateway pool reads the setting.
    #[test]
    fn other_pools_ignore_route_prefixes() {
        let mut a = acct("codex", "a");
        a.route_prefixes = Some(vec!["/v1/videos".to_string()]);
        let am = manager(PoolKind::Codex, vec![a]);
        assert_eq!(am.get_active_account(None, None).unwrap().name, "a");
        assert!(!am.path_narrows_pool(Some("/v1/videos")));
    }

    #[test]
    fn b1_failure_reason_tells_disabled_auth_capped_short_and_quota_apart() {
        let model = Some("gemini-3-pro");
        let (am, ids) = agy_pool(2);
        let set = |f: &dyn Fn(&mut LiveAccount)| {
            let mut st = am.state.lock().unwrap();
            for a in st.accounts.iter_mut() {
                f(a);
            }
        };
        set(&|a| a.enabled = false);
        assert_eq!(
            am.acquire_failure_reason(None, model, None),
            AcquireFailureReason::NoEnabledAccounts
        );
        set(&|a| {
            a.enabled = true;
            a.status = AccountStatus::Error;
            a.error_reason = Some("auth-revoked".to_string());
        });
        assert_eq!(am.acquire_failure_reason(None, model, None), AcquireFailureReason::AllAuthError);
        set(&|a| {
            a.status = AccountStatus::Active;
            a.error_reason = None;
        });
        // One account at its concurrency cap, the other quota-blocked for a week: capped wins.
        am.block_agy_group(ids[1], "gemini", 7 * DAY);
        {
            let mut st = am.state.lock().unwrap();
            let a = &mut st.accounts[0];
            a.inflight = a.max_concurrent;
        }
        assert_eq!(am.acquire_failure_reason(None, model, None), AcquireFailureReason::AllCapped);
        // The capped one now throttled for a few seconds: a short cooldown, not the week.
        {
            let mut st = am.state.lock().unwrap();
            let a = &mut st.accounts[0];
            a.inflight = 0;
            a.status = AccountStatus::Throttled;
            a.rate_limited_until = Some(now_ms() + 5_000);
        }
        match am.acquire_failure_reason(None, model, None) {
            AcquireFailureReason::ShortCooldown { retry_ms } => {
                assert!(retry_ms > 0 && retry_ms <= 5_000, "retry_ms={retry_ms}")
            }
            other => panic!("expected ShortCooldown, got {other:?}"),
        }
        // A capacity cooldown on the model is short too.
        {
            let mut st = am.state.lock().unwrap();
            let a = &mut st.accounts[0];
            a.status = AccountStatus::Active;
            a.rate_limited_until = None;
        }
        am.mark_capacity_cooldown(ids[0], "gemini-3-pro", 8_000);
        assert!(matches!(
            am.acquire_failure_reason(None, model, None),
            AcquireFailureReason::ShortCooldown { retry_ms } if retry_ms > 5_000 && retry_ms <= 8_000
        ));
        // Both quota-blocked: exhausted.
        am.clear_capacity_cooldown(ids[0], "gemini-3-pro");
        am.block_agy_group(ids[0], "gemini", 7 * DAY);
        assert_eq!(am.acquire_failure_reason(None, model, None), AcquireFailureReason::QuotaExhausted);
    }

    /// A Codex pool leaving an account that still has requests in flight is not "out of slots":
    /// the next account has room. A full account that still serves is.
    #[test]
    fn a_draining_switch_is_told_apart_from_a_full_pool() {
        let am = manager(PoolKind::Codex, vec![acct("codex", "c1"), acct("codex", "c2")]);
        let ids = ids_of(&am);
        {
            let mut st = am.state.lock().unwrap();
            st.serving_account_id = Some(ids[0]);
            st.serving_home = Some(ids[0]);
            st.accounts[0].inflight = st.accounts[0].max_concurrent;
        }
        assert_eq!(am.acquire_failure_reason(None, None, None), AcquireFailureReason::AllCapped);
        am.mark_rate_limited(ids[0], 3_600);
        assert_eq!(am.acquire_failure_reason(None, None, None), AcquireFailureReason::SwitchDraining);
        // With nowhere to switch to, the limit itself is the cause.
        am.mark_rate_limited(ids[1], 3_600);
        assert!(matches!(
            am.acquire_failure_reason(None, None, None),
            AcquireFailureReason::ShortCooldown { .. }
        ));
    }

    #[test]
    fn b1_agy_recovery_never_answers_another_accounts_week_while_one_is_saturated_or_cooling() {
        let model = Some("gemini-3-pro");
        let (am, ids) = agy_pool(2);
        am.block_agy_group(ids[1], "gemini", 7 * DAY);
        {
            let mut st = am.state.lock().unwrap();
            let a = &mut st.accounts[0];
            a.inflight = a.max_concurrent;
        }
        assert_eq!(am.agy_recovery_ms(model), Some(0));
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0].inflight = 0;
        }
        am.mark_capacity_cooldown(ids[0], "gemini-3-pro", 10_000);
        let ms = am.agy_recovery_ms(model).unwrap();
        assert!(ms > 0 && ms <= 10_000, "ms={ms}");
        // rate_limited_until is honoured the same way (one rule with soonest_recovery_ms).
        am.clear_capacity_cooldown(ids[0], "gemini-3-pro");
        am.mark_rate_limited(ids[0], 3);
        let ms = am.agy_recovery_ms(model).unwrap();
        assert!(ms > 0 && ms <= 3_000, "ms={ms}");
    }

    #[test]
    fn b1_status_reports_saturation_next_to_existing_fields() {
        let (am, _ids) = agy_pool(1);
        {
            let mut st = am.state.lock().unwrap();
            let a = &mut st.accounts[0];
            a.inflight = a.max_concurrent;
        }
        let s = am.get_status(true);
        let a = &s["accounts"][0];
        assert_eq!(a["saturated"], true);
        assert_eq!(a["inflight"], a["maxConcurrent"]);
        assert!(a.get("usable").is_some() && a.get("status").is_some());
        assert!(s.get("usableCount").is_some() && s.get("totalCount").is_some());
    }

    #[test]
    fn b2_hard_block_lifts_on_a_later_reading_with_headroom() {
        let (am, ids) = agy_pool(1);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + 6 * DAY);
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(Some(0.995), Some(r5)), agy_window(Some(0.5), Some(r7))),
            Some("gemini"),
        );
        let g = agy_gemini(&am, 0);
        assert_eq!(g.blocked_until, Some(r5));
        assert!(g.blocked_reason.is_none());
        let set_at = g.blocked_set_at.expect("hard block records when it was set");
        assert_eq!(am.usable_count(), 0);
        // A new 5h window (earlier reset) measured after the block: headroom lifts the block.
        am.update_agy_quota_at(
            ids[0],
            gemini_groups(agy_window(Some(0.2), Some(r5 - 60_000)), agy_window(Some(0.5), Some(r7))),
            None,
            set_at,
        );
        let g = agy_gemini(&am, 0);
        assert!(g.blocked_until.is_none() && g.blocked_set_at.is_none());
        assert_eq!(am.usable_count(), 1);
    }

    #[test]
    fn b2_reading_fetched_before_the_block_never_lifts_it() {
        let (am, ids) = agy_pool(1);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + DAY);
        let healthy =
            || gemini_groups(agy_window(Some(0.2), Some(r5)), agy_window(Some(0.2), Some(r7)));
        am.update_agy_quota(ids[0], healthy(), None);
        let before_block = now_ms() - 1;
        am.block_agy_group(ids[0], "gemini", HOUR);
        let set_at = agy_gemini(&am, 0).blocked_set_at.expect("block_agy_group records set_at");
        assert!(set_at > before_block);
        am.update_agy_quota_at(ids[0], healthy(), None, before_block);
        assert!(agy_gemini(&am, 0).blocked_until.is_some_and(|b| b > now_ms()));
        // Measured after the block: lifted.
        am.update_agy_quota_at(ids[0], healthy(), None, set_at);
        assert!(agy_gemini(&am, 0).blocked_until.is_none());
        // block_agy_group_until_reset records it too.
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(Some(0.985), Some(r5)), agy_window(Some(0.2), Some(r7))),
            None,
        );
        assert!(am.block_agy_group_until_reset(ids[0], "gemini"));
        assert!(agy_gemini(&am, 0).blocked_set_at.is_some());
    }

    #[test]
    fn b2_agy_reading_refreshes_updated_at_so_quota_stale_works() {
        let (am, ids) = agy_pool(1);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + DAY);
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(Some(0.2), Some(r5)), agy_window(Some(0.2), Some(r7))),
            None,
        );
        assert!(am.state.lock().unwrap().accounts[0].quota.updated_at.is_some());
        assert_eq!(am.get_status(false)["accounts"][0]["quotaStale"], false);
        {
            let mut st = am.state.lock().unwrap();
            let old = now_ms() - st.quota_stale_ms - 1;
            st.accounts[0].quota.updated_at = Some(old);
        }
        assert_eq!(am.get_status(false)["accounts"][0]["quotaStale"], true);
    }

    #[test]
    fn b2_import_clamps_agy_time_and_drops_expired_or_contradicted_blocks() {
        let (am, _ids) = agy_pool(2);
        let now = now_ms();
        let (r5, r7) = (now + HOUR, now + DAY);
        let mut expired = gemini_groups(agy_window(Some(0.99), Some(r5)), agy_window(None, None));
        expired.gemini.blocked_until = Some(now - 1_000);
        expired.gemini.blocked_reason = Some("near".to_string());
        expired.gemini.blocked_set_at = Some(now - HOUR);
        let mut contradicted =
            gemini_groups(agy_window(Some(0.2), Some(r5)), agy_window(Some(0.3), Some(r7)));
        contradicted.gemini.blocked_until = Some(now + 5 * DAY);
        contradicted.gemini.blocked_set_at = Some(now - HOUR);
        let snap = |name: &str, groups: AgyGroups| SavedAccountQuota {
            id: None,
            account_uuid: Some(format!("uuid-{name}")),
            name: name.to_string(),
            quota: QuotaState {
                agy_groups: Some(groups),
                agy_quota_at: Some(now + DAY),
                ..Default::default()
            },
            ..Default::default()
        };
        am.import_quota_snapshot(&QuotaSnapshot {
            accounts: vec![snap("agy-0", expired), snap("agy-1", contradicted)],
            ..Default::default()
        });
        let st = am.state.lock().unwrap();
        for a in &st.accounts {
            assert!(a.quota.agy_quota_at.is_some_and(|t| t <= now_ms()));
            let g = &a.quota.agy_groups.as_ref().unwrap().gemini;
            assert!(g.blocked_until.is_none(), "{}: {g:?}", a.name);
            assert!(g.blocked_reason.is_none() && g.blocked_set_at.is_none());
        }
    }

    /// Export `am`'s quota snapshot and restore it into a fresh pool of the same accounts.
    fn agy_restart(am: &AccountManager, n: usize) -> AccountManager {
        let (fresh, _) = agy_pool(n);
        fresh.import_quota_snapshot(&am.export_quota_snapshot(None));
        fresh
    }

    #[test]
    fn m3_confirmation_read_after_a_quota_429_keeps_that_groups_block() {
        let (am, ids) = agy_pool(1);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + DAY);
        let headroom =
            || gemini_groups(agy_window(Some(0.3), Some(r5)), agy_window(Some(0.3), Some(r7)));
        am.update_agy_quota(ids[0], headroom(), None);
        am.block_agy_group(ids[0], "gemini", HOUR);
        let set_at = agy_gemini(&am, 0).blocked_set_at.unwrap();
        // The re-read the 429 itself triggers (exhausted_group = gemini) goes out at the block and
        // lands a round trip later, showing the group bucket at 30% (e.g. only a per-model quota
        // is spent): the block it confirms stays.
        wait_until_blocking("the clock to move past the block", || now_ms() >= set_at + 2);
        am.update_agy_quota_at(ids[0], headroom(), Some("gemini"), set_at);
        assert!(agy_gemini(&am, 0).blocked_until.is_some_and(|b| b > now_ms()));
        assert_eq!(am.usable_count(), 0);
        // ... across a restart too: the restored reading is that confirmation read.
        let restored = agy_restart(&am, 1);
        assert!(agy_gemini(&restored, 0).blocked_until.is_some_and(|b| b > now_ms()));
        // A later periodic reading measuring headroom lifts it (B-2).
        am.update_agy_quota_at(ids[0], headroom(), None, now_ms() + 1);
        assert!(agy_gemini(&am, 0).blocked_until.is_none());
        assert_eq!(am.usable_count(), 1);
    }

    #[test]
    fn m3_reading_without_the_groups_bucket_never_lifts_its_block() {
        let (am, ids) = agy_pool(1);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + DAY);
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(Some(0.3), Some(r5)), agy_window(Some(0.3), Some(r7))),
            None,
        );
        am.block_agy_group(ids[0], "gemini", HOUR);
        // A periodic reading with no gemini bucket: the held pre-block values are no evidence.
        am.update_agy_quota_at(
            ids[0],
            gemini_groups(agy_window(None, None), agy_window(None, None)),
            None,
            now_ms() + 1,
        );
        assert!(agy_gemini(&am, 0).blocked_until.is_some_and(|b| b > now_ms()));
        // Across a restart too: the omitted-bucket poll must not turn held values into heal proof.
        let restored = agy_restart(&am, 1);
        assert!(
            agy_gemini(&restored, 0).blocked_until.is_some_and(|b| b > now_ms()),
            "restart must not heal a block using pre-block held values after an omitted-bucket poll"
        );
    }

    #[test]
    fn block_agy_group_saturates_huge_duration_without_overflow() {
        let (am, ids) = agy_pool(1);
        am.block_agy_group(ids[0], "gemini", i64::MAX);
        assert_eq!(agy_gemini(&am, 0).blocked_until, Some(i64::MAX));
    }

    #[test]
    fn l6_agy_quota_at_is_the_fetch_time_so_a_restart_keeps_a_newer_block() {
        let (am, ids) = agy_pool(1);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + DAY);
        let headroom =
            || gemini_groups(agy_window(Some(0.2), Some(r5)), agy_window(Some(0.2), Some(r7)));
        am.update_agy_quota(ids[0], headroom(), None);
        let before_block = now_ms() - 1;
        am.block_agy_group(ids[0], "gemini", HOUR);
        // A reading fetched before the block lands after it: no heal, and it is dated by its fetch.
        am.update_agy_quota_at(ids[0], headroom(), None, before_block);
        assert_eq!(am.agy_quota_at(ids[0]), Some(before_block));
        assert!(agy_gemini(&am, 0).blocked_until.is_some_and(|b| b > now_ms()));
        let restored = agy_restart(&am, 1);
        assert!(agy_gemini(&restored, 0).blocked_until.is_some_and(|b| b > now_ms()));
    }

    #[test]
    fn l7_agy_request_without_a_model_never_waits_on_a_group_block() {
        let (am, ids) = agy_pool(1);
        am.block_agy_group(ids[0], "gemini", 7 * DAY);
        am.mark_rate_limited(ids[0], 3);
        // No model → no group gates the request (near check); only the 3s throttle holds it.
        match am.acquire_failure_reason(None, None, None) {
            AcquireFailureReason::ShortCooldown { retry_ms } => {
                assert!(retry_ms > 0 && retry_ms <= 3_000, "retry_ms={retry_ms}")
            }
            other => panic!("expected ShortCooldown, got {other:?}"),
        }
    }

    #[test]
    fn b3_unmeasured_window_is_never_promoted_to_a_week_long_block() {
        let (am, ids) = agy_pool(1);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + 6 * DAY);
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(Some(0.3), Some(r5)), agy_window(None, Some(r7))),
            Some("gemini"),
        );
        let g = agy_gemini(&am, 0);
        assert!(g.blocked_until.is_none(), "{g:?}");
        assert_eq!(am.usable_count(), 1);
    }

    #[test]
    fn b3_hard_block_waits_for_the_latest_over_threshold_window_only() {
        let (am, ids) = agy_pool(2);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + 6 * DAY);
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(Some(0.995), Some(r5)), agy_window(Some(1.0), Some(r7))),
            Some("gemini"),
        );
        assert_eq!(agy_gemini(&am, 0).blocked_until, Some(r7));
        am.update_agy_quota(
            ids[1],
            gemini_groups(agy_window(Some(1.0), Some(r5)), agy_window(Some(0.6), Some(r7))),
            Some("gemini"),
        );
        assert_eq!(agy_gemini(&am, 1).blocked_until, Some(r5));
        // An over-threshold window with no reset is never the block's end (no endless block).
        let (am, ids) = agy_pool(1);
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(Some(1.0), None), agy_window(Some(0.6), Some(r7))),
            Some("gemini"),
        );
        assert!(agy_gemini(&am, 0).blocked_until.is_none());
    }

    #[test]
    fn b3_periodic_poll_without_a_reading_keeps_the_held_utilization() {
        let (am, ids) = agy_pool(1);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + DAY);
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(Some(0.995), Some(r5)), agy_window(Some(0.4), Some(r7))),
            None,
        );
        assert_eq!(am.usable_count(), 0);
        // The 5h bucket comes back without a fraction (same window, or no bucket at all).
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(None, Some(r5)), agy_window(Some(0.4), Some(r7))),
            None,
        );
        assert_eq!(agy_gemini(&am, 0).five_hour.utilization, Some(0.995));
        am.update_agy_quota(
            ids[0],
            gemini_groups(agy_window(None, None), agy_window(Some(0.4), Some(r7))),
            None,
        );
        let g = agy_gemini(&am, 0);
        assert_eq!((g.five_hour.utilization, g.five_hour.reset), (Some(0.995), Some(r5)));
        assert_eq!(am.usable_count(), 0);
    }

    #[test]
    fn b3_lapsed_block_clears_its_reason_and_set_at_on_sweep() {
        let (am, ids) = agy_pool(1);
        am.block_agy_group(ids[0], "gemini", HOUR);
        {
            let mut st = am.state.lock().unwrap();
            let g = &mut st.accounts[0].quota.agy_groups.as_mut().unwrap().gemini;
            g.blocked_until = Some(now_ms() - 1);
            g.blocked_reason = Some("near".to_string());
        }
        am.sweep_expired();
        let g = agy_gemini(&am, 0);
        assert!(g.blocked_until.is_none() && g.blocked_reason.is_none());
        assert!(g.blocked_set_at.is_none());
    }

    #[test]
    fn b5_usable_count_for_model_counts_the_requested_group() {
        let (am, ids) = agy_pool(2);
        let (r5, r7) = (now_ms() + HOUR, now_ms() + DAY);
        for &id in &ids {
            am.update_agy_quota(
                id,
                gemini_groups(agy_window(Some(1.0), Some(r5)), agy_window(Some(0.4), Some(r7))),
                None,
            );
        }
        assert_eq!(am.usable_count(), 0);
        assert_eq!(am.usable_count_for_model(Some("claude-sonnet-4-5")), 2);
        assert_eq!(am.usable_count_for_model(Some("gemini-3-pro")), 0);
        assert_eq!(am.usable_count_for_model(None), 0);
        let other = manager(PoolKind::Anthropic, vec![acct("anthropic", "a")]);
        assert_eq!(other.usable_count_for_model(Some("claude-sonnet-4-5")), other.usable_count());
    }

    #[test]
    fn b6_credential_expired_reads_the_oauth_expiry() {
        let mut live = acct("agy", "live");
        live.expires_at = Some(now_ms() + HOUR);
        let mut dead = acct("agy", "dead");
        dead.expires_at = Some(now_ms() - 1_000);
        let mut secs = acct("agy", "secs");
        secs.expires_at = Some(now_ms() / 1000 - 10);
        let mut unknown = acct("agy", "unknown");
        unknown.expires_at = None;
        let am = manager(PoolKind::Agy, vec![live, dead, secs, unknown]);
        let ids = ids_of(&am);
        assert!(!am.credential_expired(ids[0]));
        assert!(am.credential_expired(ids[1]));
        assert!(am.credential_expired(ids[2]));
        assert!(!am.credential_expired(ids[3]));
        assert!(!am.credential_expired(9_999));
    }

    #[test]
    fn b6_auth_revoked_agy_accounts_are_listed_and_healed() {
        let mut no_rt = make_agy_account("no-rt", None, None);
        no_rt.refresh_token = None;
        let am = manager(
            PoolKind::Agy,
            vec![
                make_agy_account("revoked", None, None),
                make_agy_account("refresh-failed", None, None),
                no_rt,
                make_agy_account("disabled", Some(false), None),
            ],
        );
        let ids = ids_of(&am);
        for &id in &ids {
            am.mark_authentication_error(id, "auth-revoked");
        }
        am.mark_authentication_error(ids[1], "refresh-failed");
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0].auth_suspect_at = Some(now_ms());
        }
        let listed: Vec<u64> = am.auth_revoked_agy_accounts().iter().map(|a| a.id).collect();
        assert_eq!(listed, vec![ids[0]]);
        assert!(!am.heal_auth_revoked(ids[1]));
        assert!(am.heal_auth_revoked(ids[0]));
        assert!(!am.heal_auth_revoked(ids[0]));
        let st = am.state.lock().unwrap();
        let a = &st.accounts[0];
        assert_eq!(a.status, AccountStatus::Active);
        assert!(a.error_reason.is_none() && a.auth_suspect_at.is_none() && !a.error_from_refresh);
    }

    #[tokio::test]
    async fn b6_refresh_success_clears_refresh_unhelpful() {
        let (url, _hits, server) = spawn_token_server(rotating_handler()).await;
        let am = grok_manager(
            Some(&url),
            vec![make_grok_account("grok-1", "at-1", "rt-1", now_ms() - 1000)],
        );
        let id = am.list_all_accounts()[0].id;
        am.mark_refresh_unhelpful(id);
        assert!(am.ensure_token_fresh(id, false).await.unwrap().is_some());
        assert!(!am.is_refresh_unhelpful(id));
        server.abort();
    }

    #[test]
    fn b6_recover_soonest_never_revives_an_agy_account_its_group_block_still_holds() {
        let (am, ids) = agy_pool(1);
        am.block_agy_group(ids[0], "gemini", HOUR);
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0].quota.resets_at = Some(iso_from_ms(now_ms() - 1_000));
        }
        assert!(am.get_active_account(None, Some("gemini-3-pro")).is_none());
    }

    #[test]
    fn sync_from_disk_renaming_uuidless_account_preserves_live_id_quota_usage_manual_and_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamgateway.json");
        let raw = r#"{
            "provider": "gateway",
            "proxy": { "port": 3461, "apiKey": "tc-test-key-0123456789abcdef" },
            "accounts": [
                { "name": "opengateway-1", "type": "apikey", "apiKey": "sk-gw-1", "priority": 2, "enabled": true },
                { "name": "opengateway-2", "type": "apikey", "apiKey": "sk-gw-2", "enabled": true }
            ]
        }"#;
        std::fs::write(&path, raw).unwrap();

        let cfg = crate::config::load_config(&path).unwrap().unwrap();
        let am = AccountManager::from_config(&cfg);
        let orig_live_id = am.list_all_accounts()[0].id;
        {
            let mut st = am.state.lock().unwrap();
            st.accounts[0].quota.unified5h = Some(0.42);
            st.accounts[0].quota.unified7d = Some(0.19);
            st.accounts[0].usage.total_requests = 17;
            st.accounts[0].usage.total_input_tokens = 1234;
        }
        assert!(am.use_account("opengateway-1").ok);

        // Rename only the display name on disk, keeping the persisted account id intact.
        let mut disk_val: serde_json::Value =
            crate::config::parse_json_text(&std::fs::read_to_string(&path).unwrap()).unwrap();
        disk_val["accounts"][0]["name"] = serde_json::json!("gw-prod");
        std::fs::write(&path, serde_json::to_string_pretty(&disk_val).unwrap()).unwrap();

        let renamed_cfg = crate::config::load_config(&path).unwrap().unwrap();
        let added = am.sync_accounts_from_disk(&renamed_cfg);
        assert_eq!(added, 0, "renaming an existing account must not add a new account");

        let st = am.state.lock().unwrap();
        assert_eq!(st.accounts.len(), 2);
        assert_eq!(st.accounts[0].id, orig_live_id, "LiveAccount.id must stay identical");
        assert_eq!(st.accounts[0].name, "gw-prod");
        assert_eq!(st.accounts[0].quota.unified5h, Some(0.42));
        assert_eq!(st.accounts[0].quota.unified7d, Some(0.19));
        assert_eq!(st.accounts[0].usage.total_requests, 17);
        assert_eq!(st.accounts[0].usage.total_input_tokens, 1234);
        assert_eq!(st.accounts[0].priority, Some(2));
        assert!(st.accounts[0].enabled);
        assert_eq!(st.manual_account_id, Some(orig_live_id), "manual lock must survive rename");
    }

    #[test]
    fn quota_snapshot_restores_usage_current_and_manual_after_rename_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teamgateway-restart.json");
        let raw = r#"{
            "provider": "gateway",
            "proxy": { "port": 3461, "apiKey": "tc-test-key-0123456789abcdef" },
            "accounts": [
                { "name": "api-a", "type": "apikey", "apiKey": "sk-a" },
                { "name": "api-b", "type": "apikey", "apiKey": "sk-b" }
            ]
        }"#;
        std::fs::write(&path, raw).unwrap();

        let cfg = crate::config::load_config(&path).unwrap().unwrap();
        let am1 = AccountManager::from_config(&cfg);
        {
            let mut st = am1.state.lock().unwrap();
            st.accounts[1].quota.unified5h = Some(0.55);
            st.accounts[1].quota.unified7d = Some(0.31);
            st.accounts[1].usage.total_requests = 29;
            st.accounts[1].usage.total_output_tokens = 4567;
            st.current_index = 1;
        }
        assert!(am1.use_account("api-b").ok);
        let snap_json = serde_json::to_string(&am1.export_quota_snapshot(None)).unwrap();

        // Rename `api-b` on disk before restarting.
        let mut disk_val: serde_json::Value =
            crate::config::parse_json_text(&std::fs::read_to_string(&path).unwrap()).unwrap();
        disk_val["accounts"][1]["name"] = serde_json::json!("api-b-renamed");
        std::fs::write(&path, serde_json::to_string_pretty(&disk_val).unwrap()).unwrap();

        let cfg2 = crate::config::load_config(&path).unwrap().unwrap();
        let am2 = AccountManager::from_config(&cfg2);
        let snap: QuotaSnapshot = serde_json::from_str(&snap_json).unwrap();
        am2.import_quota_snapshot(&snap);

        let status = am2.get_status(true);
        assert_eq!(status["currentAccount"], "api-b-renamed");
        assert_eq!(status["manualAccount"]["name"], "api-b-renamed");
        let st = am2.state.lock().unwrap();
        assert_eq!(st.current_index, 1);
        assert_eq!(st.manual_account_id, Some(st.accounts[1].id));
        assert_eq!(st.accounts[1].quota.unified5h, Some(0.55));
        assert_eq!(st.accounts[1].quota.unified7d, Some(0.31));
        assert_eq!(st.accounts[1].usage.total_requests, 29);
        assert_eq!(st.accounts[1].usage.total_output_tokens, 4567);
    }

    #[test]
    fn sync_from_disk_identity_step1_and_step2_agree_when_ids_differ() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        let mut a = acct("anthropic", "main [cine]");
        a.id = "acc_old".to_string();
        a.account_uuid = Some("uuid-shared-1".to_string());
        cfg.accounts = vec![a];
        let am = AccountManager::from_config(&cfg);
        let orig_live_id = am.list_all_accounts()[0].id;

        // Same id with a renamed display name updates in place.
        let mut renamed = cfg.clone();
        renamed.accounts[0].name = "main-renamed".to_string();
        assert_eq!(am.sync_accounts_from_disk(&renamed), 0);
        assert_eq!(am.list_all_accounts()[0].id, orig_live_id);

        // Both sides carrying different non-empty ids are treated consistently as distinct
        // accounts by both removal (step 1) and lookup (step 2) under `id -> uuid -> name`.
        let mut replaced = renamed.clone();
        replaced.accounts[0].id = "acc_different".to_string();
        let added = am.sync_accounts_from_disk(&replaced);
        assert_eq!(added, 1);
        let st = am.state.lock().unwrap();
        assert_eq!(st.accounts.len(), 1);
        assert_ne!(st.accounts[0].id, orig_live_id);
        assert_eq!(st.accounts[0].config_id, "acc_different");
    }

    /// `[model, count, suggested]` of the `modelFailures` status rows.
    fn failure_rows(am: &AccountManager) -> Vec<Value> {
        let rows = am.get_status(true)["modelFailures"].as_array().unwrap().clone();
        rows.iter().map(|r| json!([r["model"], r["count"], r["suggested"]])).collect()
    }

    #[test]
    fn model_failures_count_suggest_the_family_and_clear_on_success() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.accounts = vec![acct("anthropic", "a")];
        let am = AccountManager::from_config(&cfg);
        for served in ["claude-opus-5-5", "claude-opus-5-6[1m]", "claude-sonnet-5-6", "gpt-5.7-sol", "5.6"] {
            am.note_model_served(served);
        }
        for failed in ["claude-opus-4-9", "gpt-5.6-sol", "gpt-5.6", "4.1", "claude-opus-4-9"] {
            am.note_model_failure(failed, failed);
        }
        assert_eq!(
            failure_rows(&am),
            [
                json!(["claude-opus-4-9", 2, "claude-opus-5-6[1m]"]),
                json!(["4.1", 1, null]),
                json!(["gpt-5.6", 1, null]),
                json!(["gpt-5.6-sol", 1, "gpt-5.7-sol"]),
            ]
        );
        assert!(am.get_status(false).get("modelFailures").is_none(), "only for the operator");

        // A model that stopped existing is no suggestion any more; one that serves is no failure.
        am.note_model_failure("claude-opus-5-6", "claude-opus-5-6");
        am.note_model_served("gpt-5.6-sol");
        assert_eq!(
            failure_rows(&am)[..2],
            [json!(["claude-opus-5-6", 1, "claude-opus-5-5"]), json!(["claude-opus-4-9", 2, "claude-opus-5-5"])]
        );
        assert_eq!(failure_rows(&am).len(), 4);
    }

    #[test]
    fn model_failures_keep_only_model_names_a_few_and_for_a_day() {
        let mut log = ModelLog::default();
        let now = now_ms();
        let token = format!("sk-ant-oat01-{}", "a".repeat(40));
        for text in ["", "두 낱말", "a b", "claude\nopus", "claude-{x}", &"x".repeat(129), &token] {
            log.note_failure(text, text, false, now);
            log.note_failure("claude-opus-4-9", text, false, now);
            log.note_served(text);
        }
        assert!(log.failures.is_empty() && log.served.is_empty());

        log.note_failure("claude-old-1", "claude-old-1", false, now - MODEL_FAILURE_TTL_MS);
        log.note_failure("claude-new-1", "claude-new-1", false, now - MODEL_FAILURE_TTL_MS + 1);
        let rows = log.status(None, now);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["model"], "claude-new-1");
        assert_eq!(rows[0]["lastAt"], iso_from_ms(now - MODEL_FAILURE_TTL_MS + 1));

        for i in 0..MODELS_SERVED_MAX + 5 {
            log.note_failure(&format!("x/f-{i}"), &format!("x/f-{i}"), false, now);
            log.note_served(&format!("y/s-{i}"));
        }
        assert_eq!((log.failures.len(), log.served.len()), (MODEL_FAILURES_MAX, MODELS_SERVED_MAX));
        assert_eq!(log.failures[0].model, format!("x/f-{}", MODELS_SERVED_MAX + 5 - MODEL_FAILURES_MAX));
        assert_eq!(log.served[0], "y/s-5");
    }

    #[test]
    fn model_failures_follow_the_configured_fallbacks() {
        let mut cfg = TeamProxyConfig::create_default(PoolKind::Anthropic);
        cfg.accounts = vec![acct("anthropic", "a")];
        let am = AccountManager::from_config(&cfg);
        let set = |pairs: &[(&str, &str)]| {
            let mut disk = cfg.clone();
            let map = pairs.iter().map(|(from, to)| (from.to_string(), vec![to.to_string()]));
            disk.model_fallbacks = Some(map.collect());
            am.sync_accounts_from_disk(&disk);
        };
        am.note_model_failure("claude-opus-4-1[1m]", "claude-opus-4-1[1m]");
        assert_eq!(failure_rows(&am).len(), 1);
        set(&[("claude-opus-4-1", "claude-opus-4-5")]);
        assert!(failure_rows(&am).is_empty(), "led on to another model");

        // That other model is refused too: its own fallback would not help the caller of 4-1.
        am.note_model_failure("claude-opus-4-5", "claude-opus-4-1");
        assert_eq!(failure_rows(&am), [json!(["claude-opus-4-5", 1, null])]);
        set(&[("claude-opus-4-1", "claude-opus-4-5"), ("claude-opus-4-5", "claude-opus-5-6")]);
        assert_eq!(failure_rows(&am), [json!(["claude-opus-4-5", 1, null])]);
        set(&[("claude-opus-4-1", "claude-opus-5-6")]);
        assert!(failure_rows(&am).is_empty(), "4-1 no longer leads to 4-5");
    }
}
