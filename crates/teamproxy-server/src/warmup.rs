//! Active warmup probe templates (2-slot: window/plain), Fable model swap,
//! periodic quota polling across all 5 pools, OAuth token refresh sweep, and `.quota.json` persistence.

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::account_manager::{AccountManager, ANTHROPIC_MODEL_NOT_FOUND_TTL_MS};
use teamproxy_core::byok::CLAUDE_CODE_SYSTEM_MARKER;
use teamproxy_core::config::{get_quota_cache_path, now_ms, PoolKind, TeamProxyConfig};
use teamproxy_core::providers::agy::fetch_agy_quota_summary;
use teamproxy_core::providers::anthropic::{
    fetch_anthropic_usage, is_anthropic_model_not_found, AnthropicUsageOutcome,
    DEFAULT_MODEL_WEEKLY_PROBE_MODEL,
};
use teamproxy_core::providers::codex::{fetch_codex_usage, CodexUsagePollResult};
use teamproxy_core::providers::cursor::fetch_cursor_usage;
use teamproxy_core::providers::gateway::{
    fetch_openrouter_key_quota, is_openrouter_target, resolve_account_base_url,
};
use teamproxy_core::providers::grok::fetch_grok_user;
use teamproxy_core::tls::build_http_client;
use tokio::sync::watch;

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

#[derive(Debug, Default)]
struct WarmupInner {
    window_template: Option<ProbeTemplate>,
    plain_template: Option<ProbeTemplate>,
    anthropic_usage_backoff: HashMap<u64, i64>,
    anthropic_usage_disabled_creds: HashSet<String>,
    latest_agy_ua: Option<String>,
    latest_grok_ver: Option<String>,
    agy_refreshing: HashSet<u64>,
    agy_pending_exhausted: HashMap<u64, HashSet<String>>,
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

#[derive(Clone)]
pub struct WarmupController {
    am: AccountManager,
    config_path: Option<PathBuf>,
    provider: PoolKind,
    upstream: String,
    active_warmup: bool,
    anthropic_usage_url: Option<String>,
    openrouter_key_url: Option<String>,
    model_weekly_probe_model: Option<String>,
    codex_auth_failure_threshold: usize,
    warmup_interval_ms: u64,
    agy_usage_active_ms: u64,
    inner: Arc<Mutex<WarmupInner>>,
}

impl WarmupController {
    pub fn new(am: AccountManager, config: &TeamProxyConfig, config_path: Option<PathBuf>) -> Self {
        let provider = config.pool_kind();
        let model_weekly_probe_model = match &config.model_weekly_probe_model {
            Some(Value::Bool(false)) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => Some(DEFAULT_MODEL_WEEKLY_PROBE_MODEL.to_string()),
        };
        Self {
            am,
            config_path,
            provider,
            upstream: config.effective_upstream(),
            active_warmup: config.active_warmup.unwrap_or(provider == PoolKind::Anthropic),
            anthropic_usage_url: config.anthropic_usage_url.clone(),
            openrouter_key_url: config.openrouter_key_url.clone(),
            model_weekly_probe_model,
            codex_auth_failure_threshold: config.codex_auth_failure_threshold.unwrap_or(3),
            warmup_interval_ms: config.warmup_interval_ms.unwrap_or(300_000),
            agy_usage_active_ms: config.agy_usage_active_ms.unwrap_or(120_000),
            inner: Arc::new(Mutex::new(WarmupInner::default())),
        }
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
        if !self.active_warmup || self.provider != PoolKind::Anthropic {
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

    pub fn save_quota_snapshot_now(&self) {
        let Some(ref cfg_path) = self.config_path else {
            return;
        };
        let snap = self.am.export_quota_snapshot(self.export_probe_template());
        let path = get_quota_cache_path(cfg_path);
        if let Ok(mut text) = serde_json::to_string_pretty(&snap) {
            text.push('\n');
            let _ = teamproxy_platform::write_atomic_file(&path, text.as_bytes(), true);
        }
    }

    /// Refresh the OAuth token if due, then return the account's live credential (the snapshot taken before may be stale).
    async fn fresh_credential(&self, account_id: u64, snapshot: &str) -> String {
        let _ = self.am.ensure_token_fresh(account_id, false).await;
        self.am
            .list_all_accounts()
            .into_iter()
            .find(|a| a.id == account_id)
            .map_or_else(|| snapshot.to_string(), |a| a.credential)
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
            loop {
                let acct = controller
                    .am
                    .list_all_accounts()
                    .into_iter()
                    .find(|a| a.id == account_id);
                let Some(acct) = acct else {
                    break;
                };
                let token = controller.fresh_credential(acct.id, &acct.credential).await;
                let ua = controller.latest_agy_user_agent();
                if let Ok(groups) = fetch_agy_quota_summary(
                    &token,
                    &controller.upstream,
                    ua.as_deref(),
                    acct.project_id.as_deref(),
                )
                .await
                {
                    controller.am.update_agy_quota(
                        account_id,
                        groups,
                        current_exhausted.as_deref(),
                    );
                    controller.save_quota_snapshot_now();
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
        if self.provider != PoolKind::Agy || self.agy_usage_active_ms == 0 {
            return;
        }
        let max_age_ms = self.agy_usage_active_ms.min(i64::MAX as u64) as i64;
        let stale = match self.am.agy_quota_at(account_id) {
            Some(at) => now_ms().saturating_sub(at) >= max_age_ms,
            None => true,
        };
        if stale {
            self.refresh_agy_account_in_background(account_id, None);
        }
    }

    /// Force-refresh quota across every eligible account (invoked by `POST /teamclaude/reload` / `/teamproxy/reload`).
    pub async fn refresh_quota_all(&self) -> Value {
        let targets = self.am.list_all_accounts();
        let mut measured = 0usize;
        let mut unmeasured: Vec<Value> = Vec::new();

        match self.provider {
            PoolKind::Codex => {
                for acct in &targets {
                    let latest_token = self.fresh_credential(acct.id, &acct.credential).await;
                    match fetch_codex_usage(
                        &latest_token,
                        acct.account_id.as_deref(),
                        &self.upstream,
                    )
                    .await
                    {
                        CodexUsagePollResult::Ok(payload) => {
                            self.am.update_codex_usage(acct.id, &payload);
                            self.am.mark_account_success(acct.id);
                            measured += 1;
                        }
                        CodexUsagePollResult::AuthError(code) => {
                            if self.am.record_codex_usage_auth_failure(
                                acct.id,
                                self.codex_auth_failure_threshold,
                                self.warmup_interval_ms as i64,
                            ) {
                                let _ = self.am.ensure_token_fresh(acct.id, true).await;
                                let refreshed = self
                                    .am
                                    .list_all_accounts()
                                    .into_iter()
                                    .find(|a| a.id == acct.id)
                                    .map(|a| a.credential)
                                    .unwrap_or(latest_token);
                                if let CodexUsagePollResult::AuthError(_) = fetch_codex_usage(
                                    &refreshed,
                                    acct.account_id.as_deref(),
                                    &self.upstream,
                                )
                                .await
                                {
                                    self.am
                                        .park_from_codex_usage_watchdog(acct.id, "auth-revoked");
                                }
                            }
                            unmeasured.push(json!({ "name": acct.name, "reason": format!("HTTP {code}") }));
                        }
                        CodexUsagePollResult::TransientError(err) => {
                            unmeasured.push(json!({ "name": acct.name, "reason": err }));
                        }
                    }
                }
            }
            PoolKind::Agy => {
                let ua = self.inner.lock().unwrap().latest_agy_ua.clone();
                let futs = targets.iter().map(|acct| {
                    let ua = ua.clone();
                    async move {
                        let token = self.fresh_credential(acct.id, &acct.credential).await;
                        match fetch_agy_quota_summary(
                            &token,
                            &self.upstream,
                            ua.as_deref(),
                            acct.project_id.as_deref(),
                        )
                        .await
                        {
                            Ok(groups) => {
                                self.am.update_agy_quota(acct.id, groups, None);
                                Ok(())
                            }
                            Err(e) => Err((acct.name.clone(), e.to_string())),
                        }
                    }
                });
                for res in join_all(futs).await {
                    match res {
                        Ok(()) => measured += 1,
                        Err((name, reason)) => unmeasured.push(json!({ "name": name, "reason": reason })),
                    }
                }
            }
            PoolKind::Grok => {
                let ver = self.inner.lock().unwrap().latest_grok_ver.clone();
                // Disabled and parked (error) accounts are not measured: their lookup would only fail.
                let usable: HashSet<u64> = self.am.enabled_non_error_account_ids();
                for acct in targets.iter().filter(|a| usable.contains(&a.id)) {
                    let token = self.fresh_credential(acct.id, &acct.credential).await;
                    match fetch_grok_user(&token, &self.upstream, ver.as_deref()).await {
                        Ok(user) => {
                            self.am.update_grok_user_meta(acct.id, &user);
                            measured += 1;
                        }
                        Err(e) => {
                            unmeasured.push(json!({ "name": acct.name, "reason": e.to_string() }));
                        }
                    }
                }
            }
            PoolKind::Cursor => {
                for acct in &targets {
                    match fetch_cursor_usage(&acct.credential, &self.upstream).await {
                        Ok(usage) => {
                            self.am.update_cursor_usage(acct.id, usage);
                            measured += 1;
                        }
                        Err(e) => {
                            unmeasured.push(json!({ "name": acct.name, "reason": e.to_string() }));
                        }
                    }
                }
            }
            PoolKind::Gateway => {
                for acct in &targets {
                    if !is_openrouter_target(
                        acct.gateway_preset.as_deref(),
                        acct.base_url.as_deref(),
                    ) && self.openrouter_key_url.is_none()
                    {
                        continue;
                    }
                    let base = resolve_account_base_url(
                        acct.base_url.as_deref(),
                        acct.gateway_preset.as_deref(),
                        &self.upstream,
                    );
                    match fetch_openrouter_key_quota(
                        &acct.credential,
                        &base,
                        self.openrouter_key_url.as_deref(),
                    )
                    .await
                    {
                        Ok(credit) => {
                            self.am.update_gateway_credit(acct.id, credit);
                            measured += 1;
                        }
                        Err(e) => {
                            unmeasured.push(json!({ "name": acct.name, "reason": e.to_string() }));
                        }
                    }
                }
            }
            PoolKind::Anthropic => {
                let tpl = {
                    let inner = self.inner.lock().unwrap();
                    inner
                        .window_template
                        .clone()
                        .or_else(|| inner.plain_template.clone())
                };
                let usage_api_enabled = self.anthropic_usage_url.as_deref() != Some("");
                let has_oauth = targets.iter().any(|a| a.account_type == "oauth");
                if tpl.is_none() && !(usage_api_enabled && has_oauth) {
                    return json!({
                        "unavailable": true,
                        "targets": targets.len(),
                        "measured": 0,
                        "unmeasured": unmeasured,
                    });
                }
                let futs = targets.iter().map(|acct| {
                    let tpl_ref = tpl.clone();
                    async move {
                        let token = self.fresh_credential(acct.id, &acct.credential).await;
                        let ok = self
                            .probe_anthropic_account(
                                acct.id,
                                &acct.account_type,
                                &token,
                                tpl_ref.as_ref(),
                            )
                            .await;
                        (acct.name.clone(), ok)
                    }
                });
                for (name, ok) in join_all(futs).await {
                    if ok {
                        measured += 1;
                    } else {
                        unmeasured.push(json!({ "name": name, "reason": "probe_no_headers" }));
                    }
                }
            }
        }
        if measured > 0 {
            self.save_quota_snapshot_now();
        }
        json!({
            "targets": targets.len(),
            "measured": measured,
            "unmeasured": unmeasured,
            "total": targets.len(),
        })
    }

    async fn probe_anthropic_account(
        &self,
        account_id: u64,
        account_type: &str,
        credential: &str,
        tpl: Option<&ProbeTemplate>,
    ) -> bool {
        // 1. Try OAuth usage endpoint if not backed off / disabled.
        if account_type == "oauth" {
            let skip = {
                let inner = self.inner.lock().unwrap();
                let backoff = inner
                    .anthropic_usage_backoff
                    .get(&account_id)
                    .is_some_and(|&until| until > now_ms());
                let disabled = inner.anthropic_usage_disabled_creds.contains(credential);
                backoff || disabled
            };
            if !skip && self.anthropic_usage_url.as_deref() != Some("") {
                match fetch_anthropic_usage(credential, self.anthropic_usage_url.as_deref()).await {
                    AnthropicUsageOutcome::Ok(val) => {
                        let mut headers = http::HeaderMap::new();
                        if let Some(fh) = val.get("five_hour").and_then(|v| v.as_object()) {
                            if let Some(u) = fh.get("utilization").and_then(|v| v.as_f64()) {
                                if let Ok(hv) = (u / 100.0).to_string().parse() {
                                    headers.insert("anthropic-ratelimit-unified-5h-utilization", hv);
                                }
                            }
                            if let Some(r) = fh.get("resets_at").and_then(|v| v.as_str()).and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()) {
                                if let Ok(hv) = r.timestamp().to_string().parse() {
                                    headers.insert("anthropic-ratelimit-unified-5h-reset", hv);
                                }
                            }
                        }
                        if let Some(sd) = val.get("seven_day").and_then(|v| v.as_object()) {
                            if let Some(u) = sd.get("utilization").and_then(|v| v.as_f64()) {
                                if let Ok(hv) = (u / 100.0).to_string().parse() {
                                    headers.insert("anthropic-ratelimit-unified-7d-utilization", hv);
                                }
                            }
                            if let Some(r) = sd.get("resets_at").and_then(|v| v.as_str()).and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()) {
                                if let Ok(hv) = r.timestamp().to_string().parse() {
                                    headers.insert("anthropic-ratelimit-unified-7d-reset", hv);
                                }
                            }
                        }
                        self.am.update_quota(account_id, &headers, Some(200));
                        self.inner.lock().unwrap().anthropic_usage_backoff.remove(&account_id);
                        return true;
                    }
                    AnthropicUsageOutcome::RateLimited { retry_after_ms } => {
                        self.inner
                            .lock()
                            .unwrap()
                            .anthropic_usage_backoff
                            .insert(account_id, now_ms() + retry_after_ms as i64);
                    }
                    AnthropicUsageOutcome::ScopeInsufficient => {
                        self.inner
                            .lock()
                            .unwrap()
                            .anthropic_usage_disabled_creds
                            .insert(credential.to_string());
                    }
                    AnthropicUsageOutcome::Forbidden => {
                        self.inner
                            .lock()
                            .unwrap()
                            .anthropic_usage_backoff
                            .insert(account_id, now_ms() + 3_600_000);
                    }
                    AnthropicUsageOutcome::Error(_) => {}
                }
            }
        }

        // 2. Fall back to minimal max_tokens=1 probe using committed template (with optional Fable model swap).
        let Some(template) = tpl else {
            return false;
        };
        let probe_model = if account_type == "oauth" && !template.elicits_model_weekly {
            self.model_weekly_probe_model
                .as_deref()
                .unwrap_or(&template.model)
        } else {
            &template.model
        };
        let Ok(client) = build_http_client(Some(Duration::from_secs(20)), false) else {
            return false;
        };
        let system_val = if account_type == "oauth" {
            json!(CLAUDE_CODE_SYSTEM_MARKER)
        } else {
            template
                .system
                .clone()
                .unwrap_or_else(|| json!("ok"))
        };
        let mut req = client
            .post(format!("{}/v1/messages", self.upstream.trim_end_matches('/')))
            .header("content-type", "application/json")
            .header("anthropic-version", &template.version)
            .json(&json!({
                "model": probe_model,
                "max_tokens": 1,
                "system": system_val,
                "messages": [{ "role": "user", "content": "hi" }],
            }));
        if let Some(ref beta) = template.beta {
            req = req.header("anthropic-beta", beta);
        }
        if account_type == "oauth" {
            req = req.header("authorization", format!("Bearer {credential}"));
        } else {
            req = req.header("x-api-key", credential);
        }
        let Ok(resp) = req.send().await else {
            return false;
        };
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body_text = resp.text().await.unwrap_or_default();
        if status == 404 && is_anthropic_model_not_found(&body_text, Some(probe_model)) {
            self.am.mark_model_unsupported(
                account_id,
                probe_model,
                ANTHROPIC_MODEL_NOT_FOUND_TTL_MS,
            );
            return false;
        }
        let has_rl = headers
            .keys()
            .any(|k| k.as_str().starts_with("anthropic-ratelimit-"));
        if has_rl {
            self.am.update_quota(account_id, &headers, Some(status));
            return true;
        }
        false
    }

    /// Background read-only quota refresh executed shortly after server startup and on each
    /// periodic warmup tick so GUI/CLI status shows fresh values even before inference traffic.
    async fn refresh_stale_quotas(&self) {
        let now = now_ms();
        let stale_ms = self.warmup_interval_ms.max(60_000) as i64;
        match self.provider {
            PoolKind::Agy | PoolKind::Codex | PoolKind::Cursor | PoolKind::Gateway => {
                let _ = self.refresh_quota_all().await;
            }
            PoolKind::Anthropic => {
                if self.anthropic_usage_url.as_deref() == Some("") {
                    return;
                }
                let status = self.am.get_status(false);
                let fresh_names: HashSet<String> = status
                    .get("accounts")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|a| {
                                let name = a.get("name")?.as_str()?;
                                let enabled = a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                                let updated_at = a
                                    .get("quota")
                                    .and_then(|q| q.get("updatedAt"))
                                    .and_then(|v| v.as_i64());
                                let is_fresh = updated_at
                                    .is_some_and(|ts| now.saturating_sub(ts) < stale_ms);
                                (!enabled || is_fresh).then(|| name.to_string())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let targets: Vec<_> = self
                    .am
                    .list_all_accounts()
                    .into_iter()
                    .filter(|a| a.account_type == "oauth" && !fresh_names.contains(&a.name))
                    .collect();
                if targets.is_empty() {
                    return;
                }
                // Background auto-poll uses only the read-only `/api/oauth/usage` endpoint
                // (passing `tpl = None` so background warmup never spends inference tokens).
                let futs = targets.iter().map(|acct| async move {
                    let token = self.fresh_credential(acct.id, &acct.credential).await;
                    self.probe_anthropic_account(acct.id, &acct.account_type, &token, None)
                        .await
                });
                let results = join_all(futs).await;
                if results.into_iter().any(|ok| ok) {
                    self.save_quota_snapshot_now();
                }
            }
            PoolKind::Grok => {}
        }
    }

    /// Spawn background maintenance loop (startup & periodic quota refresh, expired-window sweep,
    /// token refresh, and periodic snapshot persistence).
    pub fn spawn_background(
        self,
        token_refresh_interval_ms: u64,
        auto_poll_quotas: bool,
        mut shut_rx: watch::Receiver<bool>,
    ) {
        let warmup_ms = self.warmup_interval_ms;
        tokio::spawn(async move {
            let mut snap_tick = tokio::time::interval(Duration::from_secs(60));
            let mut sweep_tick = tokio::time::interval(Duration::from_millis(
                token_refresh_interval_ms.max(60_000),
            ));
            let mut warmup_tick = if warmup_ms > 0 {
                Some(tokio::time::interval(Duration::from_millis(warmup_ms.max(10_000))))
            } else {
                None
            };
            // Skip immediate first tick
            snap_tick.tick().await;
            sweep_tick.tick().await;
            if let Some(ref mut wt) = warmup_tick {
                wt.tick().await;
            }

            // One-shot startup quota refresh after a brief settle delay so dashboards show live
            // values right after boot without waiting for the first user request.
            if auto_poll_quotas && warmup_ms > 0 {
                let startup_self = self.clone();
                let mut startup_shut = shut_rx.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = startup_shut.changed() => {}
                        _ = tokio::time::sleep(Duration::from_millis(1500)) => {
                            // Renew tokens that lapsed while the server was down first, so they
                            // are persisted right after boot and the quota pass uses them.
                            startup_self.am.refresh_lapsed_tokens().await;
                            startup_self.refresh_stale_quotas().await;
                        }
                    }
                });
            }

            loop {
                tokio::select! {
                    _ = shut_rx.changed() => {
                        self.save_quota_snapshot_now();
                        break;
                    }
                    _ = snap_tick.tick() => {
                        self.am.sweep_expired();
                        self.save_quota_snapshot_now();
                    }
                    _ = sweep_tick.tick() => {
                        self.am.refresh_lapsed_tokens().await;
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
        });
    }
}
