//! Core `AccountManager`: use-or-lose selection, concurrency slots + overflow queue,
//! Codex single-active-account drain, manual switchover, 401 evidence rule + circuit breaker,
//! quota tracking (Anthropic/Ultra/7d_oi/Codex/Agy/Grok/Cursor), reset-credit ledger,
//! coalesced OAuth token refresh, and quota snapshot persistence.

use crate::codex_reset_credits::{
    is_codex_reset_credit_pending, parse_codex_reset_credits_available,
    within_codex_reset_credit_grace, CodexResetCreditsConfig, ResetCreditOutcome,
};
use crate::config::{
    disk_is_staler, is_token_expiring_soon, normalize_expires_at, now_ms, same_account_identity,
    AccountConfig, PoolKind, TeamProxyConfig,
};
use crate::providers::agy::{
    agy_model_group, refresh_agy_access_token, AgyGroupQuota, AgyGroups, AgyWindow,
};
use crate::providers::anthropic::{model_quota_label, refresh_access_token};
use crate::providers::codex::refresh_codex_access_token;
use crate::providers::cursor::CursorUsage;
use crate::providers::gateway::GatewayCreditInfo;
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tracing::{error, info};

pub const QUOTA_RELEASE_MARGIN: f64 = 0.01;
pub const RESTORED_WAIT_CAP_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const CODEX_SESSION_WINDOW_MINUTES: i64 = 5 * 60;
pub const CODEX_WEEKLY_WINDOW_MINUTES: i64 = 7 * 24 * 60;
pub const CODEX_MODEL_UNSUPPORTED_TTL_MS: i64 = 30 * 60 * 1000;
pub const ANTHROPIC_MODEL_NOT_FOUND_TTL_MS: i64 = 6 * 60 * 60 * 1000;
pub const REFRESH_SWEEP_RETRY_MS: i64 = 5 * 60 * 1000;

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelWeeklyWindow {
    pub utilization: Option<f64>,
    pub reset: Option<i64>,
    #[serde(default)]
    pub at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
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
    pub session_window_stated: Option<bool>,
    pub updated_at: Option<i64>,
    pub codex_usage_at: Option<i64>,
    pub codex_reset_credits: Option<i64>,
    pub codex_reset_credits_at: Option<i64>,
    pub codex_reset_credit_last_at: Option<i64>,
    pub codex_reset_credit_last_outcome: Option<String>,
    #[serde(default)]
    pub codex_reset_credits_consumed: i64,
    pub codex_reset_credit_reset_at: Option<i64>,
    #[serde(default)]
    pub model_weekly: HashMap<String, ModelWeeklyWindow>,
    pub resets_at: Option<String>,
    pub tokens_reset: Option<String>,
    pub requests_reset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_groups: Option<AgyGroups>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_quota_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_rate_limit: Option<GrokRateLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_usage: Option<CursorUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_credit: Option<GatewayCreditInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageStats {
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_requests: u64,
    pub last_used: Option<String>,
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
    pub expires_at: Option<i64>,
    pub status: AccountStatus,
    pub subscription_disabled: bool,
    pub subscription_cancellation: Option<SubscriptionCancellation>,
    pub error_reason: Option<String>,
    pub error_from_refresh: bool,
    pub error_from_usage_poll: bool,
    pub refresh_retry_at: Option<i64>,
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
    pub partial_probes: usize,
    pub mw_probes: usize,
    pub mw_probe_at: i64,
    pub remeasure_at: i64,
    pub last_fruitless_probe_at: i64,
    pub last_successful_at: Option<String>,
}

/// Snapshot returned when acquiring a concurrency slot for a request.
#[derive(Debug, Clone)]
pub struct AcquiredAccount {
    pub id: u64,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedManualAccount {
    pub name: String,
    pub account_uuid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedAccountQuota {
    pub account_uuid: Option<String>,
    pub name: String,
    pub quota: QuotaState,
    pub rate_limited_until: Option<i64>,
    pub usage: UsageStats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    pub current_account: Option<String>,
    pub manual_account: Option<SavedManualAccount>,
    pub accounts: Vec<SavedAccountQuota>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

struct ManagerState {
    next_id: u64,
    provider: PoolKind,
    accounts: Vec<LiveAccount>,
    current_index: usize,
    serving_account_id: Option<u64>,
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
}

/// One successful OAuth refresh, handed to the `on_token_refresh` hook so the server can persist
/// the rotated credential. `new_tokens` carries the credential the account now holds (a refresh
/// token the provider did not rotate is the kept previous one).
#[derive(Debug, Clone)]
pub struct TokenRefreshEvent {
    pub account_id: u64,
    pub account_uuid: Option<String>,
    pub name: String,
    pub previous_access_token: String,
    pub previous_refresh_token: Option<String>,
    pub new_tokens: RefreshedTokens,
}

pub type TokenRefreshHook = Arc<dyn Fn(TokenRefreshEvent) + Send + Sync>;

/// Thread-safe, async-capable account manager shared across proxy handlers, warmup loops, and CLI/control APIs.
#[derive(Clone)]
pub struct AccountManager {
    state: Arc<Mutex<ManagerState>>,
    refresh_locks: Arc<tokio::sync::Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>>,
    token_refresh_hook: Arc<Mutex<Option<TokenRefreshHook>>>,
    sweep_in_flight: Arc<AtomicBool>,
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
        let switch_threshold = config.effective_switch_threshold();
        let reeval_interval_ms = config.reeval_interval_ms.unwrap_or(match provider {
            PoolKind::Grok | PoolKind::Cursor => 0,
            _ => 5 * 60 * 1000,
        });
        let max_concurrent_default = config
            .max_concurrent_per_account
            .filter(|&n| n >= 1)
            .unwrap_or(3);
        let max_queue_depth = config.overflow_queue_max_depth.unwrap_or(256);
        let quota_max_age = config.quota_max_age_ms.unwrap_or(900_000) as i64;
        let quota_stale_ms = if quota_max_age > 0 {
            quota_max_age * 2
        } else {
            30 * 60 * 1000
        };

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
            })),
            refresh_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            token_refresh_hook: Arc::new(Mutex::new(None)),
            sweep_in_flight: Arc::new(AtomicBool::new(false)),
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

    pub fn pool_kind(&self) -> PoolKind {
        self.state.lock().unwrap().provider
    }

    pub fn account_count(&self) -> usize {
        self.state.lock().unwrap().accounts.len()
    }

    pub fn set_single_active_account(&self, enabled: bool) {
        self.state.lock().unwrap().single_active_account = enabled;
    }

    pub fn set_switch_threshold(&self, threshold: f64) {
        self.state.lock().unwrap().switch_threshold = threshold;
    }

    pub fn set_endpoints(&self, endpoints: RefreshEndpoints) {
        self.state.lock().unwrap().endpoints = endpoints;
    }

    pub fn total_capacity(&self) -> usize {
        let st = self.state.lock().unwrap();
        let caps: usize = st
            .accounts
            .iter()
            .map(|a| if !a.enabled { a.inflight } else { a.max_concurrent })
            .sum();
        caps + st.max_queue_depth
    }

    pub fn usable_count(&self) -> usize {
        let mut st = self.state.lock().unwrap();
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

    pub fn add_account(&self, cfg: &AccountConfig) -> u64 {
        let mut st = self.state.lock().unwrap();
        let id = st.next_id;
        st.next_id += 1;
        let idx = st.accounts.len();
        let acct = build_live_account(id, idx, cfg, st.provider, st.max_concurrent_default);
        st.accounts.push(acct);
        st.drain_waiters(now_ms());
        id
    }

    pub fn remove_account_by_index(&self, index: usize) -> bool {
        let mut st = self.state.lock().unwrap();
        if index >= st.accounts.len() {
            return false;
        }
        let removed = st.accounts.remove(index);
        for (i, a) in st.accounts.iter_mut().enumerate() {
            a.index = i;
        }
        if st.current_index >= st.accounts.len() {
            st.current_index = st.accounts.len().saturating_sub(1);
        } else if st.current_index > index {
            st.current_index -= 1;
        }
        if st.manual_account_id == Some(removed.id) {
            st.manual_account_id = None;
            info!(
                "[TeamClaude] Manual account \"{}\" released: removed — back to the automatic order",
                removed.name
            );
        }
        st.drain_waiters(now_ms());
        true
    }

    pub fn set_enabled(&self, name: &str, enabled: bool) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some(pos) = st.accounts.iter().position(|a| a.name == name) else {
            return false;
        };
        st.accounts[pos].enabled = enabled;
        let now = now_ms();
        st.drain_waiters(now);
        st.reprioritize(now);
        true
    }

    pub fn set_priority(&self, name: &str, priority: Option<i64>) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some(pos) = st.accounts.iter().position(|a| a.name == name) else {
            return false;
        };
        st.accounts[pos].priority = priority;
        st.reprioritize(now_ms());
        true
    }

    pub fn apply_startup_priority(&self) -> bool {
        let mut st = self.state.lock().unwrap();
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

    /// Manually select an account to serve without changing priority numbers or config.
    pub fn use_account(&self, name: &str) -> ManualUseOutcome {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let Some(id) = st.accounts.iter().find(|a| a.name == name).map(|a| a.id) else {
            return ManualUseOutcome {
                ok: false,
                reason: Some("removed"),
                account_name: None,
            };
        };
        if let Some(reason) = st.manual_block(id, false, now) {
            return ManualUseOutcome {
                ok: false,
                reason: Some(reason),
                account_name: Some(name.to_string()),
            };
        }
        let prev = st.manual_account_id;
        let idx = st.index_of_id(id).unwrap();
        st.manual_account_id = Some(id);
        st.current_index = idx;
        st.last_eval_at = now;
        if prev != Some(id) {
            info!(
                "[TeamClaude] Manual account \"{name}\" selected — used until it cannot serve or auto is chosen"
            );
        }
        ManualUseOutcome {
            ok: true,
            reason: None,
            account_name: Some(name.to_string()),
        }
    }

    /// Return to automatic use-or-lose ordering immediately.
    pub fn release_manual(&self) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        st.release_manual_inner("auto requested", true, now_ms())
    }

    /// Rotate active account away from the current (or failed UUID) account.
    pub fn rotate_active_account(&self, model: Option<&str>, failed_uuid: Option<&str>) -> Value {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let failed_id = match failed_uuid {
            Some(u) => st
                .accounts
                .iter()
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
        let mut st = self.state.lock().unwrap();
        let id = st.get_active_account_id(exclude, model, now_ms())?;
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
        let rx = {
            let mut st = self.state.lock().unwrap();
            let now = now_ms();
            if let Some(acct) =
                st.try_acquire(exclude, affinity_key, model, preferred_uuid, now)
            {
                return Some(acct);
            }
            if timeout_ms == 0 || st.waiters.len() >= st.max_queue_depth {
                return None;
            }
            let can_queue = match preferred_uuid {
                None => st.any_capped(exclude, model, now),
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
                tx,
            });
            rx
        };

        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(acct)) => acct,
            _ => None,
        }
    }

    /// Release a previously acquired concurrency slot and wake eligible queued waiters.
    pub fn release_account(&self, account_id: u64) {
        let mut st = self.state.lock().unwrap();
        let became_zero = if let Some(a) = st.account_by_id_mut(account_id) {
            if a.inflight > 0 {
                a.inflight -= 1;
            }
            a.inflight == 0
        } else {
            false
        };
        if became_zero && st.serving_account_id == Some(account_id) {
            st.serving_account_id = None;
        }
        st.drain_waiters(now_ms());
    }

    /// Compute the sorted selection order of account names.
    pub fn selection_order_names(&self, model: Option<&str>) -> Vec<String> {
        let st = self.state.lock().unwrap();
        let now = now_ms();
        st.selection_order_ids(model, now)
            .into_iter()
            .filter_map(|id| st.account_by_id(id).map(|a| a.name.clone()))
            .collect()
    }

    /// Compute dense priority badge rank (1 for smallest set priority, shared for ties, None if unset).
    pub fn order_rank_for(&self, account_id: u64) -> Option<usize> {
        let st = self.state.lock().unwrap();
        st.order_rank_by_id(account_id)
    }

    /// Sweep expired quota windows across all accounts.
    pub fn sweep_expired(&self) {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let ids: Vec<u64> = st.accounts.iter().map(|a| a.id).collect();
        for id in ids {
            st.is_near_quota_by_id(id, None, now);
        }
    }

    /// Fold upstream response headers into an account's quota state (Anthropic, Codex, Grok, Cursor).
    pub fn update_quota(&self, account_id: u64, headers: &HeaderMap, status: Option<u16>) {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let threshold = st.switch_threshold;
        let Some(pos) = st.index_of_id(account_id) else {
            return;
        };
        let provider = st.accounts[pos].provider;
        let is_oauth = st.accounts[pos].account_type == "oauth";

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
                if let Some(u) = rl.utilization {
                    st.accounts[pos].quota.unified5h = Some(u);
                }
                st.accounts[pos].quota.grok_rate_limit = Some(rl);
            }
            st.accounts[pos].usage.total_requests += 1;
            st.accounts[pos].usage.last_used = Some(iso_from_ms(now));
            return;
        }
        if provider == PoolKind::Cursor {
            st.accounts[pos].usage.total_requests += 1;
            st.accounts[pos].usage.last_used = Some(iso_from_ms(now));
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

        // Model-scoped weekly windows (`anthropic-ratelimit-unified-7d_<label>-{utilization,reset}`)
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
            if let Some(rest) = key.strip_prefix("anthropic-ratelimit-unified-") {
                if rest.starts_with("7d_") {
                    if let Some(label) = rest.strip_suffix("-utilization") {
                        if let Ok(v) = val.to_str().unwrap_or("").trim().parse::<f64>() {
                            if v.is_finite() {
                                let entry = q.model_weekly.entry(label.to_string()).or_default();
                                entry.utilization = hold_utilization(
                                    entry.utilization,
                                    Some(v),
                                    entry.reset,
                                    entry.reset,
                                    threshold,
                                    now,
                                );
                                entry.at = Some(now);
                            }
                        }
                    } else if let Some(label) = rest.strip_suffix("-reset") {
                        if let Ok(sec) = val.to_str().unwrap_or("").trim().parse::<i64>() {
                            let entry = q.model_weekly.entry(label.to_string()).or_default();
                            entry.reset = Some(sec * 1000);
                            entry.at = Some(now);
                        }
                    }
                }
            }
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
        st.accounts[pos].usage.total_requests += 1;
        st.accounts[pos].usage.last_used = Some(iso_from_ms(now));
    }

    /// Fold authoritative Codex `/wham/usage` payload into quota state.
    pub fn update_codex_usage(&self, account_id: u64, payload: &Value) -> bool {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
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
        applied || held_by_grace
    }

    pub fn agy_quota_at(&self, account_id: u64) -> Option<i64> {
        let st = self.state.lock().unwrap();
        st.account_by_id(account_id).and_then(|a| a.quota.agy_quota_at)
    }

    pub fn agy_group_near_limit(&self, account_id: u64, group: &str) -> bool {
        let st = self.state.lock().unwrap();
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
        let mut st = self.state.lock().unwrap();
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
        st.reprioritize_if_current_unusable(now);
        true
    }

    /// Fold an agy `retrieveUserQuotaSummary` into `quota.agyGroups` and mirror `gemini` into unified5h/7d.
    pub fn update_agy_quota(
        &self,
        account_id: u64,
        groups: AgyGroups,
        exhausted_group: Option<&str>,
    ) -> bool {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let threshold = st.switch_threshold;
        let floor = threshold - QUOTA_RELEASE_MARGIN;
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
        let prev = st.accounts[pos].quota.agy_groups.clone().unwrap_or_default();
        let merge_group = |incoming: &AgyGroupQuota, old: &AgyGroupQuota| -> AgyGroupQuota {
            let kept_block = old.blocked_until.filter(|&b| b > now);
            AgyGroupQuota {
                five_hour: AgyWindow {
                    utilization: hold_utilization(
                        old.five_hour.utilization,
                        incoming.five_hour.utilization,
                        old.five_hour.reset,
                        incoming.five_hour.reset,
                        threshold,
                        now,
                    ),
                    reset: incoming.five_hour.reset,
                },
                weekly: AgyWindow {
                    utilization: hold_utilization(
                        old.weekly.utilization,
                        incoming.weekly.utilization,
                        old.weekly.reset,
                        incoming.weekly.reset,
                        threshold,
                        now,
                    ),
                    reset: incoming.weekly.reset,
                },
                blocked_until: kept_block,
                blocked_reason: if kept_block.is_some()
                    && old.blocked_reason.as_deref() == Some("near")
                {
                    Some("near".to_string())
                } else {
                    None
                },
            }
        };
        let mut next = AgyGroups {
            gemini: merge_group(&groups.gemini, &prev.gemini),
            third_party: merge_group(&groups.third_party, &prev.third_party),
        };
        if let Some(grp_name) = exhausted_group {
            if let Some(entry) = next.get_mut(grp_name) {
                let hard_reset = [&entry.five_hour, &entry.weekly]
                    .into_iter()
                    .filter(|w| {
                        w.reset.is_some_and(|r| r > now)
                            && (w.utilization.is_none()
                                || w.utilization.is_some_and(|u| u >= threshold))
                    })
                    .filter_map(|w| w.reset)
                    .max();
                if let Some(r) = hard_reset {
                    let prev = entry.blocked_until.unwrap_or(0);
                    entry.blocked_until = Some(prev.max(r));
                    entry.blocked_reason = None;
                } else {
                    let mut near_windows: Vec<(f64, i64)> = [&entry.five_hour, &entry.weekly]
                        .into_iter()
                        .filter_map(|w| {
                            let u = w.utilization.filter(|v| v.is_finite() && *v >= floor)?;
                            let r = w.reset.filter(|&r| r > now)?;
                            Some((u, r))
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
                    }
                }
            }
        }
        for entry in [&mut next.gemini, &mut next.third_party] {
            if entry.blocked_reason.as_deref() == Some("near") {
                let still_near = [&entry.five_hour, &entry.weekly].iter().any(|w| {
                    !w.reset.is_some_and(|r| r <= now) && w.utilization.is_some_and(|u| u >= floor)
                });
                if !still_near {
                    entry.blocked_until = None;
                    entry.blocked_reason = None;
                }
            }
        }
        let q = &mut st.accounts[pos].quota;
        q.unified5h = next.gemini.five_hour.utilization;
        q.unified5h_reset = next.gemini.five_hour.reset;
        q.unified7d = next.gemini.weekly.utilization;
        q.unified7d_reset = next.gemini.weekly.reset;
        q.agy_groups = Some(next);
        q.agy_quota_at = Some(now);
        st.reprioritize_if_current_unusable(now);
        true
    }

    pub fn block_agy_group(&self, account_id: u64, group: &str, duration_ms: i64) {
        let mut st = self.state.lock().unwrap();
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
            let until = now + duration_ms;
            if prev <= now {
                entry.blocked_reason = None;
            }
            entry.blocked_until = Some(prev.max(until));
        }
        st.reprioritize_if_current_unusable(now);
    }

    pub fn agy_recovery_ms(&self, model: Option<&str>) -> Option<i64> {
        let group = agy_model_group(model)?;
        let st = self.state.lock().unwrap();
        let now = now_ms();
        let mut soonest = i64::MAX;
        for a in &st.accounts {
            if !a.enabled || a.status == AccountStatus::Error {
                continue;
            }
            if let Some(entry) = a.quota.agy_groups.as_ref().and_then(|g| g.get(group)) {
                let mut free_at = entry.blocked_until.unwrap_or(0);
                for w in [&entry.five_hour, &entry.weekly] {
                    if w.utilization.is_some_and(|u| u >= st.switch_threshold) {
                        if let Some(r) = w.reset {
                            free_at = free_at.max(r);
                        }
                    }
                }
                if free_at > now {
                    soonest = soonest.min(free_at - now);
                }
            }
        }
        (soonest < i64::MAX).then_some(soonest)
    }

    pub fn update_cursor_usage(&self, account_id: u64, usage: CursorUsage) -> bool {
        let mut st = self.state.lock().unwrap();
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
        let mut st = self.state.lock().unwrap();
        let Some(pos) = st.index_of_id(account_id) else {
            return false;
        };
        let util = credit.utilization.or_else(|| {
            match (credit.limit, credit.limit_remaining) {
                (Some(l), Some(r)) if l > 0.0 => Some((1.0 - r / l).clamp(0.0, 1.0)),
                _ => None,
            }
        });
        if let Some(u) = util {
            st.accounts[pos].quota.unified7d = Some(u);
        }
        st.accounts[pos].quota.updated_at = Some(now_ms());
        st.accounts[pos].quota.gateway_credit = Some(credit);
        true
    }

    pub fn update_usage(&self, account_id: u64, input_tokens: u64, output_tokens: u64) {
        let mut st = self.state.lock().unwrap();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.usage.total_input_tokens = a.usage.total_input_tokens.saturating_add(input_tokens);
            a.usage.total_output_tokens = a.usage.total_output_tokens.saturating_add(output_tokens);
        }
    }

    pub fn is_exhausted(&self, account_id: u64) -> bool {
        let mut st = self.state.lock().unwrap();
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
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        st.is_near_quota_by_id(account_id, None, now);
        st.is_window_near_by_id(account_id, label, now)
    }

    pub fn mark_rate_limited(&self, account_id: u64, retry_after_seconds: u64) {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        if let Some(a) = st.account_by_id_mut(account_id) {
            if a.status == AccountStatus::Error {
                return;
            }
            a.status = AccountStatus::Throttled;
            let capped_ms = (retry_after_seconds as i64 * 1000).clamp(1000, RESTORED_WAIT_CAP_MS);
            a.rate_limited_until = Some(now + capped_ms);
        }
    }

    pub fn mark_model_unsupported(&self, account_id: u64, model: &str, ttl_ms: i64) {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.unsupported_models.retain(|_, &mut until| until > now);
            a.unsupported_models.insert(model.to_string(), now + ttl_ms);
        }
    }

    pub fn mark_capacity_cooldown(&self, account_id: u64, model: &str, duration_ms: i64) {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.capacity_cooldown.insert(model.to_string(), now + duration_ms);
        }
    }

    pub fn clear_capacity_cooldown(&self, account_id: u64, model: &str) {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        if let Some(a) = st.account_by_id_mut(account_id) {
            if a.capacity_cooldown.remove(model).is_some() {
                a.capacity_recovered.insert(model.to_string(), now);
            }
        }
    }

    /// True if at least one OTHER account can serve rotation right now (circuit breaker).
    pub fn has_other_available_account(&self, account_id: u64) -> bool {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        st.has_other_available_by_id(account_id, now)
    }

    pub fn mark_authentication_error(&self, account_id: u64, reason: &str) {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        st.mark_auth_error_by_id(account_id, reason, now);
    }

    pub fn mark_account_success(&self, account_id: u64) {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let mut healed = false;
        if let Some(a) = st.account_by_id_mut(account_id) {
            if a.provider == PoolKind::Codex {
                if let Some(ref c) = a.subscription_cancellation {
                    if c.status == "ended" {
                        a.subscription_cancellation = Some(SubscriptionCancellation {
                            status: "scheduled".to_string(),
                            recorded_at: c.recorded_at.clone(),
                            ends_at: c.ends_at.clone(),
                            ended_at: None,
                            evidence: None,
                        });
                    }
                }
            }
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
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        if let Some(acc) = st.account_by_id_mut(accepted_id) {
            acc.refresh_unhelpful = false;
            acc.auth_suspect_at = None;
        }
        st.auth_unjudged_logged = false;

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
                        "[TeamClaude] \"{}\" refused (401) a request another account accepted — marked suspect",
                        st.accounts[pos].name
                    );
                }
                Some(suspect_at) if dispatched_at > suspect_at => {
                    if !st.has_other_available_by_id(refuser_id, now) {
                        error!(
                            "[TeamClaude] \"{}\" refused (401) a second accepted request, but it is the last available account — not parked (circuit breaker)",
                            st.accounts[pos].name
                        );
                        continue;
                    }
                    st.accounts[pos].auth_suspect_at = None;
                    st.mark_auth_error_by_id(refuser_id, "auth-revoked", now);
                    parked.push(refuser_id);
                }
                Some(_) => {}
            }
        }
        parked
    }

    pub fn end_if_cancellation_passed(&self, account_id: u64) -> bool {
        let mut st = self.state.lock().unwrap();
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
        let mut st = self.state.lock().unwrap();
        if let Some(a) = st.account_by_id_mut(account_id) {
            a.refresh_unhelpful = true;
        }
    }

    pub fn is_refresh_unhelpful(&self, account_id: u64) -> bool {
        let st = self.state.lock().unwrap();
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
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let Some(a) = st.account_by_id_mut(account_id) else {
            return false;
        };
        if min_interval_ms > 0 && now - a.last_usage_auth_count_at < (min_interval_ms * 9 / 10) {
            return false;
        }
        a.last_usage_auth_count_at = now;
        a.usage_auth_streak += 1;
        a.usage_auth_streak >= threshold.max(1)
    }

    /// Park a Codex account via the usage-poll watchdog, respecting the last-account circuit breaker.
    pub fn park_from_codex_usage_watchdog(&self, account_id: u64, reason: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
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
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let ids: Vec<u64> = st.accounts.iter().map(|a| a.id).collect();
        let mut cands: Vec<(i64, i64, usize, AcquiredAccount)> = Vec::new();
        for id in ids {
            let exhausted = {
                let Some(a) = st.account_by_id(id) else {
                    continue;
                };
                if a.provider != PoolKind::Codex
                    || a.account_type != "oauth"
                    || !a.enabled
                    || a.status == AccountStatus::Error
                    || a.credential.is_empty()
                {
                    continue;
                }
                let Some(credits) = a.quota.codex_reset_credits else {
                    continue;
                };
                if credits <= cfg.reserve as i64 {
                    continue;
                }
                if is_codex_reset_credit_pending(
                    a.quota.codex_reset_credit_last_outcome.as_deref(),
                    a.quota.codex_reset_credit_last_at,
                    a.quota.codex_reset_credits_at,
                    now,
                ) {
                    continue;
                }
                let last_at = a.quota.codex_reset_credit_last_at.unwrap_or(0);
                if cfg.cooldown_ms > 0 && now - last_at < cfg.cooldown_ms as i64 {
                    continue;
                }
                if let Some(m) = model {
                    if a.unsupported_models.get(m).is_some_and(|&u| u > now) {
                        continue;
                    }
                }
                a.status == AccountStatus::Throttled
                    && a.rate_limited_until.is_some_and(|u| u > now)
            };
            let is_ex = exhausted || st.is_near_quota_by_id(id, None, now);
            if !is_ex {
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

    pub fn mark_reset_credit_pending(&self, account_id: u64) {
        let mut st = self.state.lock().unwrap();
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
        let mut st = self.state.lock().unwrap();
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

    /// Coalesced single-flight OAuth token refresh per account.
    /// Returns updated `RefreshedTokens` when a refresh occurred, or `None` when already fresh.
    pub async fn ensure_token_fresh(
        &self,
        account_id: u64,
        force: bool,
    ) -> Result<Option<RefreshedTokens>, RefreshError> {
        let lock = {
            let mut map = self.refresh_locks.lock().await;
            map.entry(account_id)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        let (provider, account_type, refresh_token, expires_at, prev_cred, endpoints) = {
            let mut st = self.state.lock().unwrap();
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
            let Some(rt) = a.refresh_token.clone().filter(|s| !s.is_empty()) else {
                return Ok(None);
            };
            if !force && !is_token_expiring_soon(a.expires_at, 5 * 60 * 1000) {
                return Ok(None);
            }
            (
                a.provider,
                a.account_type.clone(),
                rt,
                a.expires_at,
                a.credential.clone(),
                st.endpoints.clone(),
            )
        };
        if account_type != "oauth" {
            return Ok(None);
        }

        let res = match provider {
            PoolKind::Anthropic => {
                refresh_access_token(&refresh_token, endpoints.anthropic_token_url.as_deref()).await
            }
            PoolKind::Codex => {
                refresh_codex_access_token(&refresh_token, endpoints.codex_token_url.as_deref())
                    .await
            }
            PoolKind::Agy => {
                refresh_agy_access_token(
                    &refresh_token,
                    endpoints.agy_client_id.as_deref(),
                    endpoints.agy_client_secret.as_deref(),
                    endpoints.agy_token_url.as_deref(),
                )
                .await
            }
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

        let mut st = self.state.lock().unwrap();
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
                    a.credential = tokens.access_token.clone();
                    if let Some(ref rt) = tokens.refresh_token {
                        a.refresh_token = Some(rt.clone());
                    }
                    a.expires_at = tokens.expires_at;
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
                    if let Some(email) = tokens.email.as_deref().filter(|s| !s.is_empty()) {
                        a.email = Some(email.to_string());
                    }
                    if a.status == AccountStatus::Error && a.error_from_refresh {
                        a.status = AccountStatus::Active;
                        a.error_from_refresh = false;
                        a.error_reason = None;
                        a.error_from_usage_poll = false;
                        healed = true;
                    }
                    a.refresh_retry_at = None;
                    event = Some(TokenRefreshEvent {
                        account_id,
                        // The identity the stored config still has (the refresh may re-key it).
                        account_uuid: previous_uuid,
                        name: a.name.clone(),
                        previous_access_token: prev_cred,
                        previous_refresh_token: Some(refresh_token),
                        new_tokens: RefreshedTokens {
                            refresh_token: a.refresh_token.clone(),
                            ..tokens.clone()
                        },
                    });
                }
                if healed {
                    st.drain_waiters(now);
                }
                drop(st);
                if let Some(event) = event {
                    let hook = self.token_refresh_hook.lock().unwrap().clone();
                    if let Some(hook) = hook {
                        hook(event);
                    }
                }
                Ok(Some(tokens))
            }
            Err(err) => {
                let expired = expires_at
                    .and_then(|e| normalize_expires_at(Some(e)))
                    .is_none_or(|e| now >= e);
                if let Some(a) = st.account_by_id_mut(account_id) {
                    a.refresh_retry_at = Some(now + REFRESH_SWEEP_RETRY_MS);
                }
                let terminal = match provider {
                    PoolKind::Codex | PoolKind::Agy | PoolKind::Grok => {
                        err.terminal_authentication || (provider == PoolKind::Agy && err.invalid_client && expired)
                    }
                    _ => expired,
                };
                if terminal {
                    st.mark_auth_error_by_id(account_id, "refresh-failed", now);
                }
                Err(err)
            }
        }
    }

    /// Background token sweep: refresh every OAuth account whose token lapsed or is about to
    /// (disabled accounts included, so their refresh chain never goes stale), plus error accounts
    /// with unknown expiry. Accounts inside their failed-refresh backoff (`refresh_retry_at`) are
    /// skipped. Single-flight: an overlapping call returns 0 at once. Returns the number of targets.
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
            let st = self.state.lock().unwrap();
            let now = now_ms();
            st.accounts
                .iter()
                .filter(|a| {
                    a.account_type == "oauth"
                        && a.refresh_token.as_deref().is_some_and(|s| !s.is_empty())
                        && a.refresh_retry_at.is_none_or(|t| now >= t)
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
        let mut st = self.state.lock().unwrap();
        let Some(a) = st.account_by_id_mut(account_id) else {
            return false;
        };
        if !a.adopt_stored_credential(disk) {
            return false;
        }
        info!("[TeamProxy] Kept newer disk credential for account \"{}\"", a.name);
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
        let st = self.state.lock().unwrap();
        st.accounts.iter().any(|a| {
            a.id == account_id
                && a.credential == access_token
                && a.refresh_token.as_deref() == refresh_token
        })
    }

    /// Apply the xAI `/v1/user` lookup: subscription tier, email, team, and (only when unset) the user id.
    pub fn update_grok_user_meta(&self, account_id: u64, user: &GrokUser) {
        let non_empty = |v: &Option<String>| v.clone().filter(|s| !s.trim().is_empty());
        let mut st = self.state.lock().unwrap();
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
    /// or overwriting newer refreshed credentials with staler disk tokens.
    pub fn sync_accounts_from_disk(&self, disk: &TeamProxyConfig) -> usize {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let mut added = 0usize;

        // 1. Remove accounts no longer on disk.
        for i in (0..st.accounts.len()).rev() {
            let uuid = st.accounts[i].account_uuid.as_deref();
            let name = st.accounts[i].name.as_str();
            let exists = disk.accounts.iter().any(|da| {
                same_account_identity(da.account_uuid.as_deref(), &da.name, uuid, name)
            });
            if !exists {
                let removed = st.accounts.remove(i);
                if st.manual_account_id == Some(removed.id) {
                    st.manual_account_id = None;
                }
            }
        }
        for (i, a) in st.accounts.iter_mut().enumerate() {
            a.index = i;
        }
        if st.current_index >= st.accounts.len() {
            st.current_index = st.accounts.len().saturating_sub(1);
        }

        // 2. Add new or update existing accounts.
        for da in &disk.accounts {
            let pos = st.accounts.iter().position(|a| {
                same_account_identity(
                    a.account_uuid.as_deref(),
                    &a.name,
                    da.account_uuid.as_deref(),
                    &da.name,
                )
            });
            let Some(pos) = pos else {
                let id = st.next_id;
                st.next_id += 1;
                let idx = st.accounts.len();
                let acct = build_live_account(id, idx, da, st.provider, st.max_concurrent_default);
                st.accounts.push(acct);
                added += 1;
                continue;
            };

            let a = &mut st.accounts[pos];
            a.name = da.name.clone();
            a.enabled = da.enabled != Some(false);
            a.priority = da.priority;
            if let Some(ref pt) = da.plan_type {
                a.plan_type = Some(pt.clone());
            }
            if let Some(ref pid) = da.project_id {
                a.project_id = Some(pid.clone());
            }
            if let Some(ref em) = da.email {
                a.email = Some(em.clone());
            }
            if let Some(ref tid) = da.team_id {
                a.team_id = Some(tid.clone());
            }
            if da.gateway_preset.is_some() {
                a.gateway_preset = da.gateway_preset.clone();
            }
            if da.base_url.is_some() {
                a.base_url = da.base_url.clone();
            }
            if da.default_model.is_some() {
                a.default_model = da.default_model.clone();
            }
            if da.http_referer.is_some() {
                a.http_referer = da.http_referer.clone();
            }
            if da.x_title.is_some() {
                a.x_title = da.x_title.clone();
            }
            if a.provider == PoolKind::Codex {
                let norm = normalize_subscription_cancellation(da.subscription_cancellation.as_ref());
                a.subscription_cancellation = norm.clone();
                if norm.as_ref().is_some_and(|c| c.status == "ended") {
                    a.status = AccountStatus::Error;
                    a.error_reason = Some("subscription-ended".to_string());
                } else if a.error_reason.as_deref() == Some("subscription-ended") {
                    a.status = AccountStatus::Active;
                    a.error_reason = None;
                }
            }
            if a.provider == PoolKind::Anthropic {
                let lapsed = da.subscription_disabled == Some(true);
                a.subscription_disabled = lapsed;
                if lapsed {
                    a.status = AccountStatus::Error;
                    a.error_reason = Some("subscription-disabled".to_string());
                } else if a.error_reason.as_deref() == Some("subscription-disabled") {
                    a.status = AccountStatus::Active;
                    a.error_reason = None;
                }
            }

            // Update credentials unless disk is strictly staler.
            if da.account_type == "oauth" {
                a.adopt_stored_credential(da);
            } else if da.account_type == "apikey" {
                if let Some(ref key) = da.api_key {
                    if a.credential != *key {
                        a.credential = key.clone();
                        if a.status == AccountStatus::Error {
                            a.status = AccountStatus::Active;
                            a.error_reason = None;
                        }
                    }
                }
            }
        }

        // Adopt agy OAuth client cached on disk if empty in memory.
        if let (Some(cid), Some(csec)) = (&disk.agy_oauth_client_id, &disk.agy_oauth_client_secret) {
            if st.endpoints.agy_client_id.is_none() || st.endpoints.agy_client_secret.is_none() {
                st.endpoints.agy_client_id = Some(cid.clone());
                st.endpoints.agy_client_secret = Some(csec.clone());
            }
        }

        st.drain_waiters(now);
        st.reprioritize(now);
        added
    }

    /// Export credential-free quota & manual pick snapshot for `<config>.quota.json`.
    pub fn export_quota_snapshot(&self, probe_template: Option<Value>) -> QuotaSnapshot {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let manual = st.manual_now(now).and_then(|id| {
            st.account_by_id(id).map(|a| SavedManualAccount {
                name: a.name.clone(),
                account_uuid: a.account_uuid.clone(),
            })
        });
        let current_account = st.accounts.get(st.current_index).map(|a| a.name.clone());
        let accounts = st
            .accounts
            .iter()
            .map(|a| {
                let mut q = a.quota.clone();
                q.model_weekly.clear();
                q.unified_status = None;
                SavedAccountQuota {
                    account_uuid: a.account_uuid.clone(),
                    name: a.name.clone(),
                    quota: q,
                    rate_limited_until: a.rate_limited_until,
                    usage: a.usage.clone(),
                }
            })
            .collect();
        QuotaSnapshot {
            current_account,
            manual_account: manual,
            accounts,
            probe_template,
        }
    }

    /// Restore a saved quota snapshot safely (never restoring error parks, unifiedStatus, or modelWeekly).
    pub fn import_quota_snapshot(&self, snap: &QuotaSnapshot) {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        for s in &snap.accounts {
            let pos = match s.account_uuid.as_deref().filter(|u| !u.is_empty()) {
                Some(u) => st
                    .accounts
                    .iter()
                    .position(|a| a.account_uuid.as_deref() == Some(u)),
                None => st.accounts.iter().position(|a| a.name == s.name),
            };
            let Some(pos) = pos else { continue };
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
            if let Some(ref mut agy) = q.agy_groups {
                for g in [&mut agy.gemini, &mut agy.third_party] {
                    if let Some(b) = g.blocked_until {
                        g.blocked_until = Some(b.min(now + RESTORED_WAIT_CAP_MS));
                    }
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
        if let Some(ref cur_name) = snap.current_account {
            if let Some(pos) = st.accounts.iter().position(|a| a.name == *cur_name) {
                st.current_index = pos;
            }
        }
        if let Some(ref saved_manual) = snap.manual_account {
            let id = match saved_manual.account_uuid.as_deref().filter(|u| !u.is_empty()) {
                Some(u) => st
                    .accounts
                    .iter()
                    .find(|a| a.account_uuid.as_deref() == Some(u))
                    .map(|a| a.id),
                None => st
                    .accounts
                    .iter()
                    .find(|a| a.name == saved_manual.name)
                    .map(|a| a.id),
            };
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
        let st = self.state.lock().unwrap();
        st.accounts
            .iter()
            .filter(|a| a.enabled && a.status != AccountStatus::Error)
            .map(AcquiredAccount::from)
            .collect()
    }

    /// Return all accounts (for `R` reload / forced re-measure).
    pub fn list_all_accounts(&self) -> Vec<AcquiredAccount> {
        let st = self.state.lock().unwrap();
        st.accounts.iter().map(AcquiredAccount::from).collect()
    }

    /// Ids of accounts that are enabled and not parked in the error state.
    pub fn enabled_non_error_account_ids(&self) -> HashSet<u64> {
        let st = self.state.lock().unwrap();
        st.accounts
            .iter()
            .filter(|a| a.enabled && a.status != AccountStatus::Error)
            .map(|a| a.id)
            .collect()
    }

    /// Return credential-free status JSON (matching `AccountManager.getStatus` contract).
    pub fn get_status(&self, include_identity: bool) -> Value {
        let mut st = self.state.lock().unwrap();
        let now = now_ms();
        let manual_id = st.manual_now(now);
        let order_ids = st.selection_order_ids(None, now);
        let order_map: HashMap<u64, usize> = order_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, i + 1))
            .collect();

        let ids: Vec<u64> = st.accounts.iter().map(|a| a.id).collect();
        let mut usable_flags = Vec::with_capacity(ids.len());
        for &id in &ids {
            usable_flags.push(st.is_usable_now_by_id(id, now));
        }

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
                obj.insert("quota".to_string(), json!(a.quota));
                obj.insert("usage".to_string(), json!(a.usage));
                obj.insert("inflight".to_string(), json!(a.inflight));
                obj.insert("maxConcurrent".to_string(), json!(a.max_concurrent));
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
                Value::Object(obj)
            })
            .collect();

        let usable_count = usable_flags.iter().filter(|&&u| u).count();
        let total_count = accounts_json.len();
        let mut root = serde_json::Map::new();
        if include_identity {
            let cur_idx = manual_id
                .and_then(|mid| st.index_of_id(mid))
                .filter(|&idx| usable_flags.get(idx).copied().unwrap_or(false))
                .or_else(|| {
                    usable_flags
                        .get(st.current_index)
                        .copied()
                        .unwrap_or(false)
                        .then_some(st.current_index)
                })
                .or_else(|| {
                    order_ids
                        .iter()
                        .filter_map(|&id| st.index_of_id(id))
                        .find(|&idx| usable_flags.get(idx).copied().unwrap_or(false))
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
            let manual_val = manual_id.and_then(|mid| {
                st.account_by_id(mid)
                    .map(|a| json!({ "name": a.name, "n": a.index + 1 }))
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
    pub fn soonest_recovery_ms(&self, model: Option<&str>) -> Option<(i64, Option<String>)> {
        let st = self.state.lock().unwrap();
        let now = now_ms();
        let mut best_ms = i64::MAX;
        let mut best_plan: Option<String> = None;
        for a in &st.accounts {
            if !a.enabled || a.status == AccountStatus::Error {
                continue;
            }
            let mut candidate = i64::MAX;
            if let Some(u) = a.rate_limited_until.filter(|&t| t > now) {
                candidate = candidate.min(u - now);
            }
            if let Some(r) = a.quota.unified5h_reset.filter(|&t| t > now) {
                if a.quota.unified5h.is_some_and(|u| u >= st.switch_threshold) {
                    candidate = candidate.min(r - now);
                }
            }
            if let Some(r) = a.quota.unified7d_reset.filter(|&t| t > now) {
                if a.quota.unified7d.is_some_and(|u| u >= st.switch_threshold) {
                    candidate = candidate.min(r - now);
                }
            }
            if let Some(m) = model {
                if let Some(&u) = a.unsupported_models.get(m).filter(|&&t| t > now) {
                    candidate = candidate.min(u - now);
                }
            }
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
        expires_at: normalize_expires_at(acct.expires_at),
        status,
        subscription_disabled: org_disabled,
        subscription_cancellation: sub_cancel,
        error_reason,
        error_from_refresh: false,
        error_from_usage_poll: false,
        refresh_retry_at: None,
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
        partial_probes: 0,
        mw_probes: 0,
        mw_probe_at: 0,
        remeasure_at: 0,
        last_fruitless_probe_at: 0,
        last_successful_at: None,
    }
}

impl LiveAccount {
    /// Take a stored (disk) OAuth credential unless it is unchanged or strictly staler than the
    /// live one. A new credential clears auth-failure evidence and the refresh backoff, and heals
    /// an error state other than `subscription-ended`. Returns true when the credential was taken.
    fn adopt_stored_credential(&mut self, da: &AccountConfig) -> bool {
        let Some(tok) = da.access_token.as_deref().filter(|s| !s.is_empty()) else {
            return false;
        };
        let changed = self.credential != tok || self.refresh_token != da.refresh_token;
        if !changed || disk_is_staler(da.expires_at, self.expires_at) {
            return false;
        }
        self.credential = tok.to_string();
        if let Some(ref rt) = da.refresh_token {
            self.refresh_token = Some(rt.clone());
        }
        self.expires_at = normalize_expires_at(da.expires_at);
        if self.status == AccountStatus::Error
            && self.error_reason.as_deref() != Some("subscription-ended")
        {
            self.status = AccountStatus::Active;
            self.error_reason = None;
            self.error_from_refresh = false;
            self.error_from_usage_poll = false;
        }
        self.auth_suspect_at = None;
        self.refresh_unhelpful = false;
        self.usage_auth_streak = 0;
        self.refresh_retry_at = None;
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
        if matches!(a.provider, PoolKind::Agy | PoolKind::Grok | PoolKind::Cursor) {
            return true;
        }
        let q = &a.quota;
        q.unified5h.is_some()
            || q.unified7d.is_some()
            || q.tokens_limit.is_some()
            || q.requests_limit.is_some()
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

    fn is_available_by_id(&mut self, id: u64, model: Option<&str>, now: i64) -> bool {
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
            || self.is_capacity_cooling_active(a, None, now)
        {
            return false;
        }
        let agy_model = (a.provider == PoolKind::Agy).then_some("gemini");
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
            info!("[TeamClaude] Manual account \"{n}\" released: {why} — back to the automatic order");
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

    fn is_warmup_target(&mut self, id: u64, model: Option<&str>, now: i64) -> bool {
        if !self.is_available_by_id(id, model, now) {
            return false;
        }
        let Some(a) = self.account_by_id(id) else {
            return false;
        };
        !self.is_measured(a) && a.warmup_tries < self.max_warmup_tries
    }

    fn next_warmup(&mut self, model: Option<&str>, now: i64) -> Option<u64> {
        let n = self.accounts.len();
        for i in 0..n {
            let idx = (self.warmup_cursor + i) % n;
            let id = self.accounts[idx].id;
            if self.is_warmup_target(id, model, now) {
                self.warmup_cursor = idx + 1;
                self.accounts[idx].warmup_tries += 1;
                return Some(id);
            }
        }
        None
    }

    fn recover_soonest(&mut self, model: Option<&str>, now: i64) -> Option<u64> {
        let mut soonest_id = None;
        let mut soonest_time = i64::MAX;
        for a in &self.accounts {
            if !a.enabled || a.status == AccountStatus::Error {
                continue;
            }
            if self.is_capacity_cooling(a, model, now) {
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
        eligible_ids.sort_by(|&ia, &ib| {
            let a = self.account_by_id(ia).unwrap();
            let b = self.account_by_id(ib).unwrap();
            self.selection_compare(a, b, model, now)
        });
        let top = self.account_by_id(eligible_ids[0]).unwrap();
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
        now: i64,
    ) -> Option<u64> {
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
        if let Some(wid) = self.next_warmup(model, now) {
            if let Some(idx) = self.index_of_id(wid) {
                self.current_index = idx;
            }
            return Some(wid);
        }

        let current_id = self.accounts.get(self.current_index).map(|a| a.id);
        let current_ok = current_id.is_some_and(|cid| self.is_available_by_id(cid, model, now));
        if !current_ok {
            let best = self.select_best(None, model, now);
            let keep_current_sticky = model.is_some()
                && current_id.is_some_and(|cid| {
                    let is_agy = self
                        .account_by_id(cid)
                        .is_some_and(|a| a.provider == PoolKind::Agy);
                    if is_agy {
                        agy_model_group(model) != Some("gemini")
                            && self.is_available_by_id(cid, Some("gemini"), now)
                    } else {
                        self.is_available_by_id(cid, None, now)
                    }
                });
            if keep_current_sticky {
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

    fn any_capped(&mut self, exclude: Option<&HashSet<u64>>, model: Option<&str>, now: i64) -> bool {
        let ids: Vec<u64> = self.accounts.iter().map(|a| a.id).collect();
        for id in ids {
            if exclude.is_some_and(|e| e.contains(&id)) {
                continue;
            }
            if self.is_available_by_id(id, model, now) && !self.has_capacity_by_id(id) {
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
        now: i64,
    ) -> Option<AcquiredAccount> {
        if self.single_active_account {
            self.manual_now(now);
            let serving_busy_id = self.serving_account_id.filter(|&sid| {
                self.account_by_id(sid).is_some_and(|a| a.inflight > 0)
            });
            let cur_id = self.accounts.get(self.current_index).map(|a| a.id);
            let chosen_id = if let Some(sid) = serving_busy_id {
                Some(sid)
            } else if let Some(uuid) = preferred_uuid {
                self.accounts
                    .iter()
                    .find(|a| a.account_uuid.as_deref() == Some(uuid))
                    .map(|a| a.id)
            } else if let Some(cid) = cur_id {
                if self.is_available_by_id(cid, model, now)
                    && !exclude.is_some_and(|e| e.contains(&cid))
                {
                    Some(cid)
                } else {
                    self.select_best(exclude, model, now)
                }
            } else {
                self.select_best(exclude, model, now)
            }?;

            if !self.is_available_by_id(chosen_id, model, now)
                || exclude.is_some_and(|e| e.contains(&chosen_id))
                || !self.has_capacity_by_id(chosen_id)
            {
                return None;
            }
            if let Some(uuid) = preferred_uuid {
                if self.account_by_id(chosen_id)?.account_uuid.as_deref() != Some(uuid) {
                    return None;
                }
            }
            let idx = self.index_of_id(chosen_id)?;
            self.serving_account_id = Some(chosen_id);
            self.current_index = idx;
            self.accounts[idx].inflight += 1;
            return Some(AcquiredAccount::from(&self.accounts[idx]));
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
                self.affinity.insert(key.to_string(), pid);
            }
            return Some(AcquiredAccount::from(&self.accounts[idx]));
        }

        // Soft connection/session affinity (deferred until cold-start warmup finishes)
        let ids_snapshot: Vec<u64> = self.accounts.iter().map(|a| a.id).collect();
        let any_warmup = ids_snapshot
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
                    if let Some(primary_id) = self.get_active_account_id(None, model, now) {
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
                            self.affinity.insert(key.to_string(), primary_id);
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
            self.get_active_account_id(None, model, now)
        } else {
            self.get_active_account_id(Some(&eff), model, now)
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
                self.affinity.insert(key.to_string(), chosen_id);
            }
        }
        Some(AcquiredAccount::from(&self.accounts[idx]))
    }

    fn drain_waiters(&mut self, now: i64) {
        let mut remaining = VecDeque::new();
        while let Some(waiter) = self.waiters.pop_front() {
            if waiter.tx.is_closed() {
                continue;
            }
            let ex = (!waiter.exclude.is_empty()).then_some(&waiter.exclude);
            if let Some(acct) = self.try_acquire(
                ex,
                waiter.affinity_key.as_deref(),
                waiter.model.as_deref(),
                waiter.preferred_uuid.as_deref(),
                now,
            ) {
                let id = acct.id;
                if waiter.tx.send(Some(acct)).is_err() {
                    if let Some(a) = self.account_by_id_mut(id) {
                        a.inflight = a.inflight.saturating_sub(1);
                    }
                }
                continue;
            }
            let can_wait = match waiter.preferred_uuid.as_deref() {
                None => self.any_capped(ex, waiter.model.as_deref(), now),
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
                remaining.push_back(waiter);
            }
        }
        self.waiters = remaining;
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
        let ids: Vec<u64> = self
            .accounts
            .iter()
            .filter(|a| a.id != account_id)
            .map(|a| a.id)
            .collect();
        ids.into_iter().any(|id| self.is_available_by_id(id, None, now))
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
                    a.subscription_cancellation = Some(SubscriptionCancellation {
                        status: "ended".to_string(),
                        recorded_at: c.recorded_at,
                        ends_at: c.ends_at,
                        ended_at: Some(iso_from_ms(now)),
                        evidence: Some("auth-failure-after-cancellation".to_string()),
                    });
                    a.status = AccountStatus::Error;
                    a.error_reason = Some("subscription-ended".to_string());
                    a.error_from_refresh = false;
                    return;
                }
            }
        }
        a.status = AccountStatus::Error;
        a.error_reason = Some(reason.to_string());
        a.error_from_refresh = reason == "refresh-failed";
        a.error_from_usage_poll = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            },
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
}
