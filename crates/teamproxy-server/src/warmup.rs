//! Active warmup probe templates (2-slot: window/plain), Fable model swap,
//! periodic quota polling across all pools, OAuth token refresh sweep, and `.quota.json` persistence.

use futures_util::future::{BoxFuture, FutureExt, Shared};
use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use teamproxy_core::account_manager::{
    AccountManager, AcquiredAccount, QuotaSnapshot, QuotaState, ANTHROPIC_MODEL_NOT_FOUND_TTL_MS,
    REFRESH_SWEEP_RETRY_MS,
};
use teamproxy_core::byok::CLAUDE_CODE_SYSTEM_MARKER;
use teamproxy_core::config::{
    get_quota_cache_path, now_ms, redact_log_line, PoolKind, TeamProxyConfig,
};
use teamproxy_core::providers::agy::fetch_agy_quota_summary;
use teamproxy_core::providers::anthropic::{
    fetch_anthropic_usage, is_anthropic_model_not_found, parse_anthropic_usage_headers,
    resolve_anthropic_usage_url, AnthropicUsageOutcome, DEFAULT_MODEL_WEEKLY_PROBE_MODEL,
};
use teamproxy_core::providers::codex::{fetch_codex_usage, CodexUsagePollResult};
use teamproxy_core::providers::cursor::fetch_cursor_usage;
use teamproxy_core::providers::gateway::{
    fetch_openrouter_key_quota, is_openrouter_target, resolve_account_base_url,
};
use teamproxy_core::providers::grok::fetch_grok_user;
use teamproxy_core::tls::build_http_client;
use tokio::sync::watch;
use tracing::warn;

/// How many accounts one quota pass measures at once.
const POLL_CONCURRENCY: usize = 8;
/// A warmup probe (`max_tokens: 1`) is bounded like the original (`WARMUP_PROBE_TIMEOUT_MS`).
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// The usage report is asked at most once a minute per account unless forced (R / reload).
const ANTHROPIC_USAGE_MIN_INTERVAL_MS: i64 = 60_000;
/// Same "expiring soon" window as `isTokenExpiringSoon` — background work never refreshes a token.
const TOKEN_EXPIRY_SKEW_MS: i64 = 5 * 60 * 1000;
/// 403 from the usage report is deterministic: wait an hour (plus jitter).
const ANTHROPIC_USAGE_FORBIDDEN_BACKOFF_MS: i64 = 3_600_000;
/// Machines sharing tokens must not retry the usage report in lockstep.
const ANTHROPIC_USAGE_JITTER_MS: i64 = 60_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeTemplate {
    pub model: String,
    pub version: String,
    pub beta: Option<String>,
    pub system: Option<Value>,
    #[serde(default)]
    pub elicits_model_weekly: bool,
    #[serde(default)]
    pub provisional: bool,
}

type QuotaReload = Shared<BoxFuture<'static, Value>>;

#[derive(Default)]
struct WarmupInner {
    window_template: Option<ProbeTemplate>,
    plain_template: Option<ProbeTemplate>,
    anthropic_usage_backoff: HashMap<u64, i64>,
    /// Account → fingerprint of the credential that lacks `user:profile` (never the credential itself).
    anthropic_usage_scopeless: HashMap<u64, u64>,
    anthropic_usage_checked_at: HashMap<u64, i64>,
    anthropic_usage_inflight: HashSet<u64>,
    latest_agy_ua: Option<String>,
    latest_grok_ver: Option<String>,
    agy_refreshing: HashSet<u64>,
    agy_pending_exhausted: HashMap<u64, HashSet<String>>,
    /// Last self-heal attempt per `auth-revoked` Agy account (paces the retries).
    agy_heal_attempt_at: HashMap<u64, i64>,
    /// Codex/Cursor active fast lane: single-flight set and attempt pacing per account.
    usage_refreshing: HashSet<u64>,
    usage_attempt_at: HashMap<u64, i64>,
    /// The running forced quota pass (R / reload) that a later caller joins.
    quota_reload: Option<(u64, QuotaReload)>,
    quota_reload_seq: u64,
}

struct AgyRefreshGuard {
    inner: Arc<Mutex<WarmupInner>>,
    account_id: u64,
    armed: bool,
}

impl AgyRefreshGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AgyRefreshGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(mut inner) = self.inner.lock() {
                inner.agy_refreshing.remove(&self.account_id);
                inner.agy_pending_exhausted.remove(&self.account_id);
            }
        }
    }
}

/// Removes an account from a per-account single-flight set when the work ends (or is dropped).
struct InflightGuard {
    inner: Arc<Mutex<WarmupInner>>,
    account_id: u64,
    pick: fn(&mut WarmupInner) -> &mut HashSet<u64>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            (self.pick)(&mut inner).remove(&self.account_id);
        }
    }
}

/// Owned by a running forced quota pass: frees its single-flight slot when the pass ends —
/// including a panic or a cancelled task — unless a newer pass already took the slot.
struct QuotaReloadSlot {
    inner: Arc<Mutex<WarmupInner>>,
    seq: u64,
}

impl Drop for QuotaReloadSlot {
    fn drop(&mut self) {
        let finished = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.quota_reload.as_ref().is_some_and(|(s, _)| *s == self.seq) {
                inner.quota_reload.take()
            } else {
                None
            }
        };
        // Dropped after the lock is released: it may be the last handle to the pass future.
        drop(finished);
    }
}

/// Coalescing `.quota.json` writer: serialization and the file write run on the blocking pool,
/// one at a time, and a snapshot superseded by a newer one before it got its turn is skipped.
#[derive(Default)]
struct SnapshotWriter {
    latest: AtomicU64,
    write_lock: Mutex<()>,
}

struct SnapshotJob {
    writer: Arc<SnapshotWriter>,
    seq: u64,
    path: PathBuf,
    snap: QuotaSnapshot,
    /// `PoolKind::display_title` of the pool, for the failure warning.
    pool_title: &'static str,
}

impl SnapshotJob {
    fn write(self) {
        let _turn = self.writer.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.writer.latest.load(Ordering::SeqCst) != self.seq {
            return;
        }
        let written = serde_json::to_string_pretty(&self.snap)
            .map_err(|e| e.to_string())
            .and_then(|mut text| {
                text.push('\n');
                teamproxy_platform::write_atomic_file(&self.path, text.as_bytes(), true)
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            warn!(
                "[{}] quota snapshot {} not saved: {}",
                self.pool_title,
                self.path.display(),
                redact_log_line(&e)
            );
        }
    }
}

/// The parts of an account's live state that `AcquiredAccount` does not carry (read from one
/// `get_status` per pass, so a whole fleet costs one lock).
#[derive(Debug, Clone, Default)]
struct AccountView {
    status: String,
    error_reason: Option<String>,
    inflight: u64,
    updated_at: Option<i64>,
}

impl AccountView {
    fn is_error(&self) -> bool {
        self.status == "error"
    }

    fn subscription_disabled(&self) -> bool {
        self.is_error() && self.error_reason.as_deref() == Some("subscription-disabled")
    }
}

struct AccountViews {
    by_id: HashMap<String, AccountView>,
    by_name: HashMap<String, AccountView>,
}

impl AccountViews {
    fn get_for(&self, acct: &AcquiredAccount) -> AccountView {
        if !acct.config_id.is_empty() {
            if let Some(view) = self.by_id.get(&acct.config_id) {
                return view.clone();
            }
        }
        self.get(&acct.name)
    }

    fn get(&self, key: &str) -> AccountView {
        self.by_id
            .get(key)
            .or_else(|| self.by_name.get(key))
            .cloned()
            .unwrap_or_default()
    }
}

fn credential_fingerprint(credential: &str) -> u64 {
    let mut h = DefaultHasher::new();
    credential.hash(&mut h);
    h.finish()
}

fn token_expiring_soon(expires_at: Option<i64>, now: i64) -> bool {
    expires_at.is_some_and(|at| now + TOKEN_EXPIRY_SKEW_MS >= at)
}

fn jitter_ms() -> i64 {
    rand::random_range(0..ANTHROPIC_USAGE_JITTER_MS)
}

/// The probe body (`buildProbeBody`): one `ping`, `max_tokens: 1`; the Claude Code system line
/// when asked (an OAuth model swap) or when the template already carried it, else the
/// template's own system, else none.
fn build_probe_body(template: &ProbeTemplate, model: &str, claude_code_line: bool) -> Value {
    let starts_with_marker =
        |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| s.starts_with(CLAUDE_CODE_SYSTEM_MARKER));
    let template_has_marker = match template.system.as_ref() {
        Some(Value::Array(blocks)) => blocks.iter().any(|b| starts_with_marker(b.get("text"))),
        other => starts_with_marker(other),
    };
    let mut body = json!({
        "model": model,
        "max_tokens": 1,
        "messages": [{ "role": "user", "content": "ping" }],
    });
    if claude_code_line || template_has_marker {
        body["system"] = json!(CLAUDE_CODE_SYSTEM_MARKER);
    } else if let Some(sys) = template.system.as_ref().filter(|s| !s.is_null()) {
        body["system"] = sys.clone();
    }
    body
}

/// The config-derived knobs of a [`WarmupController`], swapped as a whole on reload
/// ([`WarmupController::apply_config`]) so one pass never mixes two configs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WarmupSettings {
    upstream: String,
    active_warmup: bool,
    /// Resolved usage-report URL (`None` = off: warmup off, disabled, or a custom upstream).
    anthropic_usage_url: Option<String>,
    openrouter_key_url: Option<String>,
    model_weekly_probe_model: Option<String>,
    codex_auth_failure_threshold: usize,
    warmup_interval_ms: u64,
    agy_usage_active_ms: u64,
    codex_usage_active_ms: u64,
    cursor_usage_active_ms: u64,
    grok_fallback_version: Option<String>,
}

#[derive(Clone)]
pub struct WarmupController {
    am: AccountManager,
    config_path: Option<PathBuf>,
    dot_dir: Option<PathBuf>,
    provider: PoolKind,
    settings: Arc<RwLock<Arc<WarmupSettings>>>,
    /// Bumped by [`WarmupController::apply_config`] when the settings change, so the background
    /// loop re-reads its cadence.
    settings_rev: Arc<watch::Sender<u64>>,
    inner: Arc<Mutex<WarmupInner>>,
    snapshots: Arc<SnapshotWriter>,
}

impl WarmupSettings {
    fn from_config(provider: PoolKind, config: &TeamProxyConfig) -> Self {
        let model_weekly_probe_model = match &config.model_weekly_probe_model {
            Some(Value::Bool(false)) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => Some(DEFAULT_MODEL_WEEKLY_PROBE_MODEL.to_string()),
        };
        let upstream = config.effective_upstream();
        let active_warmup = config.active_warmup.unwrap_or(provider == PoolKind::Anthropic);
        // `anthropicUsageUrl` (string) wins; the original's `oauthUsageUrl` (string or `false`)
        // is honoured from the lossless extras.
        let usage_setting = config
            .anthropic_usage_url
            .clone()
            .map(Value::String)
            .or_else(|| config.extra.get("oauthUsageUrl").cloned());
        let anthropic_usage_url = (provider == PoolKind::Anthropic && active_warmup)
            .then(|| resolve_anthropic_usage_url(usage_setting.as_ref(), &upstream))
            .flatten();
        Self {
            upstream,
            active_warmup,
            anthropic_usage_url,
            openrouter_key_url: config.openrouter_key_url.clone(),
            model_weekly_probe_model,
            codex_auth_failure_threshold: config.codex_auth_failure_threshold.unwrap_or(3),
            warmup_interval_ms: config.warmup_interval_ms.unwrap_or(300_000),
            agy_usage_active_ms: config.agy_usage_active_ms.unwrap_or(120_000),
            codex_usage_active_ms: config.codex_usage_active_ms.unwrap_or(60_000),
            cursor_usage_active_ms: config.cursor_usage_active_ms.unwrap_or(120_000),
            grok_fallback_version: config
                .grok_client_version
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        }
    }
}

impl WarmupController {
    pub fn new(am: AccountManager, config: &TeamProxyConfig, config_path: Option<PathBuf>) -> Self {
        let provider = config.pool_kind();
        let dot_dir = (provider == PoolKind::Codex).then(|| {
            teamproxy_core::dot_bridge::resolve_dot_dir(Some(config), config_path.as_deref())
        });
        Self {
            am,
            config_path,
            dot_dir,
            provider,
            settings: Arc::new(RwLock::new(Arc::new(WarmupSettings::from_config(provider, config)))),
            settings_rev: Arc::new(watch::Sender::new(0)),
            inner: Arc::new(Mutex::new(WarmupInner::default())),
            snapshots: Arc::new(SnapshotWriter::default()),
        }
    }

    fn codex_dot_enabled(&self) -> bool {
        self.dot_dir
            .as_deref()
            .is_some_and(teamproxy_core::dot_bridge::is_dot_enabled_in)
    }

    /// The settings in force now (one consistent snapshot per use).
    fn settings(&self) -> Arc<WarmupSettings> {
        self.settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Take a reloaded config's warmup settings (upstream, usage URLs, probe model, cadences,
    /// thresholds). The pool kind is fixed for the controller's life; the background loop picks up
    /// a changed `warmupIntervalMs` on its next turn.
    pub fn apply_config(&self, cfg: &TeamProxyConfig) {
        let next = WarmupSettings::from_config(self.provider, cfg);
        let changed = {
            let mut cur = self.settings.write().unwrap_or_else(|e| e.into_inner());
            if **cur == next {
                false
            } else {
                *cur = Arc::new(next);
                true
            }
        };
        if changed {
            self.settings_rev.send_modify(|rev| *rev = rev.wrapping_add(1));
        }
    }

    /// One operational warning about an account's quota poll / warmup probe, secrets redacted.
    fn warn_account(&self, account: &str, what: &str, detail: &str) {
        warn!(
            "[{}] {account}: {what}: {}",
            self.provider.display_title(),
            redact_log_line(detail)
        );
    }

    pub fn record_agy_user_agent(&self, ua: &str) {
        let trimmed = ua.trim();
        if trimmed.to_ascii_lowercase().starts_with("antigravity/") {
            self.inner.lock().unwrap().latest_agy_ua = Some(trimmed.to_string());
        }
    }

    pub fn latest_agy_user_agent(&self) -> Option<String> {
        self.inner.lock().unwrap().latest_agy_ua.clone()
    }

    pub fn record_grok_client_version(&self, ver: &str) {
        if !ver.trim().is_empty() {
            self.inner.lock().unwrap().latest_grok_ver = Some(ver.to_string());
        }
    }

    pub fn latest_grok_client_version(&self) -> Option<String> {
        self.inner.lock().unwrap().latest_grok_ver.clone()
    }

    /// Commit a real accepted `POST /v1/messages` request shape into `window_template` or `plain_template`.
    pub fn commit_probe_template(
        &self,
        model: &str,
        version: &str,
        beta: Option<&str>,
        system: Option<Value>,
        elicits_model_weekly: bool,
    ) {
        if !self.settings().active_warmup || self.provider != PoolKind::Anthropic {
            return;
        }
        let tpl = ProbeTemplate {
            model: model.to_string(),
            version: version.to_string(),
            beta: beta.map(str::to_string),
            system,
            elicits_model_weekly,
            provisional: false,
        };
        let mut inner = self.inner.lock().unwrap();
        if elicits_model_weekly {
            if inner
                .window_template
                .as_ref()
                .is_none_or(|t| t.provisional)
            {
                inner.window_template = Some(tpl);
            }
        } else if inner
            .plain_template
            .as_ref()
            .is_none_or(|t| t.provisional)
        {
            inner.plain_template = Some(tpl);
        }
    }

    pub fn export_probe_template(&self) -> Option<Value> {
        let inner = self.inner.lock().unwrap();
        let primary = inner
            .window_template
            .as_ref()
            .or(inner.plain_template.as_ref())?;
        let mut val = serde_json::to_value(primary).ok()?;
        if inner.window_template.is_some() {
            if let Some(ref plain) = inner.plain_template {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("other".to_string(), serde_json::to_value(plain).unwrap_or(Value::Null));
                }
            }
        }
        Some(val)
    }

    pub fn restore_probe_template(&self, val: &Value) {
        if let Ok(mut tpl) = serde_json::from_value::<ProbeTemplate>(val.clone()) {
            tpl.provisional = true;
            let mut inner = self.inner.lock().unwrap();
            if tpl.elicits_model_weekly {
                inner.window_template = Some(tpl);
            } else {
                inner.plain_template = Some(tpl);
            }
            if let Some(other) = val.get("other") {
                if let Ok(mut plain) = serde_json::from_value::<ProbeTemplate>(other.clone()) {
                    plain.provisional = true;
                    inner.plain_template = Some(plain);
                }
            }
        }
    }

    fn prepare_snapshot(&self) -> Option<SnapshotJob> {
        let cfg_path = self.config_path.as_ref()?;
        let snap = self.am.export_quota_snapshot(self.export_probe_template());
        let seq = self.snapshots.latest.fetch_add(1, Ordering::SeqCst) + 1;
        Some(SnapshotJob {
            writer: self.snapshots.clone(),
            seq,
            path: get_quota_cache_path(cfg_path),
            snap,
            pool_title: self.provider.display_title(),
        })
    }

    /// Persist `.quota.json` without blocking the caller: the state is captured now, while
    /// serialization and the atomic write run on the blocking pool (newest snapshot wins).
    pub fn save_quota_snapshot_now(&self) {
        let Some(job) = self.prepare_snapshot() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(move || job.write());
            }
            Err(_) => job.write(),
        }
    }

    /// Persist `.quota.json` and wait until it is on disk (shutdown path).
    pub async fn flush_quota_snapshot(&self) {
        if let Some(job) = self.prepare_snapshot() {
            let _ = tokio::task::spawn_blocking(move || job.write()).await;
        }
    }

    fn account_views(&self) -> AccountViews {
        let status = self.am.get_status(true);
        let mut by_id = HashMap::new();
        let mut by_name = HashMap::new();
        for a in status
            .get("accounts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = a.get("name").and_then(Value::as_str);
            let id = a
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if name.is_none() && id.is_none() {
                continue;
            }
            let view = AccountView {
                status: a
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                error_reason: a
                    .get("errorReason")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                inflight: a.get("inflight").and_then(Value::as_u64).unwrap_or(0),
                updated_at: a
                    .get("quota")
                    .and_then(|q| q.get("updatedAt"))
                    .and_then(Value::as_i64),
            };
            if let Some(id) = id {
                by_id.insert(id.to_string(), view.clone());
            }
            if let Some(name) = name {
                by_name.insert(name.to_string(), view);
            }
        }
        AccountViews { by_id, by_name }
    }

    fn account_by_id(&self, account_id: u64) -> Option<AcquiredAccount> {
        self.am
            .list_all_accounts()
            .into_iter()
            .find(|a| a.id == account_id)
    }

    /// Refresh the OAuth token if due, then return the account's live credential (the snapshot taken before may be stale).
    async fn fresh_credential(&self, account_id: u64, snapshot: &str) -> String {
        let _ = self.am.ensure_token_fresh(account_id, false).await;
        self.account_by_id(account_id)
            .map_or_else(|| snapshot.to_string(), |a| a.credential)
    }

    fn inflight_guard(
        &self,
        account_id: u64,
        pick: fn(&mut WarmupInner) -> &mut HashSet<u64>,
    ) -> Option<InflightGuard> {
        let mut inner = self.inner.lock().unwrap();
        if !pick(&mut inner).insert(account_id) {
            return None;
        }
        Some(InflightGuard {
            inner: self.inner.clone(),
            account_id,
            pick,
        })
    }

    /// Background single-flight AGY quota refresh. If a refresh is already running for `account_id`,
    /// any `Some(exhausted_group)` is queued so exhaustion confirmation is never dropped.
    pub fn refresh_agy_account_in_background(
        &self,
        account_id: u64,
        exhausted_group: Option<String>,
    ) {
        if self.provider != PoolKind::Agy {
            return;
        }
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.agy_refreshing.contains(&account_id) {
                if let Some(group) = exhausted_group {
                    inner
                        .agy_pending_exhausted
                        .entry(account_id)
                        .or_default()
                        .insert(group);
                }
                return;
            }
            inner.agy_refreshing.insert(account_id);
        }

        let mut guard = AgyRefreshGuard {
            inner: self.inner.clone(),
            account_id,
            armed: true,
        };
        let controller = self.clone();
        tokio::spawn(async move {
            let mut current_exhausted = exhausted_group;
            while let Some(acct) = controller.account_by_id(account_id) {
                let token = controller.fresh_credential(acct.id, &acct.credential).await;
                let ua = controller.latest_agy_user_agent();
                // The reading describes the meter as of the call: a block set after it stays.
                let fetched_at = now_ms();
                match fetch_agy_quota_summary(
                    &token,
                    &controller.settings().upstream,
                    ua.as_deref(),
                    acct.project_id.as_deref(),
                )
                .await
                {
                    Ok(groups) => {
                        controller.am.update_agy_quota_at(
                            account_id,
                            groups,
                            current_exhausted.as_deref(),
                            fetched_at,
                        );
                        controller.save_quota_snapshot_now();
                    }
                    Err(e) => controller.warn_account(&acct.name, "quota refresh failed", &e.to_string()),
                }

                let next_exhausted = {
                    let mut inner = controller.inner.lock().unwrap();
                    let popped = inner
                        .agy_pending_exhausted
                        .get_mut(&account_id)
                        .and_then(|pending| {
                            let next = pending.iter().next().cloned()?;
                            pending.remove(&next);
                            Some((next, pending.is_empty()))
                        });
                    match popped {
                        Some((next, is_empty)) => {
                            if is_empty {
                                inner.agy_pending_exhausted.remove(&account_id);
                            }
                            Some(next)
                        }
                        None => {
                            inner.agy_pending_exhausted.remove(&account_id);
                            inner.agy_refreshing.remove(&account_id);
                            guard.disarm();
                            None
                        }
                    }
                };
                match next_exhausted {
                    Some(next) => current_exhausted = Some(next),
                    None => break,
                }
            }
        });
    }

    /// Trigger a background AGY quota refresh after inference when the account's quota measurement
    /// is missing or older than `agy_usage_active_ms`.
    pub fn maybe_refresh_agy_quota(&self, account_id: u64) {
        let active_ms = self.settings().agy_usage_active_ms;
        if self.provider != PoolKind::Agy || active_ms == 0 {
            return;
        }
        let max_age_ms = active_ms.min(i64::MAX as u64) as i64;
        let stale = match self.am.agy_quota_at(account_id) {
            Some(at) => now_ms().saturating_sub(at) >= max_age_ms,
            None => true,
        };
        if stale {
            self.refresh_agy_account_in_background(account_id, None);
        }
    }

    /// Active fast lane shared by Codex and Cursor: after a completed request, re-measure the
    /// serving account in the background once its authoritative usage stamp is older than
    /// `active_ms`. Single-flight per account; a failed attempt still paces the next one.
    fn maybe_refresh_usage(
        &self,
        account_id: u64,
        active_ms: u64,
        measured_at: fn(&QuotaState) -> Option<i64>,
    ) {
        if active_ms == 0 {
            return;
        }
        let active_ms = active_ms.min(i64::MAX as u64) as i64;
        let now = now_ms();
        {
            let inner = self.inner.lock().unwrap();
            if inner.usage_refreshing.contains(&account_id)
                || inner
                    .usage_attempt_at
                    .get(&account_id)
                    .is_some_and(|&at| now.saturating_sub(at) < active_ms)
            {
                return;
            }
        }
        let Some(acct) = self.account_by_id(account_id) else {
            return;
        };
        if self
            .am
            .account_quota(account_id)
            .and_then(|q| measured_at(&q))
            .is_some_and(|at| now.saturating_sub(at) < active_ms)
        {
            return;
        }
        let Some(guard) = self.inflight_guard(account_id, |i| &mut i.usage_refreshing) else {
            return;
        };
        self.inner
            .lock()
            .unwrap()
            .usage_attempt_at
            .insert(account_id, now);
        let controller = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let measured = match controller.provider {
                PoolKind::Codex => controller.refresh_codex_account(&acct).await.is_ok(),
                PoolKind::Cursor => controller.refresh_cursor_account(&acct).await.is_ok(),
                _ => false,
            };
            if measured {
                controller.save_quota_snapshot_now();
            }
        });
    }

    /// Codex fast lane (`maybeRefreshCodexUsage`): call when a request on `account_id` completes.
    pub fn maybe_refresh_codex_usage(&self, account_id: u64) {
        if self.provider == PoolKind::Codex && !self.codex_dot_enabled() {
            let active_ms = self.settings().codex_usage_active_ms;
            self.maybe_refresh_usage(account_id, active_ms, |q| q.codex_usage_at);
        }
    }

    /// Cursor fast lane (`maybeRefreshCursorUsage`): call when an agent stream on `account_id` completes.
    pub fn maybe_refresh_cursor_usage(&self, account_id: u64) {
        if self.provider == PoolKind::Cursor {
            let active_ms = self.settings().cursor_usage_active_ms;
            self.maybe_refresh_usage(account_id, active_ms, |q| {
                q.cursor_usage.as_ref().and_then(|u| u.at)
            });
        }
    }

    /// One Codex account's `/wham/usage`, doubling as a credential health check: only a paced
    /// streak of 401/403 escalates (forced refresh + confirm re-poll) to a quarantine.
    async fn refresh_codex_account(&self, acct: &AcquiredAccount) -> Result<(), String> {
        if acct.credential.is_empty() {
            return Err("no credential".to_string());
        }
        let token = self.fresh_credential(acct.id, &acct.credential).await;
        let upstream = self.settings().upstream.clone();
        match fetch_codex_usage(&token, acct.account_id.as_deref(), &upstream).await {
            CodexUsagePollResult::Ok(payload) => {
                if self.am.update_codex_usage(acct.id, &payload) {
                    self.am.mark_account_success(acct.id);
                    Ok(())
                } else {
                    Err("usage not applied".to_string())
                }
            }
            CodexUsagePollResult::AuthError(code) => {
                self.warn_account(&acct.name, "usage poll refused", &format!("HTTP {code}"));
                self.watch_codex_auth_failure(acct).await;
                Err(format!("HTTP {code}"))
            }
            CodexUsagePollResult::TransientError(err) => {
                self.warn_account(&acct.name, "usage poll failed", &err);
                Err(err)
            }
        }
    }

    /// `watchCodexAuthOutcome` + `confirmCodexAuthFailure`: the streak (paced, consumed on
    /// escalation, never grown for an already-parked account) lives in the AccountManager.
    async fn watch_codex_auth_failure(&self, acct: &AcquiredAccount) {
        let settings = self.settings();
        if !self.am.record_codex_usage_auth_failure(
            acct.id,
            settings.codex_auth_failure_threshold,
            settings.warmup_interval_ms.min(i64::MAX as u64) as i64,
        ) {
            return;
        }
        // Step 1: one forced refresh. A terminal refresh failure parks inside ensure_token_fresh;
        // a park found now ends the confirmation (a refresh-caused one becomes poll-healable).
        let _ = self.am.ensure_token_fresh(acct.id, true).await;
        if self.am.claim_refresh_park_for_usage_poll(acct.id) {
            return;
        }
        // Step 2: confirm with the (possibly refreshed) credential.
        let Some(live) = self.account_by_id(acct.id) else {
            return;
        };
        match fetch_codex_usage(&live.credential, live.account_id.as_deref(), &settings.upstream).await {
            CodexUsagePollResult::AuthError(_) => {
                // Never re-marks an account another path parked meanwhile; respects the
                // last-available-account circuit breaker.
                self.am.park_from_codex_usage_watchdog(acct.id, "auth-revoked");
            }
            CodexUsagePollResult::Ok(payload) => {
                if self.am.update_codex_usage(acct.id, &payload) {
                    self.am.mark_account_success(acct.id);
                }
            }
            CodexUsagePollResult::TransientError(_) => {}
        }
    }

    async fn refresh_cursor_account(&self, acct: &AcquiredAccount) -> Result<(), String> {
        if acct.credential.is_empty() {
            return Err("no credential".to_string());
        }
        let usage = fetch_cursor_usage(&acct.credential, &self.settings().upstream)
            .await
            .map_err(|e| self.poll_failed(acct, e))?;
        if self.am.update_cursor_usage(acct.id, usage) {
            Ok(())
        } else {
            Err("usage not applied".to_string())
        }
    }

    /// Log a failed quota poll for `acct` (redacted) and hand back its reason.
    fn poll_failed(&self, acct: &AcquiredAccount, err: impl std::fmt::Display) -> String {
        let reason = err.to_string();
        self.warn_account(&acct.name, "quota poll failed", &reason);
        reason
    }

    async fn refresh_agy_account(&self, acct: &AcquiredAccount, ua: Option<&str>) -> Result<(), String> {
        let token = self.fresh_credential(acct.id, &acct.credential).await;
        let fetched_at = now_ms();
        let groups =
            fetch_agy_quota_summary(&token, &self.settings().upstream, ua, acct.project_id.as_deref())
                .await
                .map_err(|e| self.poll_failed(acct, e))?;
        self.am.update_agy_quota_at(acct.id, groups, None, fetched_at);
        Ok(())
    }

    /// Low-frequency self-heal of Agy accounts parked `auth-revoked`: a forced token refresh
    /// that succeeds and a `retrieveUserQuotaSummary` 200 on the new token are fresh evidence
    /// the credential works, so the park is lifted. Each account is tried at most once per
    /// [`REFRESH_SWEEP_RETRY_MS`], never alongside its running quota refresh (same Agy
    /// single-flight set). A failed step changes nothing. Returns how many accounts healed.
    pub async fn heal_auth_revoked_agy(&self) -> usize {
        if self.provider != PoolKind::Agy {
            return 0;
        }
        let mut healed = 0;
        for acct in self.am.auth_revoked_agy_accounts() {
            {
                let now = now_ms();
                let mut inner = self.inner.lock().unwrap();
                if inner
                    .agy_heal_attempt_at
                    .get(&acct.id)
                    .is_some_and(|&at| now.saturating_sub(at) < REFRESH_SWEEP_RETRY_MS)
                {
                    continue;
                }
                inner.agy_heal_attempt_at.insert(acct.id, now);
            }
            let Some(_flight) = self.inflight_guard(acct.id, |i| &mut i.agy_refreshing) else {
                continue;
            };
            if self.am.ensure_token_fresh(acct.id, true).await.is_err() {
                continue;
            }
            let Some(live) = self.account_by_id(acct.id) else {
                continue;
            };
            let ua = self.latest_agy_user_agent();
            let fetched_at = now_ms();
            let Ok(groups) = fetch_agy_quota_summary(
                &live.credential,
                &self.settings().upstream,
                ua.as_deref(),
                live.project_id.as_deref(),
            )
            .await
            else {
                continue;
            };
            self.am.update_agy_quota_at(acct.id, groups, None, fetched_at);
            if self.am.heal_auth_revoked(acct.id) {
                healed += 1;
            }
        }
        if healed > 0 {
            self.save_quota_snapshot_now();
        }
        healed
    }

    async fn refresh_grok_account(&self, acct: &AcquiredAccount, ver: Option<&str>) -> Result<(), String> {
        let token = self.fresh_credential(acct.id, &acct.credential).await;
        let user = fetch_grok_user(&token, &self.settings().upstream, ver)
            .await
            .map_err(|e| self.poll_failed(acct, e))?;
        self.am.update_grok_user_meta(acct.id, &user);
        Ok(())
    }

    async fn refresh_gateway_account(&self, acct: &AcquiredAccount) -> Result<(), String> {
        let settings = self.settings();
        let base = resolve_account_base_url(
            acct.base_url.as_deref(),
            acct.gateway_preset.as_deref(),
            &settings.upstream,
        );
        let credit =
            fetch_openrouter_key_quota(&acct.credential, &base, settings.openrouter_key_url.as_deref())
                .await
                .map_err(|e| self.poll_failed(acct, e))?;
        self.am.update_gateway_credit(acct.id, credit);
        Ok(())
    }

    /// One account's numbers now (`remeasureAccount`, used by a manual `use` of an account at
    /// its limit): the measurement a reload takes for it, nothing more. Grok has no quota to
    /// poll and a gateway key is measured only on OpenRouter. Any failure is `false`.
    pub async fn remeasure_account(&self, account_id: u64) -> bool {
        if self.provider == PoolKind::Anthropic {
            // A manual `use` is the moment to pay a due refresh: the usage report and the probe
            // both skip a lapsing token, so measuring with it would always come back empty.
            let _ = self.am.ensure_token_fresh(account_id, false).await;
        }
        let Some(acct) = self.account_by_id(account_id) else {
            return false;
        };
        let settings = self.settings();
        let measured = match self.provider {
            PoolKind::Codex => self.refresh_codex_account(&acct).await.is_ok(),
            PoolKind::Agy => {
                let ua = self.latest_agy_user_agent();
                self.refresh_agy_account(&acct, ua.as_deref()).await.is_ok()
            }
            PoolKind::Cursor => self.refresh_cursor_account(&acct).await.is_ok(),
            PoolKind::Grok => false,
            PoolKind::Gateway => {
                is_openrouter_target(
                    acct.gateway_preset.as_deref(),
                    acct.base_url.as_deref(),
                    &settings.upstream,
                ) && self.refresh_gateway_account(&acct).await.is_ok()
            }
            PoolKind::Anthropic => {
                settings.active_warmup && self.warmup_account(&acct, true, None, false).await.is_ok()
            }
        };
        if measured {
            self.save_quota_snapshot_now();
        }
        measured
    }

    /// Force-refresh quota across every eligible account (`POST /teamclaude/reload` /
    /// `/teamproxy/reload`). Single-flight: a call that arrives while a pass runs joins it and
    /// gets the same result instead of finding every account busy (`joinQuotaReload`).
    ///
    /// The pass runs on its own task: a caller that hangs up (HTTP client gone, timeout) never
    /// strands it half-way — e.g. inside a token refresh holding that account's refresh lock.
    /// The task owns a [`QuotaReloadSlot`] that frees the single-flight slot when the task ends
    /// in any way — finished, panicked or cancelled — so a failed pass never wedges later reloads.
    pub async fn refresh_quota_all(&self) -> Value {
        let pass = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, pass)) = inner.quota_reload.as_ref() {
                pass.clone()
            } else {
                inner.quota_reload_seq += 1;
                let seq = inner.quota_reload_seq;
                let me = self.clone();
                // The task is spawned on the first poll, outside this lock: the slot guard it
                // owns takes the lock when dropped, which `spawn` itself does on a runtime that
                // is shutting down.
                let pass: QuotaReload = async move {
                    let slot = QuotaReloadSlot {
                        inner: me.inner.clone(),
                        seq,
                    };
                    let task = tokio::spawn(async move {
                        let _slot = slot;
                        me.run_quota_pass().await
                    });
                    task.await.unwrap_or_else(|e| {
                        json!({ "targets": 0, "measured": 0, "unmeasured": [], "error": e.to_string() })
                    })
                }
                .boxed()
                .shared();
                inner.quota_reload = Some((seq, pass.clone()));
                pass
            }
        };
        pass.await
    }

    fn in_flight_quota_reload(&self) -> Option<QuotaReload> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quota_reload
            .as_ref()
            .map(|(_, pass)| pass.clone())
    }

    async fn run_quota_pass(&self) -> Value {
        let (targets, outcomes): (Vec<AcquiredAccount>, Vec<Result<(), String>>) = match self.provider {
            PoolKind::Anthropic => return self.refresh_anthropic_quota_all().await,
            PoolKind::Codex => {
                // Every Codex account with a credential, parked ones included: a valid poll is
                // how a usage-poll quarantine heals.
                let targets: Vec<_> = self
                    .am
                    .list_all_accounts()
                    .into_iter()
                    .filter(|a| !a.credential.is_empty())
                    .collect();
                let outcomes = self
                    .for_each_account(&targets, |acct| async move { self.refresh_codex_account(&acct).await })
                    .await;
                (targets, outcomes)
            }
            PoolKind::Agy => {
                let ua = self.latest_agy_user_agent();
                let targets = self.am.list_poll_targets();
                let outcomes = self
                    .for_each_account(&targets, |acct| {
                        let ua = ua.clone();
                        async move { self.refresh_agy_account(&acct, ua.as_deref()).await }
                    })
                    .await;
                (targets, outcomes)
            }
            PoolKind::Grok => {
                // Disabled and parked accounts are not measured: their lookup would only fail.
                let ver = self
                    .latest_grok_client_version()
                    .or_else(|| self.settings().grok_fallback_version.clone());
                let targets = self.am.list_poll_targets();
                let outcomes = self
                    .for_each_account(&targets, |acct| {
                        let ver = ver.clone();
                        async move { self.refresh_grok_account(&acct, ver.as_deref()).await }
                    })
                    .await;
                (targets, outcomes)
            }
            PoolKind::Cursor => {
                let targets = self.am.list_poll_targets();
                let outcomes = self
                    .for_each_account(&targets, |acct| async move { self.refresh_cursor_account(&acct).await })
                    .await;
                (targets, outcomes)
            }
            PoolKind::Gateway => {
                // Only OpenRouter keys have a key-quota endpoint; another gateway's key is never
                // sent to it (the test override only redirects the URL).
                let upstream = self.settings().upstream.clone();
                let targets: Vec<_> = self
                    .am
                    .list_poll_targets()
                    .into_iter()
                    .filter(|a| {
                        is_openrouter_target(
                            a.gateway_preset.as_deref(),
                            a.base_url.as_deref(),
                            &upstream,
                        )
                    })
                    .collect();
                let outcomes = self
                    .for_each_account(&targets, |acct| async move { self.refresh_gateway_account(&acct).await })
                    .await;
                (targets, outcomes)
            }
        };
        self.finish_pass(&targets, outcomes)
    }

    /// Run `work` over `targets`, at most [`POLL_CONCURRENCY`] at once; outcomes keep target order.
    async fn for_each_account<'a, F, Fut>(
        &'a self,
        targets: &[AcquiredAccount],
        work: F,
    ) -> Vec<Result<(), String>>
    where
        F: Fn(AcquiredAccount) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>> + 'a,
    {
        let mut indexed: Vec<(usize, Result<(), String>)> = stream::iter(targets.iter().cloned().enumerate())
            .map(|(i, acct)| {
                let fut = work(acct);
                async move { (i, fut.await) }
            })
            .buffer_unordered(POLL_CONCURRENCY)
            .collect()
            .await;
        indexed.sort_by_key(|(i, _)| *i);
        indexed.into_iter().map(|(_, r)| r).collect()
    }

    fn finish_pass(&self, targets: &[AcquiredAccount], outcomes: Vec<Result<(), String>>) -> Value {
        let mut measured = 0usize;
        let mut unmeasured = Vec::new();
        for (acct, outcome) in targets.iter().zip(outcomes) {
            match outcome {
                Ok(()) => measured += 1,
                Err(reason) => unmeasured.push(json!({ "name": acct.name, "reason": reason })),
            }
        }
        if measured > 0 {
            self.save_quota_snapshot_now();
        }
        json!({
            "targets": targets.len(),
            "measured": measured,
            "unmeasured": unmeasured,
            "total": self.am.account_count(),
        })
    }

    fn has_probe_template(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.window_template.is_some() || inner.plain_template.is_some()
    }

    /// The probe shape for one account: the window template unless this account was refused its
    /// model (the entitlement 404), else the plain one; `None` when it can use neither.
    fn probe_template_for(&self, account_id: u64) -> Option<ProbeTemplate> {
        let candidates: Vec<ProbeTemplate> = {
            let inner = self.inner.lock().unwrap();
            [inner.window_template.clone(), inner.plain_template.clone()]
                .into_iter()
                .flatten()
                .collect()
        };
        candidates
            .into_iter()
            .find(|t| !self.am.is_model_unsupported(account_id, &t.model))
    }

    /// The model a Fable-window (7d_*) probe sends for this OAuth account: `Some(None)` = the
    /// template as committed (it already elicits the window), `Some(Some(m))` = the template with
    /// only the model swapped to `modelWeeklyProbeModel`, `None` = no such probe. A swap model
    /// this account was refused (entitlement 404, still marked) is not sent again.
    fn model_weekly_model(&self, account_id: u64) -> Option<Option<String>> {
        if !self.has_probe_template() {
            return None;
        }
        if self
            .probe_template_for(account_id)
            .is_some_and(|t| t.elicits_model_weekly)
        {
            return Some(None);
        }
        self.settings()
            .model_weekly_probe_model
            .clone()
            .filter(|m| !self.am.is_model_unsupported(account_id, m))
            .map(Some)
    }

    /// Forced Anthropic fleet re-measure (R): revive lapsed tokens first (an explicit user action
    /// is the moment to pay that refresh), then measure each account by its usage report, else a
    /// Fable-shaped probe falling back to the committed template, else the template.
    async fn refresh_anthropic_quota_all(&self) -> Value {
        let settings = self.settings();
        if !settings.active_warmup
            || (!self.has_probe_template() && settings.anthropic_usage_url.is_none())
        {
            return json!({
                "unavailable": true,
                "targets": 0,
                "measured": 0,
                "unmeasured": [],
                "total": self.am.account_count(),
            });
        }
        let views = self.account_views();
        let eligible = |a: &AcquiredAccount, views: &AccountViews| {
            let v = views.get_for(a);
            !v.is_error() || v.subscription_disabled()
        };
        let targets: Vec<AcquiredAccount> = self
            .am
            .list_all_accounts()
            .into_iter()
            .filter(|a| eligible(a, &views))
            .collect();
        stream::iter(targets.iter().map(|a| a.id))
            .for_each_concurrent(POLL_CONCURRENCY, |id| async move {
                let _ = self.am.ensure_token_fresh(id, false).await;
            })
            .await;
        // Live credentials after the refresh; an account the refresh parked is reported as such.
        let views = self.account_views();
        let live: HashMap<u64, AcquiredAccount> = self
            .am
            .list_all_accounts()
            .into_iter()
            .map(|a| (a.id, a))
            .collect();
        let outcomes = self
            .for_each_account(&targets, |acct| {
                let live = live.get(&acct.id).cloned();
                let view = live
                    .as_ref()
                    .map_or_else(|| views.get_for(&acct), |l| views.get_for(l));
                async move {
                    let Some(acct) = live else {
                        return Err("removed".to_string());
                    };
                    if view.is_error() && !view.subscription_disabled() {
                        return Err(format!(
                            "error ({})",
                            view.error_reason.as_deref().unwrap_or("token refresh failed")
                        ));
                    }
                    self.remeasure_anthropic_account(&acct, &view).await
                }
            })
            .await;
        self.finish_pass(&targets, outcomes)
    }

    async fn remeasure_anthropic_account(
        &self,
        acct: &AcquiredAccount,
        view: &AccountView,
    ) -> Result<(), String> {
        let fable = (acct.account_type == "oauth")
            .then(|| self.model_weekly_model(acct.id))
            .flatten();
        match fable {
            None => self.warmup_account(acct, true, None, false).await,
            Some(swap) => {
                let first = self.warmup_account(acct, true, swap.as_deref(), false).await;
                match (first, swap) {
                    // The swapped probe measured nothing: send the template as committed
                    // (the report was just asked, so skip it).
                    (Err(_), Some(_)) if view.inflight == 0 => {
                        self.warmup_account(acct, true, None, true).await
                    }
                    (res, _) => res,
                }
            }
        }
    }

    /// Read an OAuth account's usage report into its quota. Never refreshes a token (a lapsed one
    /// is skipped), honours the per-account 429/403 back-off and the scopeless-credential mark,
    /// and asks at most once a minute unless `force`.
    async fn refresh_anthropic_usage(&self, acct: &AcquiredAccount, force: bool) -> Result<(), String> {
        let settings = self.settings();
        let Some(url) = settings.anthropic_usage_url.as_deref() else {
            return Err("no usage report for this upstream".to_string());
        };
        if acct.account_type != "oauth" {
            return Err("not an OAuth account".to_string());
        }
        let now = now_ms();
        let fingerprint = credential_fingerprint(&acct.credential);
        {
            let inner = self.inner.lock().unwrap();
            if inner
                .anthropic_usage_backoff
                .get(&acct.id)
                .is_some_and(|&until| until > now)
            {
                return Err("usage report backing off".to_string());
            }
            if inner.anthropic_usage_scopeless.get(&acct.id) == Some(&fingerprint) {
                return Err("token lacks the user:profile scope".to_string());
            }
            if !force
                && inner
                    .anthropic_usage_checked_at
                    .get(&acct.id)
                    .is_some_and(|&at| now.saturating_sub(at) < ANTHROPIC_USAGE_MIN_INTERVAL_MS)
            {
                return Err("usage report asked less than a minute ago".to_string());
            }
        }
        if token_expiring_soon(acct.expires_at, now) {
            return Err("token about to expire".to_string());
        }
        let Some(_guard) = self.inflight_guard(acct.id, |i| &mut i.anthropic_usage_inflight) else {
            return Err("a usage refresh was already running".to_string());
        };
        self.inner
            .lock()
            .unwrap()
            .anthropic_usage_checked_at
            .insert(acct.id, now);
        match fetch_anthropic_usage(&acct.credential, url).await {
            AnthropicUsageOutcome::Ok(val) => {
                let parsed =
                    parse_anthropic_usage_headers(&val, now_ms()).map_err(|e| self.poll_failed(acct, e))?;
                let mut headers = parsed.headers;
                // Carry the account's current per-response verdict: a usage report states none.
                if let Some(status) = self
                    .am
                    .account_quota(acct.id)
                    .and_then(|q| q.unified_status)
                    .and_then(|s| http::HeaderValue::from_str(&s).ok())
                {
                    headers.insert("anthropic-ratelimit-unified-status", status);
                }
                // An idle window (0%, no reset) is still a window: record it, unless a reading of a
                // window that is still running is held (that one stands until it ends).
                self.am.sweep_expired();
                if parsed.idle_five_hour
                    && self.am.account_quota(acct.id).is_some_and(|q| q.unified5h.is_none())
                {
                    headers.insert(
                        "anthropic-ratelimit-unified-5h-utilization",
                        http::HeaderValue::from_static("0"),
                    );
                }
                // Only an explicit `five_hour: null` states "no 5-hour window" (Ultra). A poll is
                // not a served request.
                self.am
                    .update_quota_observed(acct.id, &headers, parsed.no_five_hour.then_some(200));
                let mut inner = self.inner.lock().unwrap();
                inner.anthropic_usage_backoff.remove(&acct.id);
                inner.anthropic_usage_scopeless.remove(&acct.id);
                Ok(())
            }
            AnthropicUsageOutcome::RateLimited { retry_after_ms } => {
                let wait = (retry_after_ms.min(i64::MAX as u64) as i64).saturating_add(jitter_ms());
                self.inner
                    .lock()
                    .unwrap()
                    .anthropic_usage_backoff
                    .insert(acct.id, now_ms().saturating_add(wait));
                Err("usage report HTTP 429".to_string())
            }
            AnthropicUsageOutcome::ScopeInsufficient => {
                let mut inner = self.inner.lock().unwrap();
                inner.anthropic_usage_scopeless.insert(acct.id, fingerprint);
                inner.anthropic_usage_backoff.remove(&acct.id);
                Err("token lacks the user:profile scope".to_string())
            }
            AnthropicUsageOutcome::Forbidden => {
                self.inner.lock().unwrap().anthropic_usage_backoff.insert(
                    acct.id,
                    now_ms() + ANTHROPIC_USAGE_FORBIDDEN_BACKOFF_MS + jitter_ms(),
                );
                Err("usage report HTTP 403".to_string())
            }
            AnthropicUsageOutcome::Error(e) => Err(e),
        }
        .inspect_err(|reason| self.warn_account(&acct.name, "usage report failed", reason))
    }

    /// Measure one Anthropic account (`warmupAccount`): the usage report first (unless `again`),
    /// else a `max_tokens: 1` probe with the shape this account can use. `swap_model` swaps only
    /// the model (the Fable top-up). Learns only from a 2xx or an account-level `rejected` 429.
    /// A probe refused its model (entitlement 404) marks it and measures again at once with the
    /// other shape, if any.
    async fn warmup_account(
        &self,
        acct: &AcquiredAccount,
        force: bool,
        swap_model: Option<&str>,
        again: bool,
    ) -> Result<(), String> {
        let mut again = again;
        loop {
            if !again && self.refresh_anthropic_usage(acct, force).await.is_ok() {
                return Ok(());
            }
            if !self.has_probe_template() {
                return Err("no probe template yet".to_string());
            }
            let view = self.account_views().get_for(acct);
            let base = match self.probe_template_for(acct.id) {
                Some(t) => t,
                None if swap_model.is_some() => {
                    let inner = self.inner.lock().unwrap();
                    match inner.window_template.clone().or_else(|| inner.plain_template.clone()) {
                        Some(t) => t,
                        None => return Err("no probe template yet".to_string()),
                    }
                }
                None => return Err("no probe shape it can use".to_string()),
            };
            // No real slot is taken: an account already serving is measured by its own traffic.
            if view.inflight > 0 {
                return Err("a request is in flight".to_string());
            }
            if acct.account_type == "oauth" && token_expiring_soon(acct.expires_at, now_ms()) {
                return Err("token about to expire".to_string());
            }
            let model = swap_model.unwrap_or(&base.model).to_string();
            let body = build_probe_body(&base, &model, swap_model.is_some() && acct.account_type == "oauth");
            let client = build_http_client(Some(PROBE_TIMEOUT), false).map_err(|e| e.to_string())?;
            let mut req = client
                .post(format!("{}/v1/messages", self.settings().upstream.trim_end_matches('/')))
                .header("content-type", "application/json")
                .header("anthropic-version", &base.version)
                .json(&body);
            if let Some(ref beta) = base.beta {
                req = req.header("anthropic-beta", beta);
            }
            req = if acct.account_type == "oauth" {
                req.header("authorization", format!("Bearer {}", acct.credential))
            } else {
                req.header("x-api-key", &acct.credential)
            };
            let resp = req.send().await.map_err(|e| {
                let reason = format!("probe failed: {}", e.without_url());
                self.warn_account(&acct.name, "warmup probe failed", &reason);
                reason
            })?;
            let status = resp.status().as_u16();
            let mut rl = http::HeaderMap::new();
            for (k, v) in resp.headers() {
                if k.as_str().starts_with("anthropic-ratelimit-") {
                    rl.append(k.clone(), v.clone());
                }
            }
            let ok = (200..300).contains(&status);
            let text = if ok {
                String::new()
            } else {
                resp.text().await.unwrap_or_default()
            };
            if ok && view.subscription_disabled() {
                self.am.set_subscription_disabled(acct.id, false);
            }
            let exhausted_429 = status == 429
                && rl
                    .get("anthropic-ratelimit-unified-status")
                    .and_then(|v| v.to_str().ok())
                    == Some("rejected");
            if (ok || exhausted_429) && !rl.is_empty() {
                // A probe measures the account; it is not a request the pool served.
                self.am.update_quota_observed(acct.id, &rl, Some(status));
                // A Fable-shaped probe rejected for that model's window alone (5h/7d under the
                // threshold) is not the account's exhaustion: don't leave the per-response
                // `rejected` that parks the whole account until its next response.
                if exhausted_429
                    && (swap_model.is_some() || base.elicits_model_weekly)
                    && self.am.is_model_exhausted(acct.id, Some(&model))
                    && !self.am.is_near_quota(acct.id)
                {
                    self.am.clear_unified_status(acct.id);
                }
                return Ok(());
            }
            let err_type = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("error")?.get("type")?.as_str().map(str::to_string))
                .filter(|t| t.len() <= 64 && t.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
            let why = format!(
                "HTTP {status}{}",
                err_type.map(|t| format!(" {t}")).unwrap_or_default()
            );
            if status == 404 && is_anthropic_model_not_found(&text, Some(&model)) {
                self.am
                    .mark_model_unsupported(acct.id, &model, ANTHROPIC_MODEL_NOT_FOUND_TTL_MS);
                // Bounded: the refused model is now marked, so the next pass picks another
                // shape (or finds none and stops).
                if swap_model.is_none() && self.probe_template_for(acct.id).is_some() {
                    again = true;
                    continue;
                }
            }
            self.warn_account(&acct.name, &format!("warmup probe ({model}) refused"), &why);
            return Err(why);
        }
    }

    /// Background read-only quota refresh executed shortly after server startup and on each
    /// periodic warmup tick so GUI/CLI status shows fresh values even before inference traffic.
    async fn refresh_stale_quotas(&self) {
        if self.codex_dot_enabled() {
            return;
        }
        match self.provider {
            PoolKind::Agy | PoolKind::Codex | PoolKind::Cursor | PoolKind::Gateway => {
                let _ = self.refresh_quota_all().await;
            }
            PoolKind::Anthropic => {
                let settings = self.settings();
                if settings.anthropic_usage_url.is_none() {
                    return;
                }
                let now = now_ms();
                let stale_ms = settings.warmup_interval_ms.max(60_000).min(i64::MAX as u64) as i64;
                let views = self.account_views();
                // Background polling reads only the usage report: no inference tokens are spent
                // and no token is refreshed (a lapsed one is skipped until a real refresh).
                let targets: Vec<AcquiredAccount> = self
                    .am
                    .list_poll_targets()
                    .into_iter()
                    .filter(|a| {
                        let v = views.get_for(a);
                        a.account_type == "oauth"
                            && !v
                                .updated_at
                                .is_some_and(|ts| now.saturating_sub(ts) < stale_ms)
                    })
                    .collect();
                if targets.is_empty() {
                    return;
                }
                let outcomes = self
                    .for_each_account(&targets, |acct| async move {
                        self.refresh_anthropic_usage(&acct, false).await
                    })
                    .await;
                if outcomes.iter().any(Result::is_ok) {
                    self.save_quota_snapshot_now();
                }
            }
            PoolKind::Grok => {}
        }
    }

    /// Spawn background maintenance loop (startup & periodic quota refresh, expired-window sweep,
    /// token refresh, and periodic snapshot persistence). The handle lets the server join it on shutdown.
    pub fn spawn_background(
        self,
        token_refresh_interval_ms: u64,
        auto_poll_quotas: bool,
        mut shut_rx: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let mut settings_rx = self.settings_rev.subscribe();
        tokio::spawn(async move {
            let mut snap_tick = tokio::time::interval(Duration::from_secs(60));
            let mut sweep_tick = tokio::time::interval(Duration::from_millis(
                token_refresh_interval_ms.max(60_000),
            ));
            let mut warmup_ms = self.settings().warmup_interval_ms;
            let mut warmup_tick = warmup_ticker(warmup_ms);
            // Skip immediate first tick
            snap_tick.tick().await;
            sweep_tick.tick().await;
            if let Some(ref mut wt) = warmup_tick {
                wt.tick().await;
            }

            // One-shot startup quota refresh after a brief settle delay so dashboards show live
            // values right after boot without waiting for the first user request — also when the
            // periodic poll is off (`warmupIntervalMs: 0` turns off only the cadence). Joined on
            // shutdown: skipped if shutdown comes during the settle delay, else finished (a token
            // refresh is never cut half-way) before the final snapshot.
            let mut startup = auto_poll_quotas.then(|| {
                let startup_self = self.clone();
                let mut startup_shut = shut_rx.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = startup_shut.changed() => {}
                        _ = tokio::time::sleep(STARTUP_SETTLE) => {
                            if !startup_self.codex_dot_enabled() {
                                // Renew tokens that lapsed while the server was down first, so they
                                // are persisted right after boot and the quota pass uses them.
                                startup_self.am.refresh_lapsed_tokens().await;
                                startup_self.refresh_stale_quotas().await;
                            }
                        }
                    }
                })
            });

            loop {
                tokio::select! {
                    _ = shut_rx.changed() => {
                        if let Some(task) = startup.take() {
                            let _ = task.await;
                        }
                        if let Some(pass) = self.in_flight_quota_reload() {
                            let _ = pass.await;
                        }
                        self.flush_quota_snapshot().await;
                        break;
                    }
                    Ok(()) = settings_rx.changed() => {
                        // A reload changed the cadence: restart the poll clock on the new one.
                        let next_ms = self.settings().warmup_interval_ms;
                        if next_ms != warmup_ms {
                            warmup_ms = next_ms;
                            warmup_tick = warmup_ticker(warmup_ms);
                            if let Some(ref mut wt) = warmup_tick {
                                wt.tick().await;
                            }
                        }
                    }
                    _ = snap_tick.tick() => {
                        self.am.sweep_expired();
                        self.save_quota_snapshot_now();
                    }
                    _ = sweep_tick.tick() => {
                        if !self.codex_dot_enabled() {
                            self.am.refresh_lapsed_tokens().await;
                        }
                        self.heal_auth_revoked_agy().await;
                    }
                    _ = async {
                        if let Some(ref mut wt) = warmup_tick {
                            wt.tick().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        self.am.sweep_expired();
                        if auto_poll_quotas {
                            self.refresh_stale_quotas().await;
                        }
                    }
                }
            }
        })
    }
}

/// Settle delay before the one-shot startup quota refresh.
const STARTUP_SETTLE: Duration = Duration::from_millis(1500);

/// The periodic quota-poll clock for `warmupIntervalMs` (`0` = no cadence; floor 10 s).
fn warmup_ticker(warmup_ms: u64) -> Option<tokio::time::Interval> {
    (warmup_ms > 0).then(|| tokio::time::interval(Duration::from_millis(warmup_ms.max(10_000))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use teamproxy_core::config::AccountConfig;
    use teamproxy_testkit::{never_finishes, wait_until, within};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Debug, Clone)]
    struct Seen {
        target: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }
    }

    struct Reply {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: String,
        /// Answer only once the test closes this semaphore (a reply held in flight).
        gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    fn reply(status: u16, body: &str) -> Reply {
        Reply {
            status,
            headers: Vec::new(),
            body: body.to_string(),
            gate: None,
        }
    }

    struct Mock {
        port: u16,
        seen: Arc<Mutex<Vec<Seen>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Mock {
        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.port)
        }
        fn hits(&self, prefix: &str) -> usize {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|s| s.target.starts_with(prefix))
                .count()
        }
    }

    /// Loopback HTTP/1.1 upstream (no external traffic; aborted on drop).
    async fn mock<F>(handler: F) -> Mock
    where
        F: Fn(&Seen) -> Reply + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let seen2 = seen.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let handler = handler.clone();
                let seen = seen2.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let Ok(n) = s.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let mut lines = head.split("\r\n");
                    let target = lines
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string();
                    let headers: Vec<(String, String)> = lines
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                        .collect();
                    let len = headers
                        .iter()
                        .find(|(k, _)| k == "content-length")
                        .and_then(|(_, v)| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    while buf.len() < head_end + len {
                        let Ok(n) = s.read(&mut chunk).await else { return };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let end = (head_end + len).min(buf.len());
                    let req = Seen {
                        target,
                        headers,
                        body: String::from_utf8_lossy(&buf[head_end..end]).to_string(),
                    };
                    let r = handler(&req);
                    seen.lock().unwrap().push(req);
                    if let Some(gate) = &r.gate {
                        let _ = gate.acquire().await;
                    }
                    let mut out = format!("HTTP/1.1 {} X\r\ncontent-type: application/json\r\n", r.status);
                    for (k, v) in &r.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str(&format!(
                        "content-length: {}\r\nconnection: close\r\n\r\n{}",
                        r.body.len(),
                        r.body
                    ));
                    let _ = s.write_all(out.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        Mock { port, seen, task }
    }

    fn oauth(name: &str, pool: PoolKind) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            account_type: "oauth".to_string(),
            provider: Some(pool.as_provider_str().to_string()),
            access_token: Some(format!("tok-{name}")),
            refresh_token: Some(format!("rt-{name}")),
            expires_at: Some(now_ms() + 86_400_000),
            enabled: Some(true),
            ..Default::default()
        }
    }

    fn config(pool: PoolKind, upstream: &str, accounts: Vec<AccountConfig>) -> TeamProxyConfig {
        let mut cfg = TeamProxyConfig::create_default(pool);
        cfg.upstream = Some(upstream.to_string());
        cfg.accounts = accounts;
        cfg
    }

    fn controller(cfg: &TeamProxyConfig) -> WarmupController {
        WarmupController::new(AccountManager::from_config(cfg), cfg, None)
    }

    fn id_of(w: &WarmupController, name: &str) -> u64 {
        w.am.list_all_accounts()
            .into_iter()
            .find(|a| a.name == name)
            .unwrap()
            .id
    }

    fn iso_in(ms: i64) -> String {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms() + ms)
            .unwrap()
            .to_rfc3339()
    }

    fn template(model: &str, elicits: bool) -> ProbeTemplate {
        ProbeTemplate {
            model: model.to_string(),
            version: "2023-06-01".to_string(),
            beta: None,
            system: None,
            elicits_model_weekly: elicits,
            provisional: false,
        }
    }

    #[test]
    fn usage_report_is_never_derived_for_a_custom_upstream() {
        let cfg = config(PoolKind::Anthropic, "http://127.0.0.1:9", vec![]);
        assert_eq!(controller(&cfg).settings().anthropic_usage_url, None);
        let real = config(PoolKind::Anthropic, "https://api.anthropic.com", vec![]);
        assert_eq!(
            controller(&real).settings().anthropic_usage_url.as_deref(),
            Some("https://api.anthropic.com/api/oauth/usage")
        );
        let mut off = real.clone();
        off.extra.insert("oauthUsageUrl".to_string(), json!(false));
        assert_eq!(controller(&off).settings().anthropic_usage_url, None);
        let mut no_warmup = real.clone();
        no_warmup.active_warmup = Some(false);
        assert_eq!(controller(&no_warmup).settings().anthropic_usage_url, None);
    }

    #[tokio::test]
    async fn background_poll_skips_freshly_measured_accounts() {
        let body = json!({ "seven_day": { "utilization": 10.0, "resets_at": iso_in(86_400_000) } }).to_string();
        let up = mock(move |_| reply(200, &body)).await;
        let mut cfg = config(
            PoolKind::Anthropic,
            "http://127.0.0.1:9",
            vec![oauth("fresh", PoolKind::Anthropic), oauth("stale", PoolKind::Anthropic)],
        );
        cfg.anthropic_usage_url = Some(up.url("/api/oauth/usage"));
        let w = controller(&cfg);
        let mut h = http::HeaderMap::new();
        h.insert("anthropic-ratelimit-unified-7d-utilization", "0.1".parse().unwrap());
        w.am.update_quota(id_of(&w, "fresh"), &h, Some(200));

        w.refresh_stale_quotas().await;
        let seen = up.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].header("authorization"), Some("Bearer tok-stale"));
    }

    #[tokio::test]
    async fn only_an_explicit_null_five_hour_marks_no_session_window() {
        let idle = json!({
            "five_hour": { "utilization": 0.0, "resets_at": null },
            "seven_day": { "utilization": 10.0, "resets_at": iso_in(86_400_000) },
        })
        .to_string();
        let ultra = json!({
            "five_hour": null,
            "seven_day": { "utilization": 10.0, "resets_at": iso_in(86_400_000) },
        })
        .to_string();
        let up = mock(move |req| {
            if req.header("authorization") == Some("Bearer tok-ultra") {
                reply(200, &ultra)
            } else {
                reply(200, &idle)
            }
        })
        .await;
        let mut cfg = config(
            PoolKind::Anthropic,
            "http://127.0.0.1:9",
            vec![oauth("idle", PoolKind::Anthropic), oauth("ultra", PoolKind::Anthropic)],
        );
        cfg.anthropic_usage_url = Some(up.url("/u"));
        let w = controller(&cfg);
        let res = w.refresh_quota_all().await;
        assert_eq!(res["measured"], 2, "{res}");
        let views = w.am.get_status(true);
        let stated = |i: usize| views["accounts"][i]["quota"]["sessionWindowStated"].clone();
        assert_ne!(stated(0), json!(false), "an idle 5h window was read as Ultra");
        assert_eq!(stated(0), json!(true));
        assert_eq!(views["accounts"][0]["quota"]["unified5h"], json!(0.0));
        assert_eq!(stated(1), json!(false));
    }

    #[tokio::test]
    async fn usage_report_429_backs_off_even_a_forced_refresh() {
        let up = mock(|_| Reply {
            status: 429,
            headers: vec![("retry-after", "120".to_string())],
            body: String::new(),
            gate: None,
        })
        .await;
        let mut cfg = config(PoolKind::Anthropic, "http://127.0.0.1:9", vec![oauth("a", PoolKind::Anthropic)]);
        cfg.anthropic_usage_url = Some(up.url("/u"));
        let w = controller(&cfg);
        let acct = w.account_by_id(id_of(&w, "a")).unwrap();
        assert!(w.refresh_anthropic_usage(&acct, true).await.is_err());
        assert!(w.refresh_anthropic_usage(&acct, true).await.is_err());
        assert_eq!(up.hits("/u"), 1);
        let until = w.inner.lock().unwrap().anthropic_usage_backoff[&acct.id];
        assert!(until >= now_ms() + 110_000, "back-off follows Retry-After");
    }

    #[tokio::test]
    async fn overlapping_reloads_join_one_pass() {
        let up = mock(|_| Reply {
            status: 200,
            headers: Vec::new(),
            body: json!({ "rate_limit": { "primary_window": {
                "window_minutes": 300, "used_percent": 10.0, "reset_after_seconds": 3600 } } })
            .to_string(),
            gate: None,
        })
        .await;
        let cfg = config(
            PoolKind::Codex,
            &up.url("/backend-api/codex"),
            vec![oauth("c1", PoolKind::Codex), oauth("c2", PoolKind::Codex)],
        );
        let w = controller(&cfg);
        // Both calls are polled before the pass task first runs (one current-thread runtime): the
        // second finds the first's pass in flight, however fast the upstream answers.
        let (a, b) = tokio::join!(w.refresh_quota_all(), w.refresh_quota_all());
        assert_eq!(a, b);
        assert_eq!(a["measured"], 2, "{a}");
        assert_eq!(up.hits("/backend-api/wham/usage"), 2, "each account polled once");
        // A later call starts a new pass.
        let _ = w.refresh_quota_all().await;
        assert_eq!(up.hits("/backend-api/wham/usage"), 4);
    }

    #[tokio::test]
    async fn refused_window_model_falls_back_to_the_plain_template() {
        let up = mock(|req| {
            if req.body.contains("claude-fable-x") {
                reply(404, r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-fable-x"}}"#)
            } else {
                Reply {
                    status: 200,
                    headers: vec![("anthropic-ratelimit-unified-5h-utilization", "0.2".to_string())],
                    body: "{}".to_string(),
                    gate: None,
                }
            }
        })
        .await;
        let mut acct = oauth("k", PoolKind::Anthropic);
        acct.account_type = "apikey".to_string();
        acct.access_token = None;
        acct.refresh_token = None;
        acct.api_key = Some("sk-k".to_string());
        let cfg = config(PoolKind::Anthropic, &up.url(""), vec![acct]);
        let w = controller(&cfg);
        w.commit_probe_template("claude-fable-x", "2023-06-01", None, None, true);
        w.commit_probe_template("claude-plain", "2023-06-01", None, None, false);
        let res = w.refresh_quota_all().await;
        assert_eq!(res["measured"], 1, "{res}");
        let seen = up.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].body.contains("claude-fable-x"));
        assert!(seen[1].body.contains("claude-plain"));
        assert_eq!(seen[1].header("x-api-key"), Some("sk-k"));
        let st = w.am.get_status(true);
        assert_eq!(st["accounts"][0]["unsupportedModels"], json!(["claude-fable-x"]));
    }

    #[tokio::test]
    async fn refused_fable_swap_falls_back_and_a_model_only_429_keeps_the_account() {
        let up = mock(|req| {
            if req.header("authorization") == Some("Bearer tok-swapfail") && req.body.contains("claude-fable-5-1") {
                return reply(400, r#"{"type":"error","error":{"type":"invalid_request_error","message":"no"}}"#);
            }
            if req.header("authorization") == Some("Bearer tok-fable429") {
                return Reply {
                    status: 429,
                    headers: vec![
                        ("anthropic-ratelimit-unified-status", "rejected".to_string()),
                        ("anthropic-ratelimit-unified-5h-utilization", "0.1".to_string()),
                        ("anthropic-ratelimit-unified-7d-utilization", "0.2".to_string()),
                        ("anthropic-ratelimit-unified-7d_oi-utilization", "1.0".to_string()),
                        (
                            "anthropic-ratelimit-unified-7d_oi-reset",
                            ((now_ms() + 86_400_000) / 1000).to_string(),
                        ),
                    ],
                    body: "{}".to_string(),
                    gate: None,
                };
            }
            Reply {
                status: 200,
                headers: vec![("anthropic-ratelimit-unified-5h-utilization", "0.3".to_string())],
                body: "{}".to_string(),
                gate: None,
            }
        })
        .await;
        let cfg = config(
            PoolKind::Anthropic,
            &up.url(""),
            vec![oauth("swapfail", PoolKind::Anthropic), oauth("fable429", PoolKind::Anthropic)],
        );
        let w = controller(&cfg);
        w.commit_probe_template("claude-plain", "2023-06-01", None, None, false);
        let res = w.refresh_quota_all().await;
        assert_eq!(res["measured"], 2, "{res}");
        let seen = up.seen.lock().unwrap().clone();
        let swapfail: Vec<_> = seen
            .iter()
            .filter(|s| s.header("authorization") == Some("Bearer tok-swapfail"))
            .collect();
        assert_eq!(swapfail.len(), 2, "swap, then the committed template");
        assert!(swapfail[0].body.contains("claude-fable-5-1"));
        assert!(swapfail[0].body.contains(CLAUDE_CODE_SYSTEM_MARKER));
        assert!(swapfail[1].body.contains("claude-plain"));
        let fable429_id = id_of(&w, "fable429");
        assert!(!w.am.is_exhausted(fable429_id), "a Fable-window 429 parked the whole account");
        assert!(w.am.is_model_exhausted(fable429_id, Some("claude-fable-5-1")));
    }

    #[tokio::test]
    async fn codex_fast_lane_is_single_flight_and_paced() {
        let up = mock(|_| Reply {
            status: 200,
            headers: Vec::new(),
            body: json!({ "rate_limit": { "primary_window": {
                "window_minutes": 300, "used_percent": 10.0, "reset_after_seconds": 3600 } } })
            .to_string(),
            gate: None,
        })
        .await;
        let cfg = config(PoolKind::Codex, &up.url("/backend-api/codex"), vec![oauth("c", PoolKind::Codex)]);
        let w = controller(&cfg);
        let id = id_of(&w, "c");
        let refreshing = || !w.inner.lock().unwrap().usage_refreshing.is_empty();
        w.maybe_refresh_codex_usage(id);
        assert!(refreshing(), "the first call starts a refresh");
        // In flight: a second call starts nothing.
        w.maybe_refresh_codex_usage(id);
        wait_until("the refresh to finish", || !refreshing()).await;
        assert!(w.am.account_quota(id).unwrap().codex_usage_at.is_some());
        // Just measured: paced, nothing starts.
        w.maybe_refresh_codex_usage(id);
        assert!(!refreshing(), "a paced call starts no refresh");
        assert_eq!(up.hits("/backend-api/wham/usage"), 1);
    }

    #[tokio::test]
    async fn codex_watchdog_confirms_then_parks_but_never_re_marks_a_parked_account() {
        let refreshes = Arc::new(AtomicUsize::new(0));
        let r2 = refreshes.clone();
        let up = mock(move |req| {
            if req.target.starts_with("/oauth/token") {
                r2.fetch_add(1, Ordering::SeqCst);
                reply(200, r#"{"access_token":"fresh","expires_in":3600}"#)
            } else {
                reply(401, r#"{"error":"revoked"}"#)
            }
        })
        .await;
        let mut cfg = config(
            PoolKind::Codex,
            &up.url("/backend-api/codex"),
            vec![oauth("bad", PoolKind::Codex), oauth("good", PoolKind::Codex), oauth("parked", PoolKind::Codex)],
        );
        cfg.codex_auth_failure_threshold = Some(1);
        cfg.warmup_interval_ms = Some(0);
        cfg.codex_token_url = Some(up.url("/oauth/token"));
        let w = controller(&cfg);
        let parked = id_of(&w, "parked");
        w.am.mark_authentication_error(parked, "subscription-ended");
        let bad = w.account_by_id(id_of(&w, "bad")).unwrap();
        assert!(w.refresh_codex_account(&bad).await.is_err());
        let st = w.account_views();
        assert!(st.get("bad").is_error());
        assert_eq!(st.get("bad").error_reason.as_deref(), Some("auth-revoked"));
        assert_eq!(refreshes.load(Ordering::SeqCst), 1, "one forced refresh before the confirm");

        let parked_acct = w.account_by_id(parked).unwrap();
        let _ = w.refresh_codex_account(&parked_acct).await;
        assert_eq!(
            w.account_views().get("parked").error_reason.as_deref(),
            Some("subscription-ended")
        );
    }

    #[tokio::test]
    async fn grok_reload_uses_the_configured_client_version_fallback() {
        let up = mock(|_| reply(200, r#"{"userId":"u","subscriptionTier":"SuperGrok"}"#)).await;
        let mut cfg = config(PoolKind::Grok, &up.url(""), vec![oauth("g", PoolKind::Grok)]);
        cfg.grok_upstream = Some(up.url(""));
        cfg.grok_client_version = Some("9.9.9".to_string());
        let w = controller(&cfg);
        let res = w.refresh_quota_all().await;
        assert_eq!(res["measured"], 1, "{res}");
        let seen = up.seen.lock().unwrap().clone();
        assert_eq!(seen[0].header("x-grok-client-version"), Some("9.9.9"));
        w.record_grok_client_version("1.2.3");
        let _ = w.refresh_quota_all().await;
        assert_eq!(
            up.seen.lock().unwrap()[1].header("x-grok-client-version"),
            Some("1.2.3")
        );
    }

    #[tokio::test]
    async fn snapshot_writes_coalesce_and_flush_lands_the_latest() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("teamclaude.json");
        let cfg = config(PoolKind::Anthropic, "http://127.0.0.1:9", vec![oauth("a", PoolKind::Anthropic)]);
        let w = WarmupController::new(AccountManager::from_config(&cfg), &cfg, Some(cfg_path.clone()));
        for _ in 0..20 {
            w.save_quota_snapshot_now();
        }
        w.commit_probe_template("claude-latest", "2023-06-01", None, None, false);
        w.flush_quota_snapshot().await;
        let text = std::fs::read_to_string(get_quota_cache_path(&cfg_path)).unwrap();
        assert!(text.contains("claude-latest"), "{text}");
    }

    #[tokio::test]
    async fn startup_poll_runs_even_with_the_periodic_poll_off() {
        let up = mock(|_| Reply {
            status: 200,
            headers: Vec::new(),
            body: json!({ "rate_limit": { "primary_window": {
                "window_minutes": 300, "used_percent": 10.0, "reset_after_seconds": 3600 } } })
            .to_string(),
            gate: None,
        })
        .await;
        let mut cfg = config(PoolKind::Codex, &up.url("/backend-api/codex"), vec![oauth("c", PoolKind::Codex)]);
        cfg.warmup_interval_ms = Some(0);
        let w = controller(&cfg);
        let (shut_tx, shut_rx) = watch::channel(false);
        let handle = w.clone().spawn_background(3_600_000, true, shut_rx);
        wait_until("the startup poll", || up.hits("/backend-api/wham/usage") > 0).await;
        let _ = shut_tx.send(true);
        within("the background loop stopping on shutdown", handle).await.unwrap();
        assert_eq!(up.hits("/backend-api/wham/usage"), 1, "one startup poll, no periodic one");
    }

    #[tokio::test(start_paused = true)]
    async fn startup_lapsed_token_sweep_runs_even_with_warmup_interval_zero() {
        let up = mock(|req| {
            if req.target == "/oauth2/token" {
                reply(
                    200,
                    r#"{"access_token":"grok-fresh","refresh_token":"rt-grok-fresh","expires_in":3600}"#,
                )
            } else {
                reply(404, "{}")
            }
        })
        .await;
        let mut acct = oauth("g", PoolKind::Grok);
        acct.expires_at = Some(now_ms() - 60_000);
        let mut cfg = config(PoolKind::Grok, &up.url(""), vec![acct]);
        cfg.warmup_interval_ms = Some(0);
        cfg.grok_token_url = Some(up.url("/oauth2/token"));
        let w = controller(&cfg);
        let (shut_tx, shut_rx) = watch::channel(false);
        let started = tokio::time::Instant::now();
        let handle = w.clone().spawn_background(3_600_000, true, shut_rx);
        wait_until("startup lapsed-token refresh", || up.hits("/oauth2/token") > 0).await;
        let elapsed = started.elapsed();
        let _ = shut_tx.send(true);
        within("background loop stopping on shutdown", handle).await.unwrap();
        assert!(
            elapsed < Duration::from_secs(60),
            "lapsed-token sweep must run at startup rather than waiting for the periodic sweep (elapsed={elapsed:?})"
        );
        assert_eq!(up.hits("/oauth2/token"), 1, "startup sweep must refresh the lapsed OAuth token");
        let live = w.am.list_all_accounts()[0].clone();
        assert_eq!(live.credential, "grok-fresh");
        assert_eq!(live.refresh_token.as_deref(), Some("rt-grok-fresh"));
    }

    #[tokio::test]
    async fn a_reload_caller_hanging_up_never_strands_the_pass_holding_a_refresh_lock() {
        // The token answer is held until the caller has hung up.
        let token_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = token_gate.clone();
        let up = mock(move |req| {
            if req.target.contains("token") {
                Reply {
                    status: 200,
                    headers: Vec::new(),
                    body: json!({ "access_token": "new", "refresh_token": "rt2", "expires_in": 3600 })
                        .to_string(),
                    gate: Some(gate.clone()),
                }
            } else {
                reply(
                    200,
                    &json!({ "rate_limit": { "primary_window": {
                        "window_minutes": 300, "used_percent": 10.0, "reset_after_seconds": 3600 } } })
                    .to_string(),
                )
            }
        })
        .await;
        let mut a = oauth("c1", PoolKind::Codex);
        a.expires_at = Some(now_ms() + 60_000); // due: the pass refreshes it first
        let mut cfg = config(PoolKind::Codex, &up.url("/backend-api/codex"), vec![a]);
        cfg.codex_token_url = Some(up.url("/oauth/token"));
        let w = controller(&cfg);
        let id = id_of(&w, "c1");
        // The caller hangs up mid-pass: the held token answer can never come before.
        never_finishes("the reload pass behind a held token answer", w.refresh_quota_all()).await;
        token_gate.close();
        let _ = within("a refresh after the dropped reload caller (lock not stranded)", w.am.ensure_token_fresh(id, true)).await;
        // The orphaned pass still finished and freed the single-flight slot.
        wait_until("the pass itself clearing the single-flight slot", || {
            w.inner.lock().unwrap().quota_reload.is_none()
        })
        .await;
        assert!(up.hits("/backend-api/wham/usage") >= 1);
    }

    #[tokio::test]
    async fn remeasure_account_polls_only_that_account() {
        let up = mock(|_| {
            reply(
                200,
                &json!({ "rate_limit": { "primary_window": {
                    "window_minutes": 300, "used_percent": 10.0, "reset_after_seconds": 3600 } } })
                .to_string(),
            )
        })
        .await;
        let cfg = config(
            PoolKind::Codex,
            &up.url("/backend-api/codex"),
            vec![oauth("c1", PoolKind::Codex), oauth("c2", PoolKind::Codex)],
        );
        let w = controller(&cfg);
        assert!(w.remeasure_account(id_of(&w, "c2")).await);
        let seen = up.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].header("authorization"), Some("Bearer tok-c2"));
        assert!(!w.remeasure_account(9_999).await, "unknown account");

        let grok = config(PoolKind::Grok, &up.url(""), vec![oauth("g", PoolKind::Grok)]);
        let wg = controller(&grok);
        assert!(!wg.remeasure_account(id_of(&wg, "g")).await, "grok has no quota to poll");
    }

    #[test]
    fn probe_body_carries_the_claude_code_line_only_when_due() {
        let mut t = template("m", false);
        assert!(build_probe_body(&t, "m", false).get("system").is_none());
        assert_eq!(build_probe_body(&t, "m", true)["system"], json!(CLAUDE_CODE_SYSTEM_MARKER));
        t.system = Some(json!([{ "type": "text", "text": format!("{CLAUDE_CODE_SYSTEM_MARKER} extra") }]));
        assert_eq!(build_probe_body(&t, "m", false)["system"], json!(CLAUDE_CODE_SYSTEM_MARKER));
        t.system = Some(json!("custom"));
        assert_eq!(build_probe_body(&t, "x", false)["system"], json!("custom"));
        assert_eq!(build_probe_body(&t, "x", false)["model"], json!("x"));
    }

    fn codex_usage_body() -> String {
        json!({ "rate_limit": { "primary_window": {
            "window_minutes": 300, "used_percent": 10.0, "reset_after_seconds": 3600 } } })
        .to_string()
    }

    #[tokio::test]
    async fn apply_config_swaps_in_reloaded_settings() {
        let old = mock(|_| reply(200, &codex_usage_body())).await;
        let new = mock(|_| reply(200, &codex_usage_body())).await;
        let cfg = config(PoolKind::Codex, &old.url("/backend-api/codex"), vec![oauth("c", PoolKind::Codex)]);
        let w = controller(&cfg);
        let rev = *w.settings_rev.borrow();

        // An unchanged config is not a change (the background loop is not woken).
        w.apply_config(&cfg);
        assert_eq!(*w.settings_rev.borrow(), rev);

        let mut reloaded = cfg.clone();
        reloaded.upstream = Some(new.url("/backend-api/codex"));
        reloaded.warmup_interval_ms = Some(120_000);
        reloaded.codex_auth_failure_threshold = Some(7);
        w.apply_config(&reloaded);
        assert_ne!(*w.settings_rev.borrow(), rev, "a change wakes the background loop");
        let s = w.settings();
        assert_eq!(s.warmup_interval_ms, 120_000);
        assert_eq!(s.codex_auth_failure_threshold, 7);

        let res = w.refresh_quota_all().await;
        assert_eq!(res["measured"], 1, "{res}");
        assert_eq!(old.hits("/backend-api/wham/usage"), 0, "the old upstream is not polled");
        assert_eq!(new.hits("/backend-api/wham/usage"), 1);

        // Anthropic: the usage-report URL follows the reload too (and turns off with warmup).
        let mut a = config(PoolKind::Anthropic, "https://api.anthropic.com", vec![]);
        let wa = controller(&a);
        assert!(wa.settings().anthropic_usage_url.is_some());
        a.active_warmup = Some(false);
        wa.apply_config(&a);
        assert_eq!(wa.settings().anthropic_usage_url, None);
        assert!(!wa.settings().active_warmup);
    }

    #[tokio::test]
    async fn reload_slot_guard_frees_the_slot_on_panic_and_cancel_but_not_a_newer_pass() {
        let w = controller(&config(PoolKind::Codex, "http://127.0.0.1:9", vec![]));
        let occupy = |seq: u64| {
            let pass: QuotaReload = async { json!({}) }.boxed().shared();
            let mut inner = w.inner.lock().unwrap();
            inner.quota_reload_seq = seq;
            inner.quota_reload = Some((seq, pass));
        };
        let slot_seq = || w.inner.lock().unwrap().quota_reload.as_ref().map(|(s, _)| *s);

        // A pass that panics.
        occupy(1);
        let guard = QuotaReloadSlot { inner: w.inner.clone(), seq: 1 };
        let panicked = tokio::spawn(async move {
            let _slot = guard;
            panic!("quota pass blew up");
        })
        .await;
        assert!(panicked.unwrap_err().is_panic());
        assert_eq!(slot_seq(), None, "a panicked pass must not wedge the slot");

        // A pass whose task is cancelled mid-way.
        occupy(2);
        let guard = QuotaReloadSlot { inner: w.inner.clone(), seq: 2 };
        let task = tokio::spawn(async move {
            let _slot = guard;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(slot_seq(), None, "a cancelled pass must not wedge the slot");

        // A stale guard leaves a newer pass's slot alone.
        occupy(4);
        drop(QuotaReloadSlot { inner: w.inner.clone(), seq: 3 });
        assert_eq!(slot_seq(), Some(4));
    }

    #[tokio::test]
    async fn reload_after_a_finished_pass_starts_a_fresh_one() {
        let up = mock(|_| reply(200, &codex_usage_body())).await;
        let cfg = config(PoolKind::Codex, &up.url("/backend-api/codex"), vec![oauth("c", PoolKind::Codex)]);
        let w = controller(&cfg);
        assert_eq!(w.refresh_quota_all().await["measured"], 1);
        assert!(w.inner.lock().unwrap().quota_reload.is_none(), "slot freed when the pass ends");
        assert_eq!(w.refresh_quota_all().await["measured"], 1);
        assert_eq!(up.hits("/backend-api/wham/usage"), 2);
    }

    #[tokio::test]
    async fn manual_remeasure_refreshes_a_lapsing_anthropic_token_first() {
        let usage = json!({ "seven_day": { "utilization": 10.0, "resets_at": iso_in(86_400_000) } }).to_string();
        let up = mock(move |req| {
            if req.target.starts_with("/oauth/token") {
                reply(
                    200,
                    &json!({ "access_token": "tok-new", "refresh_token": "rt-new", "expires_in": 28_800 })
                        .to_string(),
                )
            } else {
                reply(200, &usage)
            }
        })
        .await;
        let mut acct = oauth("a", PoolKind::Anthropic);
        acct.expires_at = Some(now_ms() + 60_000); // inside the 5-minute skew: measuring would skip it
        let mut cfg = config(PoolKind::Anthropic, "http://127.0.0.1:9", vec![acct]);
        cfg.anthropic_usage_url = Some(up.url("/api/oauth/usage"));
        cfg.anthropic_token_url = Some(up.url("/oauth/token"));
        let w = controller(&cfg);
        assert!(w.remeasure_account(id_of(&w, "a")).await);
        let seen = up.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].target.starts_with("/oauth/token"), "{seen:?}");
        assert_eq!(seen[1].header("authorization"), Some("Bearer tok-new"));
    }

    #[test]
    fn fable_swap_skips_a_model_this_account_was_refused() {
        let cfg = config(
            PoolKind::Anthropic,
            "http://127.0.0.1:9",
            vec![oauth("a", PoolKind::Anthropic), oauth("b", PoolKind::Anthropic)],
        );
        let w = controller(&cfg);
        w.commit_probe_template("claude-plain", "2023-06-01", None, None, false);
        let (a, b) = (id_of(&w, "a"), id_of(&w, "b"));
        w.am
            .mark_model_unsupported(a, DEFAULT_MODEL_WEEKLY_PROBE_MODEL, ANTHROPIC_MODEL_NOT_FOUND_TTL_MS);
        assert_eq!(w.model_weekly_model(a), None, "a refused swap model is not probed again");
        assert_eq!(
            w.model_weekly_model(b),
            Some(Some(DEFAULT_MODEL_WEEKLY_PROBE_MODEL.to_string()))
        );
    }

    #[tokio::test]
    async fn background_usage_poll_and_probe_do_not_count_as_served_requests() {
        let usage = json!({ "seven_day": { "utilization": 10.0, "resets_at": iso_in(86_400_000) } }).to_string();
        let up = mock(move |req| {
            if req.target.starts_with("/api/oauth/usage") {
                reply(200, &usage)
            } else {
                Reply {
                    status: 200,
                    headers: vec![("anthropic-ratelimit-unified-5h-utilization", "0.2".to_string())],
                    body: "{}".to_string(),
                    gate: None,
                }
            }
        })
        .await;
        let mut key = oauth("k", PoolKind::Anthropic);
        key.account_type = "apikey".to_string();
        key.access_token = None;
        key.refresh_token = None;
        key.api_key = Some("sk-k".to_string());
        let mut cfg = config(PoolKind::Anthropic, &up.url(""), vec![oauth("o", PoolKind::Anthropic), key]);
        cfg.anthropic_usage_url = Some(up.url("/api/oauth/usage"));
        let w = controller(&cfg);
        w.commit_probe_template("claude-plain", "2023-06-01", None, None, false);
        // OAuth account: usage report; API-key account: warmup probe.
        let res = w.refresh_quota_all().await;
        assert_eq!(res["measured"], 2, "{res}");
        assert!(up.hits("/api/oauth/usage") >= 1 && up.hits("/v1/messages") >= 1);
        let st = w.am.get_status(true);
        for i in 0..2 {
            let acct = &st["accounts"][i];
            assert_eq!(acct["usage"]["totalRequests"], json!(0), "{acct}");
            assert!(acct["usage"]["lastUsed"].is_null(), "{acct}");
            assert!(acct["quota"]["updatedAt"].is_i64(), "the measurement still landed: {acct}");
        }
    }

    #[tokio::test]
    async fn startup_refresh_is_joined_on_shutdown_not_left_running() {
        let usage_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = usage_gate.clone();
        let up = mock(move |_| Reply {
            status: 200,
            headers: Vec::new(),
            body: codex_usage_body(),
            gate: Some(gate.clone()),
        })
        .await;
        let mut cfg = config(PoolKind::Codex, &up.url("/backend-api/codex"), vec![oauth("c", PoolKind::Codex)]);
        cfg.warmup_interval_ms = Some(0);
        let w = controller(&cfg);
        let id = id_of(&w, "c");
        let (shut_tx, shut_rx) = watch::channel(false);
        let mut handle = w.clone().spawn_background(3_600_000, true, shut_rx);
        // Past the settle delay the startup poll is in flight: the mock holds its answer.
        wait_until("the startup poll", || up.hits("/backend-api/wham/usage") > 0).await;
        let _ = shut_tx.send(true);
        never_finishes("the background loop while the startup poll is in flight", &mut handle).await;
        usage_gate.close();
        within("the background loop stopping on shutdown", handle).await.unwrap();
        assert_eq!(up.hits("/backend-api/wham/usage"), 1);
        // The loop ended only after the startup work did: its measurement is already in.
        assert!(
            w.am.account_quota(id).and_then(|q| q.codex_usage_at).is_some(),
            "startup refresh outlived the background loop"
        );
    }

    #[tokio::test]
    async fn detached_quota_reload_is_joined_on_shutdown() {
        let token_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = token_gate.clone();
        let up = mock(move |req| {
            if req.target == "/token" {
                Reply {
                    status: 200,
                    headers: Vec::new(),
                    body: json!({
                        "access_token": "codex-fresh",
                        "refresh_token": "rt-fresh",
                        "expires_in": 3600
                    })
                    .to_string(),
                    gate: Some(gate.clone()),
                }
            } else {
                reply(200, &codex_usage_body())
            }
        })
        .await;
        let mut acct = oauth("c", PoolKind::Codex);
        acct.expires_at = Some(now_ms() - 60_000);
        let mut cfg = config(PoolKind::Codex, &up.url("/backend-api/codex"), vec![acct]);
        cfg.warmup_interval_ms = Some(0);
        cfg.codex_token_url = Some(up.url("/token"));
        let w = controller(&cfg);
        let id = id_of(&w, "c");

        let (shut_tx, shut_rx) = watch::channel(false);
        let mut bg = w.clone().spawn_background(3_600_000, false, shut_rx);

        // Start a manual quota reload, then drop the caller (simulating HTTP client disconnect)
        // while the detached pass is mid-token-refresh.
        let w_caller = w.clone();
        let caller = tokio::spawn(async move { w_caller.refresh_quota_all().await });
        wait_until("detached reload reaches token endpoint", || up.hits("/token") > 0).await;
        caller.abort();
        let _ = caller.await;

        let _ = shut_tx.send(true);
        never_finishes(
            "background loop while detached quota reload is in flight",
            &mut bg,
        )
        .await;

        token_gate.close();
        within("background loop finishes after detached quota reload", bg)
            .await
            .unwrap();

        assert_eq!(up.hits("/token"), 1);
        assert_eq!(up.hits("/backend-api/wham/usage"), 1);
        assert_eq!(w.am.list_all_accounts()[0].credential, "codex-fresh");
        assert!(
            w.am.account_quota(id).and_then(|q| q.codex_usage_at).is_some(),
            "detached reload must complete before shutdown exits"
        );
    }

    #[tokio::test]
    async fn shutdown_during_the_startup_settle_skips_the_startup_refresh() {
        let up = mock(|_| reply(200, &codex_usage_body())).await;
        let mut cfg = config(PoolKind::Codex, &up.url("/backend-api/codex"), vec![oauth("c", PoolKind::Codex)]);
        cfg.warmup_interval_ms = Some(0);
        let w = controller(&cfg);
        let (shut_tx, shut_rx) = watch::channel(false);
        let started = std::time::Instant::now();
        let handle = w.clone().spawn_background(3_600_000, true, shut_rx);
        // Sent before the loop first runs, so it lands inside the settle delay.
        let _ = shut_tx.send(true);
        within("the background loop stopping on shutdown", handle).await.unwrap();
        assert!(started.elapsed() < STARTUP_SETTLE, "shutdown is not held up by the settle delay");
        // The loop joins the startup task before it ends: no poll can still come.
        assert_eq!(up.hits("/backend-api/wham/usage"), 0, "no startup poll after shutdown");
    }

    #[tokio::test]
    async fn auth_revoked_agy_account_heals_only_on_a_fresh_token_and_a_quota_200_paced_per_account() {
        let refresh_ok = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ok = refresh_ok.clone();
        let reset = iso_in(3_600_000);
        let up = mock(move |s| {
            if s.target == "/token" {
                return if ok.load(Ordering::SeqCst) {
                    reply(200, r#"{"access_token":"agy-new","expires_in":3600}"#)
                } else {
                    reply(503, r#"{"error":"backend_error"}"#)
                };
            }
            if s.target == "/v1internal:retrieveUserQuotaSummary" {
                return reply(
                    200,
                    &json!({ "groups": [{ "displayName": "Gemini", "buckets": [
                        { "bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.6, "resetTime": reset }
                    ] }] })
                    .to_string(),
                );
            }
            reply(404, "{}")
        })
        .await;
        let mut cfg = config(PoolKind::Agy, &up.url(""), vec![oauth("a", PoolKind::Agy)]);
        cfg.agy_token_url = Some(up.url("/token"));
        cfg.agy_oauth_client_id = Some("test-agy-client-id".to_string());
        cfg.agy_oauth_client_secret = Some("test-agy-client-secret".to_string());
        let w = controller(&cfg);
        let id = id_of(&w, "a");
        w.am.mark_authentication_error(id, "auth-revoked");
        let reason = |w: &WarmupController| w.am.get_status(true)["accounts"][0]["errorReason"].clone();

        // A failed refresh changes nothing and never reaches the quota call.
        assert_eq!(w.heal_auth_revoked_agy().await, 0);
        assert_eq!(reason(&w), "auth-revoked");
        assert_eq!(up.hits("/token"), 1);
        assert_eq!(up.hits("/v1internal:retrieveUserQuotaSummary"), 0);

        // Paced: the next sweep inside the retry window does not try again.
        refresh_ok.store(true, Ordering::SeqCst);
        assert_eq!(w.heal_auth_revoked_agy().await, 0);
        assert_eq!(up.hits("/token"), 1);

        // Past the window: fresh token + quota 200 heal the account.
        w.inner.lock().unwrap().agy_heal_attempt_at.insert(id, now_ms() - REFRESH_SWEEP_RETRY_MS);
        assert_eq!(w.heal_auth_revoked_agy().await, 1);
        let st = w.am.get_status(true);
        assert_eq!(st["accounts"][0]["status"], "active", "{st}");
        let quota_call = up
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.target == "/v1internal:retrieveUserQuotaSummary")
            .cloned()
            .unwrap();
        assert_eq!(quota_call.header("authorization"), Some("Bearer agy-new"));
        assert!(w.am.agy_quota_at(id).is_some(), "the healing reading is kept");
        assert!(w.am.auth_revoked_agy_accounts().is_empty());
    }
}
