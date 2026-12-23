//! Multi-account registry for Gemini web profiles in the user's EGO browser
//! (`<config dir>/teamproxy/gemini-web-accounts.json`, overridden by
//! [`ACCOUNTS_ENV`]).
//!
//! Stores only masked emails, SHA-256 hashes of normalized emails (for account-change
//! detection, never emitted in public views), profile metadata, mode (`agent` / `chat`),
//! enable/priority order, and last observed health/models. Never stores cookies, sessions,
//! tokens, or raw email addresses.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use super::error::GeminiError;
use super::protocol::{WebModel, AGENT_PATH, CHAT_PATH};
use super::usage::{format_unresolved_limit_ko, AccountUsage};

/// Environment variable that replaces the Gemini web accounts registry path.
pub const ACCOUNTS_ENV: &str = "TEAMPROXY_GEMINI_WEB_ACCOUNTS";
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
/// Number of parent directories checked for symlinks (the immediate `teamproxy` folder only; a
/// symlinked `~/.config` is allowed).
const CHECKED_PARENTS: usize = 1;

fn default_true() -> bool {
    true
}

fn default_version() -> u32 {
    1
}

/// Default accounts registry path under `config_dir`:
/// `<config_dir>/teamproxy/gemini-web-accounts.json`.
pub fn default_accounts_path(config_dir: &Path) -> PathBuf {
    config_dir.join("teamproxy").join("gemini-web-accounts.json")
}

/// Pure path resolver (`env_override` with `~`/`~/` expansion against `home`, else default under
/// `config_dir`).
pub fn resolve_accounts_path(env_override: Option<&str>, home: &Path, config_dir: &Path) -> PathBuf {
    match env_override.map(str::trim).filter(|v| !v.is_empty()) {
        Some("~") => home.to_path_buf(),
        Some(raw) => match raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
            Some(rest) => home.join(rest),
            None => PathBuf::from(raw),
        },
        None => default_accounts_path(config_dir),
    }
}

/// Active accounts registry path for this process.
pub fn accounts_path() -> PathBuf {
    let env = std::env::var(ACCOUNTS_ENV).ok();
    resolve_accounts_path(
        env.as_deref(),
        &teamproxy_platform::home_dir(),
        &teamproxy_platform::default_config_dir(),
    )
}

/// EGO TaskSpace name for a profile (`"TeamProxy Gemini"` for the default profile for v2.0.29
/// compatibility, `"TeamProxy Gemini · <profile_id>"` for every other profile).
pub fn space_name_for_profile(profile_id: &str, is_default: bool) -> String {
    let trimmed = profile_id.trim();
    if is_default || trimmed.is_empty() {
        super::ego::SPACE_NAME.to_string()
    } else {
        format!("{} · {trimmed}", super::ego::SPACE_NAME)
    }
}

/// Trim and ASCII-lowercase an email if it has exactly one `@`, non-empty local/domain parts,
/// and no whitespace or control characters.
pub fn normalize_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let (local, domain) = trimmed.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Mask an email so the raw address is never returned or stored.
///
/// - local len >= 3 → first 2 chars + `…@domain`
/// - local len == 2 → first 1 char + `…@domain`
/// - local len == 1 → `…@domain`
/// - invalid email → empty string
pub fn mask_email(raw: &str) -> String {
    let Some(norm) = normalize_email(raw) else {
        return String::new();
    };
    let Some((local, domain)) = norm.split_once('@') else {
        return String::new();
    };
    let chars: Vec<char> = local.chars().collect();
    match chars.len() {
        0 => String::new(),
        1 => format!("…@{domain}"),
        2 => format!("{}…@{domain}", chars[0]),
        _ => format!("{}{}…@{domain}", chars[0], chars[1]),
    }
}

/// Lowercase SHA-256 hex digest of the normalized email, or empty string when invalid.
pub fn hash_email(raw: &str) -> String {
    let Some(norm) = normalize_email(raw) else {
        return String::new();
    };
    hex::encode(sha2::Sha256::digest(norm.as_bytes()))
}

/// Operating mode of a registered Gemini web account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountMode {
    Agent,
    Chat,
}

impl AccountMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Chat => "chat",
        }
    }

    pub fn label_ko(self) -> &'static str {
        match self {
            Self::Agent => "에이전트",
            Self::Chat => "일반 채팅",
        }
    }

    pub fn page_path(self) -> &'static str {
        match self {
            Self::Agent => AGENT_PATH,
            Self::Chat => CHAT_PATH,
        }
    }
}

/// Last observed health of a registered Gemini web account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountHealth {
    #[default]
    Unknown,
    Ready,
    NeedsLogin,
    Blocked,
    RateLimited,
    AccountChanged,
    Error,
}

impl AccountHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Ready => "ready",
            Self::NeedsLogin => "needs_login",
            Self::Blocked => "blocked",
            Self::RateLimited => "rate_limited",
            Self::AccountChanged => "account_changed",
            Self::Error => "error",
        }
    }

    pub fn label_ko(self) -> &'static str {
        match self {
            Self::Unknown => "미확인",
            Self::Ready => "정상",
            Self::NeedsLogin => "로그인 필요",
            Self::Blocked => "차단됨",
            Self::RateLimited => "요청 한도(429)",
            Self::AccountChanged => "로그인 계정 바뀜",
            Self::Error => "오류",
        }
    }
}

/// Compact model summary stored in the account registry and surfaced in public views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountModelSummary {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub english_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_category: Option<String>,
}

impl AccountModelSummary {
    /// Build a summary from a parsed [`WebModel`] with an optional English locale title.
    pub fn from_web_model(m: &WebModel, english_title: Option<String>) -> Self {
        let english_title = english_title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            id: m.id.clone(),
            title: m.title.clone(),
            english_title,
            mode_category: m.mode_category.map(str::to_string),
        }
    }
}

impl From<&WebModel> for AccountModelSummary {
    fn from(m: &WebModel) -> Self {
        Self::from_web_model(m, None)
    }
}

/// One registered EGO browser profile for Gemini web.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiWebAccount {
    pub profile_id: String,
    pub profile_name: String,
    #[serde(default)]
    pub is_default_profile: bool,
    #[serde(default)]
    pub masked_email: String,
    /// SHA-256 hex digest of normalized email (persisted in registry file only; never emitted
    /// in public views).
    #[serde(default)]
    pub email_sha256: String,
    pub mode: AccountMode,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub priority: usize,
    #[serde(default)]
    pub status: AccountHealth,
    #[serde(default)]
    pub status_reason: String,
    #[serde(default)]
    pub last_checked_ms: i64,
    #[serde(default)]
    pub models: Vec<AccountModelSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<AccountUsage>,
}

impl GeminiWebAccount {
    pub fn space_name(&self) -> String {
        space_name_for_profile(&self.profile_id, self.is_default_profile)
    }

    pub fn public_view(&self) -> AccountPublicView {
        AccountPublicView {
            n: self.priority,
            profile_id: self.profile_id.clone(),
            profile_name: self.profile_name.clone(),
            masked_email: self.masked_email.clone(),
            mode: self.mode,
            enabled: self.enabled,
            priority: self.priority,
            status: self.status,
            status_reason: self.status_reason.clone(),
            model_count: self.models.len(),
            models: self.models.clone(),
            last_checked_ms: self.last_checked_ms,
            usage: self.usage.clone(),
            auto_select_note: self
                .usage
                .as_ref()
                .and_then(|u| format_unresolved_limit_ko(u, crate::config::now_ms())),
        }
    }

    /// Whether a post-send quota error without a reset time is still unresolved at `now_ms`.
    pub fn has_unresolved_limit_at(&self, now_ms: i64) -> bool {
        self.usage
            .as_ref()
            .is_some_and(|u| u.has_unresolved_limit(now_ms))
    }

    fn clear_unresolved_limit(&mut self) {
        if let Some(u) = self.usage.as_mut() {
            u.clear_unresolved_limit();
        }
    }

    pub fn account_ref(&self) -> AccountRef {
        AccountRef {
            n: self.priority,
            profile_id: self.profile_id.clone(),
            profile_name: self.profile_name.clone(),
            masked_email: self.masked_email.clone(),
            mode: self.mode,
            usage: self.usage.clone(),
        }
    }
}

/// Public account view shared across MCP, CLI, and GUI (zero email hashes, raw emails, or
/// filesystem paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AccountPublicView {
    pub n: usize,
    pub profile_id: String,
    pub profile_name: String,
    pub masked_email: String,
    pub mode: AccountMode,
    pub enabled: bool,
    pub priority: usize,
    pub status: AccountHealth,
    pub status_reason: String,
    pub model_count: usize,
    pub models: Vec<AccountModelSummary>,
    pub last_checked_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<AccountUsage>,
    /// Korean notice while auto-selection tries this account after the healthy ones
    /// ([`format_unresolved_limit_ko`]); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_select_note: Option<String>,
}

/// Compact account reference attached to `gemini_models` and `gemini_task_*` results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AccountRef {
    pub n: usize,
    pub profile_id: String,
    pub profile_name: String,
    pub masked_email: String,
    pub mode: AccountMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<AccountUsage>,
}

/// Persisted registry of Gemini web accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountsRegistry {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub accounts: Vec<GeminiWebAccount>,
}

impl Default for AccountsRegistry {
    fn default() -> Self {
        Self {
            version: default_version(),
            accounts: Vec::new(),
        }
    }
}

fn short_selector(selector: &str) -> String {
    selector.trim().chars().take(80).collect()
}

fn account_not_found(selector: &str) -> GeminiError {
    let sel = short_selector(selector);
    GeminiError::AccountNotFound(format!("등록된 Gemini 웹 계정을 찾지 못했습니다: \"{sel}\"."))
}

fn refuse_symlinks(path: &Path) -> Result<()> {
    for p in path.ancestors().take(CHECKED_PARENTS + 1) {
        if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!(
                "Gemini 웹 계정 등록부(설정 폴더의 teamproxy/gemini-web-accounts.json)가 심볼릭 링크라 따라가지 않고 멈췄습니다 — 실제 파일·폴더로 바꾼 뒤 다시 하세요"
            );
        }
    }
    Ok(())
}

fn acquire_lock(path: &Path) -> Result<crate::config::ConfigLockGuard> {
    crate::config::acquire_config_lock(path, LOCK_TIMEOUT)
        .map_err(|_| anyhow!("Gemini 웹 계정 등록부 잠금을 열지 못해 저장하지 않았습니다"))
}

fn validate_accounts(accounts: &[GeminiWebAccount]) -> Result<()> {
    let mut seen = HashSet::with_capacity(accounts.len());
    for acc in accounts {
        let id = acc.profile_id.trim();
        if id.is_empty() {
            bail!("Gemini 웹 계정 등록부에 비어 있는 profileId가 있어 건드리지 않았습니다");
        }
        if !seen.insert(id) {
            bail!(
                "Gemini 웹 계정 등록부에 중복된 profileId({})가 있어 건드리지 않았습니다",
                id.chars().take(80).collect::<String>()
            );
        }
    }
    Ok(())
}

fn write_unlocked(path: &Path, registry: &AccountsRegistry) -> Result<()> {
    refuse_symlinks(path)?;
    validate_accounts(&registry.accounts)?;
    let mut normalized = registry.clone();
    if normalized.version == 0 {
        normalized.version = default_version();
    }
    normalized.normalize_priorities();
    let mut text = serde_json::to_string_pretty(&normalized)
        .map_err(|_| anyhow!("Gemini 웹 계정 등록부를 JSON으로 직렬화하지 못했습니다"))?;
    text.push('\n');
    teamproxy_platform::write_atomic_file(path, text.as_bytes(), true)
        .map_err(|_| anyhow!("Gemini 웹 계정 등록부를 저장하지 못했습니다"))
}

/// One usage/health update applied with optimistic timestamp ordering against fresher
/// measurements and quota-hit records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountUsageUpdate {
    pub profile_id: String,
    pub usage: AccountUsage,
    pub health: Option<(AccountHealth, String)>,
    pub started_at_ms: i64,
    pub query_ok: bool,
    pub mode_quota_ok: bool,
}

/// One scanned profile accompanied by its scan start time and per-source usage status so
/// [`AccountsRegistry::merge_scan_with_meta`] can protect fresher concurrent updates and avoid
/// reviving cleared `VxUbXb` lock fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedAccount {
    pub account: GeminiWebAccount,
    pub started_at_ms: Option<i64>,
    pub query_ok: bool,
    pub mode_quota_ok: bool,
}

impl AccountsRegistry {
    /// Read the registry at `path`. `Ok(None)` = no file; an empty file reads as an empty
    /// registry; symlinks, broken JSON, non-object roots, and empty/duplicate `profileId`s fail
    /// with a Korean error and are never overwritten. Recorded limits are judged again
    /// ([`AccountUsage::settle_recorded_limit`]).
    pub fn read(path: &Path) -> Result<Option<Self>> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => bail!("Gemini 웹 계정 등록부를 읽지 못했습니다"),
            Ok(_) => {}
        }
        refuse_symlinks(path)?;
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => bail!("Gemini 웹 계정 등록부를 읽지 못했습니다"),
        };
        if text.trim().is_empty() {
            return Ok(Some(Self::default()));
        }
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
            anyhow!(
                "Gemini 웹 계정 등록부가 올바른 JSON이 아니라 건드리지 않았습니다 ({}행 {}열) — 파일을 고친 뒤 다시 하세요",
                e.line(),
                e.column()
            )
        })?;
        if !value.is_object() {
            bail!("Gemini 웹 계정 등록부의 최상위가 JSON 객체가 아니라 건드리지 않았습니다");
        }
        let mut reg: Self = serde_json::from_value(value).map_err(|e| {
            anyhow!("Gemini 웹 계정 등록부 형식이 올바르지 않아 건드리지 않았습니다: {e}")
        })?;
        validate_accounts(&reg.accounts)?;
        if reg.version == 0 {
            reg.version = default_version();
        }
        reg.normalize_priorities();
        let now = crate::config::now_ms();
        for usage in reg.accounts.iter_mut().filter_map(|a| a.usage.as_mut()) {
            usage.settle_recorded_limit(now);
        }
        Ok(Some(reg))
    }

    /// Atomically write the normalized registry at `path` with mode `0600` under the shared
    /// config lock, refusing symlinks and duplicate/empty `profileId`s.
    pub fn write(path: &Path, registry: &Self) -> Result<()> {
        refuse_symlinks(path)?;
        validate_accounts(&registry.accounts)?;
        let _lock = acquire_lock(path)?;
        write_unlocked(path, registry)
    }

    /// Sort by `(priority, profile_id)` and assign dense `1..=n` priorities.
    pub fn normalize_priorities(&mut self) {
        self.accounts
            .sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.profile_id.cmp(&b.profile_id)));
        for (idx, acc) in self.accounts.iter_mut().enumerate() {
            acc.priority = idx + 1;
        }
    }

    fn resolve_index(&self, selector: &str) -> Option<usize> {
        let sel = selector.trim();
        if sel.is_empty() {
            return None;
        }
        if let Some(idx) = self.accounts.iter().position(|a| a.profile_id == sel) {
            return Some(idx);
        }
        if let Ok(n) = sel.parse::<usize>() {
            if (1..=self.accounts.len()).contains(&n) {
                return self
                    .accounts
                    .iter()
                    .position(|a| a.priority == n)
                    .or(Some(n - 1));
            }
        }
        None
    }

    /// Resolve an account by exact `profile_id` first, then by 1-based number `1..=len`.
    pub fn resolve<'a>(&'a self, selector: &str) -> Option<&'a GeminiWebAccount> {
        self.resolve_index(selector).and_then(|i| self.accounts.get(i))
    }

    /// All enabled accounts in ascending `priority` order.
    pub fn enabled_in_order(&self) -> Vec<&GeminiWebAccount> {
        let mut out: Vec<&GeminiWebAccount> = self.accounts.iter().filter(|a| a.enabled).collect();
        out.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.profile_id.cmp(&b.profile_id)));
        out
    }

    /// Order in which auto-selection tries enabled accounts at `now_ms`: ascending `priority`,
    /// except that accounts still carrying an unresolved post-send limit
    /// ([`GeminiWebAccount::has_unresolved_limit_at`]) go after all the others (keeping their
    /// own priority order). Never writes `priority`/`enabled`.
    pub fn auto_select_order_at(&self, now_ms: i64) -> Vec<&GeminiWebAccount> {
        let mut out = self.enabled_in_order();
        out.sort_by_key(|a| a.has_unresolved_limit_at(now_ms));
        out
    }

    /// Deduplicated union of models offered by all currently enabled accounts, preserving
    /// priority order and backfilling missing `english_title`, `title`, or `mode_category` from
    /// later enabled accounts that carry the same model id.
    pub fn enabled_models_union(&self) -> Vec<AccountModelSummary> {
        let mut index_by_id: HashMap<String, usize> = HashMap::new();
        let mut out: Vec<AccountModelSummary> = Vec::new();
        for acc in self.enabled_in_order() {
            for model in &acc.models {
                let id = model.id.trim();
                if id.is_empty() {
                    continue;
                }
                if let Some(&idx) = index_by_id.get(id) {
                    let slot = &mut out[idx];
                    if slot.title.trim().is_empty() && !model.title.trim().is_empty() {
                        slot.title = model.title.clone();
                    }
                    if slot.english_title.as_deref().is_none_or(|s| s.trim().is_empty())
                        && model
                            .english_title
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                    {
                        slot.english_title = model.english_title.clone();
                    }
                    if slot.mode_category.is_none() && model.mode_category.is_some() {
                        slot.mode_category = model.mode_category.clone();
                    }
                } else {
                    index_by_id.insert(id.to_string(), out.len());
                    let mut entry = model.clone();
                    entry.id = id.to_string();
                    out.push(entry);
                }
            }
        }
        out
    }

    /// Enable or disable the selected account.
    pub fn set_enabled(&mut self, selector: &str, enabled: bool) -> Result<GeminiWebAccount, GeminiError> {
        let Some(idx) = self.resolve_index(selector) else {
            return Err(account_not_found(selector));
        };
        self.accounts[idx].enabled = enabled;
        // An explicit user toggle is the user's say-so to try this account again in its slot.
        self.accounts[idx].clear_unresolved_limit();
        Ok(self.accounts[idx].clone())
    }

    /// Move the selected account to `new_priority` (`1..=len`) and renumber all accounts densely.
    /// The explicit change also drops that account's unresolved-limit mark.
    pub fn set_priority(
        &mut self,
        selector: &str,
        new_priority: usize,
    ) -> Result<GeminiWebAccount, GeminiError> {
        self.normalize_priorities();
        let Some(idx) = self.resolve_index(selector) else {
            return Err(account_not_found(selector));
        };
        if !(1..=self.accounts.len()).contains(&new_priority) {
            return Err(GeminiError::InvalidRequest(format!(
                "우선순위는 1부터 {} 사이여야 합니다 (요청: {new_priority}).",
                self.accounts.len()
            )));
        }
        let mut item = self.accounts.remove(idx);
        item.clear_unresolved_limit();
        self.accounts.insert(new_priority - 1, item);
        for (i, acc) in self.accounts.iter_mut().enumerate() {
            acc.priority = i + 1;
        }
        Ok(self.accounts[new_priority - 1].clone())
    }

    /// Merge a fresh EGO profile scan into this registry:
    /// - deduplicates `scanned` by `profile_id` (first wins),
    /// - preserves existing `enabled` and relative `priority` order for known profiles,
    /// - for failed/non-ready profiles, preserves prior `masked_email`, `email_sha256`, `models`
    ///   (and `mode` when the scan could not verify a signed-in page), while updating metadata,
    ///   health status, reason and timestamp,
    /// - carries over no usage or models once the profile is signed in as another account,
    /// - appends newly discovered profiles at the end with `enabled = true`,
    /// - drops stale profiles missing from a non-empty scan,
    /// - normalizes priorities to `1..=n`.
    #[cfg(test)]
    pub(crate) fn merge_scan(&mut self, scanned: Vec<GeminiWebAccount>) {
        let with_meta = scanned
            .into_iter()
            .map(|account| {
                let (query_ok, mode_quota_ok) = match account.usage.as_ref() {
                    Some(u) => (u.has_measurements() || u.last_error.is_none(), u.last_error.is_none()),
                    None => (false, false),
                };
                ScannedAccount {
                    account,
                    started_at_ms: None,
                    query_ok,
                    mode_quota_ok,
                }
            })
            .collect();
        self.merge_scan_with_meta(with_meta);
    }

    /// Merge a fresh EGO profile scan into the registry while preserving per-profile scan start
    /// timestamps and `UsagePageQuery`/`VxUbXb` success flags so fresher concurrent turn updates
    /// and cleared mode locks are never overwritten.
    pub fn merge_scan_with_meta(&mut self, scanned: Vec<ScannedAccount>) {
        if scanned.is_empty() {
            self.normalize_priorities();
            return;
        }
        self.normalize_priorities();
        let existing: HashMap<String, GeminiWebAccount> = self
            .accounts
            .iter()
            .map(|a| (a.profile_id.clone(), a.clone()))
            .collect();
        let mut seen = HashSet::new();
        let mut kept: Vec<(usize, GeminiWebAccount)> = Vec::new();
        let mut added: Vec<(usize, GeminiWebAccount)> = Vec::new();
        for (scan_idx, item) in scanned.into_iter().enumerate() {
            let ScannedAccount {
                mut account,
                started_at_ms,
                query_ok,
                mode_quota_ok,
            } = item;
            let id = account.profile_id.trim().to_string();
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            account.profile_id = id;
            if let Some(old) = existing.get(&account.profile_id) {
                account.enabled = old.enabled;
                // Signed in as someone else now: the old account's limits and models are not theirs.
                let other_account = !account.email_sha256.trim().is_empty()
                    && !old.email_sha256.trim().is_empty()
                    && account.email_sha256.trim() != old.email_sha256.trim();
                if account.status != AccountHealth::Ready {
                    let was_unverified = account.email_sha256.trim().is_empty();
                    if account.masked_email.trim().is_empty() {
                        account.masked_email = old.masked_email.clone();
                    }
                    if was_unverified {
                        account.email_sha256 = old.email_sha256.clone();
                        account.mode = old.mode;
                    }
                    if account.models.is_empty() && !other_account {
                        account.models = old.models.clone();
                    }
                }
                if let Some(prev) = old.usage.as_ref().filter(|_| !other_account) {
                    let prev_fetched = prev.fetched_at_ms;
                    let prev_quota_ts = prev.quota_recorded_at_ms.unwrap_or(old.last_checked_ms);
                    let check_now = crate::config::now_ms().max(account.last_checked_ms);
                    let incoming_is_older = match account.usage.as_ref() {
                        Some(u) if query_ok && u.fetched_at_ms > 0 => u.fetched_at_ms < prev_fetched,
                        _ => started_at_ms.is_some_and(|start| start < prev_fetched),
                    };
                    if prev_fetched > 0 && incoming_is_older {
                        account.usage = Some(prev.clone());
                        if old.status == AccountHealth::RateLimited
                            && account.status == AccountHealth::Ready
                        {
                            account.status = old.status;
                            account.status_reason = old.status_reason.clone();
                        }
                        account.last_checked_ms = account.last_checked_ms.max(old.last_checked_ms);
                    } else {
                        let protect_prev_quota = started_at_ms.is_some_and(|start| {
                            prev.quota_limited_until_ms
                                .is_some_and(|until| until > check_now)
                                && prev_quota_ts > start
                                && !account
                                    .usage
                                    .as_ref()
                                    .and_then(|u| u.quota_recorded_at_ms)
                                    .is_some_and(|t| t > prev_quota_ts)
                        });
                        match account.usage.as_mut() {
                            None => account.usage = Some(prev.clone()),
                            Some(current) => {
                                current.merge_from_previous_parts(prev, query_ok, mode_quota_ok);
                            }
                        }
                        if protect_prev_quota {
                            if let Some(u) = account.usage.as_mut() {
                                u.quota_limited_until_ms = prev.quota_limited_until_ms;
                                u.quota_limited_scope = prev.quota_limited_scope;
                                u.quota_recorded_at_ms = prev.quota_recorded_at_ms;
                            }
                            if old.status == AccountHealth::RateLimited
                                && account.status == AccountHealth::Ready
                            {
                                account.status = old.status;
                                account.status_reason = old.status_reason.clone();
                            }
                        }
                    }
                    if let Some(u) = account.usage.as_mut() {
                        u.carry_unresolved_limit_from(prev);
                        u.settle_unresolved_limit(check_now);
                    }
                }
                kept.push((old.priority, account));
            } else {
                account.enabled = true;
                added.push((scan_idx, account));
            }
        }
        kept.sort_by(|(pa, a), (pb, b)| pa.cmp(pb).then_with(|| a.profile_id.cmp(&b.profile_id)));
        added.sort_by_key(|(scan_idx, acc)| {
            (
                acc.status != AccountHealth::Ready,
                acc.mode != AccountMode::Agent,
                !acc.is_default_profile,
                *scan_idx,
            )
        });
        let mut merged: Vec<GeminiWebAccount> = kept.into_iter().map(|(_, a)| a).collect();
        merged.extend(added.into_iter().map(|(_, a)| a));
        for (idx, acc) in merged.iter_mut().enumerate() {
            acc.priority = idx + 1;
        }
        self.accounts = merged;
        self.normalize_priorities();
    }

    /// Lock, re-read the latest registry at `path`, merge `scanned`, and atomically write it back.
    /// Ensures concurrent edits made while a multi-profile scan was in flight are never lost.
    #[cfg(test)]
    pub(crate) fn merge_scan_at(
        path: &Path,
        scanned: Vec<GeminiWebAccount>,
    ) -> Result<AccountsRegistry, GeminiError> {
        refuse_symlinks(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        let _lock = acquire_lock(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        let mut reg = Self::read(path)
            .map_err(|e| GeminiError::NeedsUser(e.to_string()))?
            .unwrap_or_default();
        reg.merge_scan(scanned);
        write_unlocked(path, &reg).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        Ok(reg)
    }

    /// Lock, re-read the latest registry at `path`, merge `scanned` (preserving per-profile scan
    /// start times and usage source flags), and atomically write it back.
    pub fn merge_scan_at_with_meta(
        path: &Path,
        scanned: Vec<ScannedAccount>,
    ) -> Result<AccountsRegistry, GeminiError> {
        refuse_symlinks(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        let _lock = acquire_lock(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        let mut reg = Self::read(path)
            .map_err(|e| GeminiError::NeedsUser(e.to_string()))?
            .unwrap_or_default();
        reg.merge_scan_with_meta(scanned);
        write_unlocked(path, &reg).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        Ok(reg)
    }

    /// Update the health status of one profile in memory.
    pub fn update_health(
        &mut self,
        profile_id: &str,
        status: AccountHealth,
        reason: String,
        checked_ms: i64,
    ) {
        if let Some(acc) = self.accounts.iter_mut().find(|a| a.profile_id == profile_id) {
            acc.status = status;
            acc.status_reason = reason;
            acc.last_checked_ms = acc.last_checked_ms.max(checked_ms);
        }
    }

    /// Apply one [`AccountUsageUpdate`] in memory while guarding against out-of-order writes that
    /// would overwrite fresher measurements or quota-hit records captured after `started_at_ms`.
    pub fn apply_usage_update(&mut self, mut update: AccountUsageUpdate, checked_ms: i64) {
        let Some(acc) = self
            .accounts
            .iter_mut()
            .find(|a| a.profile_id == update.profile_id)
        else {
            return;
        };
        if let Some(prev) = acc.usage.as_ref() {
            let prev_fetched = prev.fetched_at_ms;
            let prev_quota_ts = prev.quota_recorded_at_ms.unwrap_or(acc.last_checked_ms);
            let is_fresh_quota_hit = update
                .usage
                .quota_recorded_at_ms
                .is_some_and(|t| t >= prev_fetched);
            let incoming_is_older = if update.query_ok && update.usage.fetched_at_ms > 0 {
                update.usage.fetched_at_ms < prev_fetched
            } else {
                update.started_at_ms < prev_fetched
            };
            if !is_fresh_quota_hit && prev_fetched > 0 && incoming_is_older {
                return;
            }
            let protect_prev_quota = prev
                .quota_limited_until_ms
                .is_some_and(|until| until > checked_ms)
                && prev_quota_ts > update.started_at_ms
                && !update
                    .usage
                    .quota_recorded_at_ms
                    .is_some_and(|t| t > prev_quota_ts);
            let prev_quota = (
                prev.quota_limited_until_ms,
                prev.quota_limited_scope,
                prev.quota_recorded_at_ms,
            );
            update.usage.merge_from_previous_parts(
                prev,
                update.query_ok,
                update.mode_quota_ok,
            );
            if protect_prev_quota {
                update.usage.quota_limited_until_ms = prev_quota.0;
                update.usage.quota_limited_scope = prev_quota.1;
                update.usage.quota_recorded_at_ms = prev_quota.2;
            }
            update.usage.carry_unresolved_limit_from(prev);
            update.usage.settle_unresolved_limit(checked_ms);
            acc.usage = Some(update.usage);
            if let Some((status, reason)) = update.health {
                if !(protect_prev_quota
                    && acc.status == AccountHealth::RateLimited
                    && status == AccountHealth::Ready)
                {
                    acc.status = status;
                    acc.status_reason = reason;
                }
            }
            acc.last_checked_ms = acc.last_checked_ms.max(checked_ms);
        } else {
            acc.usage = Some(update.usage);
            if let Some((status, reason)) = update.health {
                acc.status = status;
                acc.status_reason = reason;
            }
            acc.last_checked_ms = acc.last_checked_ms.max(checked_ms);
        }
    }

    /// Update the usage snapshot (and optional health status) of one profile in memory,
    /// preserving previous measurements if the incoming update is error-only.
    #[cfg(test)]
    pub(crate) fn update_usage(
        &mut self,
        profile_id: &str,
        usage: AccountUsage,
        health: Option<(AccountHealth, String)>,
        checked_ms: i64,
    ) {
        let query_ok = usage.has_measurements() || usage.last_error.is_none();
        let mode_quota_ok = usage.last_error.is_none();
        self.apply_usage_update(
            AccountUsageUpdate {
                profile_id: profile_id.to_string(),
                usage,
                health,
                started_at_ms: checked_ms,
                query_ok,
                mode_quota_ok,
            },
            checked_ms,
        );
    }

    /// Public views of all registered accounts (never exposes `email_sha256` or raw emails).
    pub fn public_views(&self) -> Vec<AccountPublicView> {
        self.accounts.iter().map(GeminiWebAccount::public_view).collect()
    }

    /// Lock, read, toggle `enabled`, and atomically write the registry at `path`.
    pub fn set_enabled_at(
        path: &Path,
        selector: &str,
        enabled: bool,
    ) -> Result<AccountsRegistry, GeminiError> {
        if Self::read(path)
            .map_err(|e| GeminiError::NeedsUser(e.to_string()))?
            .is_none()
        {
            return Err(GeminiError::AccountNotFound(
                "등록된 Gemini 웹 계정이 없습니다. 먼저 「EGO에서 계정 찾기」로 계정을 등록하세요."
                    .to_string(),
            ));
        }
        let _lock = acquire_lock(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        let Some(mut reg) = Self::read(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))? else {
            return Err(GeminiError::AccountNotFound(
                "등록된 Gemini 웹 계정이 없습니다. 먼저 「EGO에서 계정 찾기」로 계정을 등록하세요."
                    .to_string(),
            ));
        };
        reg.set_enabled(selector, enabled)?;
        write_unlocked(path, &reg).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        Ok(reg)
    }

    /// Lock, read, update `priority`, and atomically write the registry at `path`.
    pub fn set_priority_at(
        path: &Path,
        selector: &str,
        new_priority: usize,
    ) -> Result<AccountsRegistry, GeminiError> {
        if Self::read(path)
            .map_err(|e| GeminiError::NeedsUser(e.to_string()))?
            .is_none()
        {
            return Err(GeminiError::AccountNotFound(
                "등록된 Gemini 웹 계정이 없습니다. 먼저 「EGO에서 계정 찾기」로 계정을 등록하세요."
                    .to_string(),
            ));
        }
        let _lock = acquire_lock(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        let Some(mut reg) = Self::read(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))? else {
            return Err(GeminiError::AccountNotFound(
                "등록된 Gemini 웹 계정이 없습니다. 먼저 「EGO에서 계정 찾기」로 계정을 등록하세요."
                    .to_string(),
            ));
        };
        reg.set_priority(selector, new_priority)?;
        write_unlocked(path, &reg).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        Ok(reg)
    }

    /// Best-effort health update for `profile_id` when the registry file at `path` already exists.
    /// Never creates the file (or its parent/lock) when absent.
    pub fn record_health_at(path: &Path, profile_id: &str, status: AccountHealth, reason: String) {
        if std::fs::symlink_metadata(path).is_err() || refuse_symlinks(path).is_err() {
            return;
        }
        let Ok(_lock) = acquire_lock(path) else {
            return;
        };
        let Ok(Some(mut reg)) = Self::read(path) else {
            return;
        };
        if !reg.accounts.iter().any(|a| a.profile_id == profile_id) {
            return;
        }
        reg.update_health(profile_id, status, reason, crate::config::now_ms());
        let _ = write_unlocked(path, &reg);
    }

    /// Best-effort: a turn on `profile_id` succeeded, so drop the unresolved-limit mark it carried
    /// when the turn started (`seen_at_ms`). A newer mark set meanwhile stays. Never creates the
    /// file when absent.
    pub fn clear_unresolved_limit_after_success_at(path: &Path, profile_id: &str, seen_at_ms: i64) {
        if std::fs::symlink_metadata(path).is_err() || refuse_symlinks(path).is_err() {
            return;
        }
        let Ok(_lock) = acquire_lock(path) else {
            return;
        };
        let Ok(Some(mut reg)) = Self::read(path) else {
            return;
        };
        let Some(usage) = reg
            .accounts
            .iter_mut()
            .find(|a| a.profile_id == profile_id)
            .and_then(|a| a.usage.as_mut())
        else {
            return;
        };
        if !usage.unresolved_limit_at_ms.is_some_and(|at| at <= seen_at_ms) {
            return;
        }
        usage.clear_unresolved_limit();
        let _ = write_unlocked(path, &reg);
    }

    /// Best-effort usage (and optional health) update with explicit start timestamp and source
    /// status when the registry file at `path` already exists. Never creates the file when absent.
    pub fn record_usage_update_at(path: &Path, update: AccountUsageUpdate) {
        if std::fs::symlink_metadata(path).is_err() || refuse_symlinks(path).is_err() {
            return;
        }
        let Ok(_lock) = acquire_lock(path) else {
            return;
        };
        let Ok(Some(mut reg)) = Self::read(path) else {
            return;
        };
        if !reg.accounts.iter().any(|a| a.profile_id == update.profile_id) {
            return;
        }
        reg.apply_usage_update(update, crate::config::now_ms());
        let _ = write_unlocked(path, &reg);
    }

    /// Best-effort usage (and optional health) update for `profile_id` when the registry file at
    /// `path` already exists. Never creates the file (or its parent/lock) when absent.
    #[cfg(test)]
    pub(crate) fn record_usage_at(
        path: &Path,
        profile_id: &str,
        usage: AccountUsage,
        health: Option<(AccountHealth, String)>,
    ) {
        let now = crate::config::now_ms();
        let query_ok = usage.has_measurements() || usage.last_error.is_none();
        let mode_quota_ok = usage.last_error.is_none();
        Self::record_usage_update_at(
            path,
            AccountUsageUpdate {
                profile_id: profile_id.to_string(),
                usage,
                health,
                started_at_ms: now,
                query_ok,
                mode_quota_ok,
            },
        );
    }

    /// Lock, read, apply usage updates for multiple accounts, and atomically write the registry
    /// at `path`.
    pub fn update_usages_at(
        path: &Path,
        updates: &[AccountUsageUpdate],
    ) -> Result<AccountsRegistry, GeminiError> {
        if Self::read(path)
            .map_err(|e| GeminiError::NeedsUser(e.to_string()))?
            .is_none()
        {
            return Err(GeminiError::AccountNotFound(
                "등록된 Gemini 웹 계정이 없습니다. 먼저 「EGO에서 계정 찾기」로 계정을 등록하세요."
                    .to_string(),
            ));
        }
        let _lock = acquire_lock(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        let Some(mut reg) = Self::read(path).map_err(|e| GeminiError::NeedsUser(e.to_string()))? else {
            return Err(GeminiError::AccountNotFound(
                "등록된 Gemini 웹 계정이 없습니다. 먼저 「EGO에서 계정 찾기」로 계정을 등록하세요."
                    .to_string(),
            ));
        };
        let now = crate::config::now_ms();
        for update in updates {
            reg.apply_usage_update(update.clone(), now);
        }
        write_unlocked(path, &reg).map_err(|e| GeminiError::NeedsUser(e.to_string()))?;
        Ok(reg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: &str, name: &str, mode: AccountMode, priority: usize, enabled: bool) -> GeminiWebAccount {
        GeminiWebAccount {
            profile_id: id.to_string(),
            profile_name: name.to_string(),
            is_default_profile: id == "Profile A",
            masked_email: mask_email(&format!("{id}@example.com").replace(' ', "")),
            email_sha256: hash_email(&format!("{id}@example.com").replace(' ', "")),
            mode,
            enabled,
            priority,
            status: AccountHealth::Ready,
            status_reason: String::new(),
            last_checked_ms: 1_700_000_000_000,
            models: vec![AccountModelSummary {
                id: "m-fast".to_string(),
                title: "Fast".to_string(),
                english_title: Some("Fast".to_string()),
                mode_category: Some("MODE_CATEGORY_FAST".to_string()),
            }],
            usage: None,
        }
    }

    #[test]
    fn path_resolution_and_space_naming() {
        let home = Path::new("/h");
        let cfg = Path::new("/c");
        let want = cfg.join("teamproxy").join("gemini-web-accounts.json");
        assert_eq!(default_accounts_path(cfg), want);
        assert_eq!(resolve_accounts_path(None, home, cfg), want);
        assert_eq!(resolve_accounts_path(Some("   "), home, cfg), want);
        assert_eq!(resolve_accounts_path(Some("~"), home, cfg), home.to_path_buf());
        assert_eq!(resolve_accounts_path(Some("~/custom.json"), home, cfg), home.join("custom.json"));
        assert_eq!(resolve_accounts_path(Some("/tmp/acc.json"), home, cfg), PathBuf::from("/tmp/acc.json"));

        assert_eq!(space_name_for_profile("Default", true), super::super::ego::SPACE_NAME);
        assert_eq!(space_name_for_profile("  ", false), super::super::ego::SPACE_NAME);
        assert_eq!(
            space_name_for_profile("Profile B", false),
            format!("{} · Profile B", super::super::ego::SPACE_NAME)
        );
        assert_eq!(AccountMode::Agent.as_str(), "agent");
        assert_eq!(AccountMode::Agent.label_ko(), "에이전트");
        assert_eq!(AccountMode::Agent.page_path(), AGENT_PATH);
        assert_eq!(AccountMode::Chat.as_str(), "chat");
        assert_eq!(AccountMode::Chat.label_ko(), "일반 채팅");
        assert_eq!(AccountMode::Chat.page_path(), CHAT_PATH);
        for (h, s, ko) in [
            (AccountHealth::Unknown, "unknown", "미확인"),
            (AccountHealth::Ready, "ready", "정상"),
            (AccountHealth::NeedsLogin, "needs_login", "로그인 필요"),
            (AccountHealth::Blocked, "blocked", "차단됨"),
            (AccountHealth::RateLimited, "rate_limited", "요청 한도(429)"),
            (AccountHealth::AccountChanged, "account_changed", "로그인 계정 바뀜"),
            (AccountHealth::Error, "error", "오류"),
        ] {
            assert_eq!(h.as_str(), s);
            assert_eq!(h.label_ko(), ko);
        }
        let wm = WebModel {
            id: "m-1".into(),
            title: "Model 1".into(),
            description: "desc".into(),
            mode_category: Some("MODE_CATEGORY_PRO"),
        };
        let summary = AccountModelSummary::from(&wm);
        assert_eq!(summary.id, "m-1");
        assert_eq!(summary.title, "Model 1");
        assert_eq!(summary.mode_category.as_deref(), Some("MODE_CATEGORY_PRO"));
    }

    #[test]
    fn email_masking_and_hashing_never_expose_raw_address() {
        let raw = "  Alpha.User@Example.COM  ";
        assert_eq!(normalize_email(raw).as_deref(), Some("alpha.user@example.com"));
        let masked = mask_email(raw);
        assert_eq!(masked, "al…@example.com");
        assert!(!masked.contains("alpha.user"));

        assert_eq!(mask_email("ab@example.com"), "a…@example.com");
        assert_eq!(mask_email("a@example.com"), "…@example.com");
        for bad in ["", "   ", "not-an-email", "@example.com", "a@", "a@b@c.com", "a b@example.com", "a\n@example.com"] {
            assert_eq!(normalize_email(bad), None, "{bad:?}");
            assert_eq!(mask_email(bad), "", "{bad:?}");
            assert_eq!(hash_email(bad), "", "{bad:?}");
        }
        let h1 = hash_email("Alpha.User@Example.COM");
        let h2 = hash_email("alpha.user@example.com");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
        assert!(h1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert!(!h1.contains("alpha"));
    }

    #[test]
    fn write_is_atomic_private_and_public_views_hide_email_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_accounts_path(dir.path());
        assert_eq!(AccountsRegistry::read(&path).unwrap(), None);

        let raw_email = "secret.alpha@example.com";
        let mut a = account("Profile A", "알파", AccountMode::Agent, 5, true);
        a.masked_email = mask_email(raw_email);
        a.email_sha256 = hash_email(raw_email);
        let b = account("Profile B", "베타", AccountMode::Chat, 2, true);
        let reg = AccountsRegistry {
            version: 1,
            accounts: vec![a.clone(), b],
        };
        AccountsRegistry::write(&path, &reg).unwrap();

        // Private permissions (0600 on Unix; Windows reports None for ACLs) and lock released.
        assert_ne!(teamproxy_platform::file_is_private(&path), Some(false));
        assert!(!PathBuf::from(format!("{}.lock", path.display())).exists());

        // Raw email never appears on disk.
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains(raw_email));
        assert!(on_disk.contains(&a.email_sha256));

        // Read normalizes priorities densely (2 -> 1, 5 -> 2).
        let loaded = AccountsRegistry::read(&path).unwrap().unwrap();
        assert_eq!(loaded.accounts.len(), 2);
        assert_eq!(loaded.accounts[0].profile_id, "Profile B");
        assert_eq!(loaded.accounts[0].priority, 1);
        assert_eq!(loaded.accounts[1].profile_id, "Profile A");
        assert_eq!(loaded.accounts[1].priority, 2);

        // Public views and AccountRef omit email_sha256 and raw email.
        let views_json = serde_json::to_string(&loaded.public_views()).unwrap();
        let ref_json = serde_json::to_string(&loaded.accounts[1].account_ref()).unwrap();
        for text in [&views_json, &ref_json] {
            assert!(!text.contains(&a.email_sha256), "hash leaked: {text}");
            assert!(!text.contains("email_sha256"), "hash key leaked: {text}");
            assert!(!text.contains(raw_email), "raw email leaked: {text}");
            assert!(text.contains("se…@example.com"), "masked email missing: {text}");
        }
    }

    #[test]
    fn symlinks_and_corrupt_or_duplicate_registries_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        // Broken JSON, non-object, duplicate profile_id, empty profile_id.
        for (name, body) in [
            ("broken.json", "{\"accounts\": ["),
            ("array.json", "[1,2]"),
            (
                "dup.json",
                r#"{"version":1,"accounts":[{"profileId":"Profile A","profileName":"알파","mode":"agent","priority":1},{"profileId":"Profile A","profileName":"알파2","mode":"chat","priority":2}]}"#,
            ),
            (
                "empty_id.json",
                r#"{"version":1,"accounts":[{"profileId":"  ","profileName":"빈","mode":"chat","priority":1}]}"#,
            ),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            assert!(AccountsRegistry::read(&path).is_err(), "{name}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body, "{name} untouched");
        }

        // Empty file reads as default empty registry.
        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, "  \n").unwrap();
        assert_eq!(AccountsRegistry::read(&empty).unwrap(), Some(AccountsRegistry::default()));

        // Symlinked file and symlinked parent directory are refused without touching target.
        let real_dir = dir.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real_file = real_dir.join("gemini-web-accounts.json");
        std::fs::write(&real_file, "{}").unwrap();
        let links = dir.path().join("links");
        let link_file = teamproxy_platform::create_multicall_link(&real_file, &links, "acc_link").unwrap();
        let link_dir = teamproxy_platform::create_multicall_link(&real_dir, &links, "dir_link").unwrap();
        let is_link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        for path in [link_file.clone(), link_dir.join("gemini-web-accounts.json")] {
            if is_link(&link_file) && is_link(&link_dir) {
                let err = AccountsRegistry::read(&path).unwrap_err().to_string();
                assert!(err.contains("심볼릭 링크"), "{err}");
                let werr = AccountsRegistry::write(&path, &AccountsRegistry::default()).unwrap_err().to_string();
                assert!(werr.contains("심볼릭 링크"), "{werr}");
            }
        }
        assert_eq!(std::fs::read_to_string(&real_file).unwrap(), "{}");
    }

    #[test]
    fn resolve_set_enabled_set_priority_and_merge_scan() {
        let mut reg = AccountsRegistry {
            version: 1,
            accounts: vec![
                account("Profile A", "알파", AccountMode::Agent, 1, true),
                account("Profile B", "베타", AccountMode::Chat, 2, true),
                account("Profile C", "감마", AccountMode::Chat, 3, true),
            ],
        };

        assert_eq!(reg.resolve("Profile B").unwrap().profile_id, "Profile B");
        assert_eq!(reg.resolve("2").unwrap().profile_id, "Profile B");
        assert_eq!(reg.resolve(" 3 ").unwrap().profile_id, "Profile C");
        assert!(reg.resolve("").is_none());
        assert!(reg.resolve("0").is_none());
        assert!(reg.resolve("4").is_none());
        assert!(reg.resolve("missing").is_none());

        // Disable Profile B by number.
        let disabled = reg.set_enabled("2", false).unwrap();
        assert!(!disabled.enabled);
        let enabled_ids: Vec<&str> = reg.enabled_in_order().iter().map(|a| a.profile_id.as_str()).collect();
        assert_eq!(enabled_ids, ["Profile A", "Profile C"]);

        // Move Profile C to priority 1; out-of-range priority is rejected.
        assert_eq!(reg.set_priority("Profile C", 0).unwrap_err().kind(), "invalid_request");
        assert_eq!(reg.set_priority("Profile C", 4).unwrap_err().kind(), "invalid_request");
        let moved = reg.set_priority("Profile C", 1).unwrap();
        assert_eq!(moved.priority, 1);
        let order: Vec<(&str, usize)> = reg.accounts.iter().map(|a| (a.profile_id.as_str(), a.priority)).collect();
        assert_eq!(order, [("Profile C", 1), ("Profile A", 2), ("Profile B", 3)]);

        // Re-scan: duplicate Profile A dropped, Profile B removed (not in scan), Profile D added,
        // existing order [Profile C, Profile A] and enabled flags preserved.
        reg.set_enabled("Profile A", false).unwrap();
        reg.merge_scan(vec![
            account("Profile A", "알파 새이름", AccountMode::Agent, 1, true),
            account("Profile A", "알파 중복", AccountMode::Chat, 2, true),
            account("Profile C", "감마", AccountMode::Chat, 3, true),
            account("Profile D", "델타", AccountMode::Chat, 4, false),
        ]);
        let after: Vec<(&str, &str, usize, bool)> = reg
            .accounts
            .iter()
            .map(|a| (a.profile_id.as_str(), a.profile_name.as_str(), a.priority, a.enabled))
            .collect();
        assert_eq!(
            after,
            [
                ("Profile C", "감마", 1, true),
                ("Profile A", "알파 새이름", 2, false),
                ("Profile D", "델타", 3, true),
            ]
        );
    }

    #[test]
    fn file_locked_helpers_and_record_health_never_create_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_accounts_path(dir.path());

        // Missing file: record_health_at must not create the file or its parent directory.
        AccountsRegistry::record_health_at(&path, "Profile A", AccountHealth::RateLimited, "429".into());
        assert!(!path.exists());
        assert!(!path.parent().unwrap().exists());
        assert_eq!(
            AccountsRegistry::set_enabled_at(&path, "Profile A", false).unwrap_err().kind(),
            "account_not_found"
        );

        let reg = AccountsRegistry {
            version: 1,
            accounts: vec![
                account("Profile A", "알파", AccountMode::Agent, 1, true),
                account("Profile B", "베타", AccountMode::Chat, 2, true),
            ],
        };
        AccountsRegistry::write(&path, &reg).unwrap();

        let updated = AccountsRegistry::set_enabled_at(&path, "Profile A", false).unwrap();
        assert!(!updated.resolve("Profile A").unwrap().enabled);

        let reordered = AccountsRegistry::set_priority_at(&path, "Profile B", 1).unwrap();
        assert_eq!(reordered.accounts[0].profile_id, "Profile B");
        assert_eq!(reordered.accounts[1].profile_id, "Profile A");

        AccountsRegistry::record_health_at(
            &path,
            "Profile B",
            AccountHealth::RateLimited,
            "요청 한도(429)".into(),
        );
        let reloaded = AccountsRegistry::read(&path).unwrap().unwrap();
        let b = reloaded.resolve("Profile B").unwrap();
        assert_eq!(b.status, AccountHealth::RateLimited);
        assert_eq!(b.status_reason, "요청 한도(429)");
    }

    #[test]
    fn symlinked_config_dir_without_registry_returns_none_while_symlinked_registry_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real_cfg = dir.path().join("real-config");
        std::fs::create_dir_all(&real_cfg).unwrap();
        let sym_cfg = teamproxy_platform::create_multicall_link(&real_cfg, dir.path(), "sym-config").unwrap();
        let is_link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        if !is_link(&sym_cfg) {
            // Windows makes `.cmd` shims instead of symlinks.
            return;
        }

        // Absent registry under a symlinked ~/.config returns Ok(None) (v2.0.29 compatibility).
        let path = default_accounts_path(&sym_cfg);
        assert_eq!(AccountsRegistry::read(&path).unwrap(), None);

        // Creating and reading a real registry under a symlinked ~/.config succeeds too.
        let reg = AccountsRegistry {
            version: 1,
            accounts: vec![account("Profile A", "알파", AccountMode::Agent, 1, true)],
        };
        AccountsRegistry::write(&path, &reg).unwrap();
        let loaded = AccountsRegistry::read(&path).unwrap().unwrap();
        assert_eq!(loaded.accounts.len(), 1);
        assert_eq!(loaded.accounts[0].profile_id, "Profile A");

        // A dangling symlink at the registry path itself is still refused on read and write.
        let temp_target = dir.path().join("ephemeral-target.json");
        std::fs::write(&temp_target, "{}").unwrap();
        let broken_link = teamproxy_platform::create_multicall_link(
            &temp_target,
            dir.path(),
            "dangling-accounts.json",
        )
        .unwrap();
        std::fs::remove_file(&temp_target).unwrap();
        if is_link(&broken_link) {
            let rerr = AccountsRegistry::read(&broken_link).unwrap_err().to_string();
            assert!(rerr.contains("심볼릭 링크"), "{rerr}");
            let werr = AccountsRegistry::write(&broken_link, &reg).unwrap_err().to_string();
            assert!(werr.contains("심볼릭 링크"), "{werr}");
        }

        // A symlinked immediate `teamproxy` folder is refused on read, write, and merge_scan_at.
        let real_tp = dir.path().join("real-tp");
        std::fs::create_dir_all(&real_tp).unwrap();
        std::fs::write(real_tp.join("gemini-web-accounts.json"), "{}").unwrap();
        let sym_tp_parent = dir.path().join("cfg2");
        std::fs::create_dir_all(&sym_tp_parent).unwrap();
        let sym_tp = teamproxy_platform::create_multicall_link(&real_tp, &sym_tp_parent, "teamproxy").unwrap();
        if is_link(&sym_tp) {
            let under_sym_tp = sym_tp.join("gemini-web-accounts.json");
            let rerr = AccountsRegistry::read(&under_sym_tp).unwrap_err().to_string();
            assert!(rerr.contains("심볼릭 링크"), "{rerr}");
            let werr = AccountsRegistry::write(&under_sym_tp, &reg).unwrap_err().to_string();
            assert!(werr.contains("심볼릭 링크"), "{werr}");
            let merr = AccountsRegistry::merge_scan_at(&under_sym_tp, reg.accounts.clone())
                .unwrap_err()
                .to_string();
            assert!(merr.contains("심볼릭 링크"), "{merr}");
        }
    }

    #[test]
    fn registry_errors_never_leak_local_file_paths() {
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        // Broken JSON, non-object, bad schema, duplicate/empty profileId.
        for (name, body, needle) in [
            ("broken.json", "{\"accounts\": [", "건드리지 않았습니다"),
            ("array.json", "[1,2]", "건드리지 않았습니다"),
            ("bad_schema.json", r#"{"version":1,"accounts":"oops"}"#, "건드리지 않았습니다"),
            (
                "dup.json",
                r#"{"version":1,"accounts":[{"profileId":"Profile A","profileName":"알파","mode":"agent","priority":1},{"profileId":"Profile A","profileName":"알파2","mode":"chat","priority":2}]}"#,
                "중복된 profileId",
            ),
            (
                "empty_id.json",
                r#"{"version":1,"accounts":[{"profileId":"  ","profileName":"빈","mode":"chat","priority":1}]}"#,
                "비어 있는 profileId",
            ),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            let err = AccountsRegistry::read(&path).unwrap_err().to_string();
            assert!(err.contains(needle), "{name}: {err}");
            assert!(!err.contains(&dir_str), "{name} leaked local path: {err}");
        }

        // Read failure (a directory sits at the registry path).
        let as_dir = dir.path().join("as_dir.json");
        std::fs::create_dir_all(&as_dir).unwrap();
        let rerr = AccountsRegistry::read(&as_dir).unwrap_err().to_string();
        assert!(!rerr.contains(&dir_str), "read error leaked path: {rerr}");

        // Lock/write failure (a regular file blocks the parent directory).
        let blocker = dir.path().join("blocker_file");
        std::fs::write(&blocker, "x").unwrap();
        let blocked_path = blocker.join("gemini-web-accounts.json");
        let werr = AccountsRegistry::write(&blocked_path, &AccountsRegistry::default())
            .unwrap_err()
            .to_string();
        assert!(!werr.contains(&dir_str), "write/lock error leaked path: {werr}");

        // Symlink errors must also never leak the local directory path.
        let real_file = dir.path().join("real.json");
        std::fs::write(&real_file, "{}").unwrap();
        let link = teamproxy_platform::create_multicall_link(&real_file, dir.path(), "sym.json").unwrap();
        if std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
            let serr = AccountsRegistry::read(&link).unwrap_err().to_string();
            assert!(serr.contains("심볼릭 링크"), "{serr}");
            assert!(!serr.contains(&dir_str), "symlink error leaked path: {serr}");
        }
    }

    #[test]
    fn merge_scan_preserves_identity_mode_and_models_on_failed_profiles() {
        let mut a = account("Profile A", "알파", AccountMode::Agent, 1, false);
        a.models = vec![
            AccountModelSummary {
                id: "m-agent".into(),
                title: "Agent Pro".into(),
                english_title: Some("Agent Pro".into()),
                mode_category: Some("MODE_CATEGORY_PRO".into()),
            },
            AccountModelSummary {
                id: "m-fast".into(),
                title: "Fast".into(),
                english_title: Some("Fast".into()),
                mode_category: Some("MODE_CATEGORY_FAST".into()),
            },
        ];
        let b = account("Profile B", "베타", AccountMode::Chat, 2, true);
        let a_sha = a.email_sha256.clone();
        let a_masked = a.masked_email.clone();
        let b_sha = b.email_sha256.clone();
        let b_masked = b.masked_email.clone();
        let b_models = b.models.clone();

        let mut reg = AccountsRegistry {
            version: 1,
            accounts: vec![a.clone(), b.clone()],
        };

        // Unverified scan failures (empty sha/masked/models, temporary default mode) keep
        // previous identity, mode, models, and enabled flag while refreshing name/status/time.
        reg.merge_scan(vec![
            GeminiWebAccount {
                profile_id: "Profile A".into(),
                profile_name: "알파 새이름".into(),
                is_default_profile: true,
                masked_email: String::new(),
                email_sha256: String::new(),
                mode: AccountMode::Chat,
                enabled: true,
                priority: 1,
                status: AccountHealth::NeedsLogin,
                status_reason: "로그인 필요".into(),
                last_checked_ms: 2_000,
                models: Vec::new(),
                usage: None,
            },
            GeminiWebAccount {
                profile_id: "Profile B".into(),
                profile_name: "베타".into(),
                is_default_profile: false,
                masked_email: String::new(),
                email_sha256: String::new(),
                mode: AccountMode::Agent,
                enabled: true,
                priority: 2,
                status: AccountHealth::Error,
                status_reason: "확인 실패".into(),
                last_checked_ms: 2_000,
                models: Vec::new(),
                usage: None,
            },
        ]);

        let ra = reg.resolve("Profile A").unwrap().clone();
        assert!(!ra.enabled);
        assert_eq!(ra.profile_name, "알파 새이름");
        assert_eq!(ra.mode, AccountMode::Agent);
        assert_eq!(ra.masked_email, a_masked);
        assert_eq!(ra.email_sha256, a_sha);
        assert_eq!(ra.models, a.models);
        assert_eq!(ra.status, AccountHealth::NeedsLogin);
        assert_eq!(ra.status_reason, "로그인 필요");
        assert_eq!(ra.last_checked_ms, 2_000);

        let rb = reg.resolve("Profile B").unwrap();
        assert!(rb.enabled);
        assert_eq!(rb.mode, AccountMode::Chat);
        assert_eq!(rb.masked_email, b_masked);
        assert_eq!(rb.email_sha256, b_sha);
        assert_eq!(rb.models, b_models);
        assert_eq!(rb.status, AccountHealth::Error);

        // When a signed-in page WAS verified (non-empty email_sha256) and only model fetch failed,
        // the newly observed mode is kept while the same account's old models are preserved.
        let verified = |masked_email: String, email_sha256: String| GeminiWebAccount {
            profile_id: "Profile B".into(),
            profile_name: "베타".into(),
            is_default_profile: false,
            masked_email,
            email_sha256,
            mode: AccountMode::Agent,
            enabled: true,
            priority: 2,
            status: AccountHealth::Error,
            status_reason: "응답 형식 오류(모델 목록)".into(),
            last_checked_ms: 3_000,
            models: Vec::new(),
            usage: None,
        };
        reg.merge_scan(vec![ra.clone(), verified(b_masked, b_sha)]);
        let rb2 = reg.resolve("Profile B").unwrap();
        assert_eq!(rb2.mode, AccountMode::Agent);
        assert_eq!(rb2.models, b_models);
        assert_eq!(rb2.status, AccountHealth::Error);

        // Signed in as someone else: the new identity is kept without the old account's models.
        let new_email = "other.beta@example.com";
        reg.merge_scan(vec![ra, verified(mask_email(new_email), hash_email(new_email))]);
        let rb3 = reg.resolve("Profile B").unwrap();
        assert_eq!(rb3.mode, AccountMode::Agent);
        assert_eq!(rb3.masked_email, mask_email(new_email));
        assert_eq!(rb3.email_sha256, hash_email(new_email));
        assert!(!b_models.is_empty());
        assert_eq!(rb3.models, Vec::new(), "another account's model list is not carried over");
        assert_eq!(rb3.status, AccountHealth::Error);
    }

    #[test]
    fn merge_scan_at_preserves_concurrent_edits_under_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_accounts_path(dir.path());
        let initial = AccountsRegistry {
            version: 1,
            accounts: vec![
                account("Profile A", "알파", AccountMode::Agent, 1, true),
                account("Profile B", "베타", AccountMode::Chat, 2, true),
                account("Profile C", "감마", AccountMode::Chat, 3, true),
            ],
        };
        let b_sha = initial.accounts[1].email_sha256.clone();
        let b_models = initial.accounts[1].models.clone();
        AccountsRegistry::write(&path, &initial).unwrap();

        // Concurrent edits arrive while a scan is in flight: disable A, promote C to #1.
        AccountsRegistry::set_enabled_at(&path, "Profile A", false).unwrap();
        AccountsRegistry::set_priority_at(&path, "Profile C", 1).unwrap();

        let scanned = vec![
            account("Profile A", "알파", AccountMode::Agent, 1, true),
            GeminiWebAccount {
                profile_id: "Profile B".into(),
                profile_name: "베타".into(),
                is_default_profile: false,
                masked_email: String::new(),
                email_sha256: String::new(),
                mode: AccountMode::Agent,
                enabled: true,
                priority: 2,
                status: AccountHealth::Error,
                status_reason: "확인 실패".into(),
                last_checked_ms: 2_000,
                models: Vec::new(),
                usage: None,
            },
            account("Profile C", "감마", AccountMode::Chat, 3, true),
        ];

        let merged = AccountsRegistry::merge_scan_at(&path, scanned).unwrap();
        let reloaded = AccountsRegistry::read(&path).unwrap().unwrap();
        assert_eq!(merged, reloaded);
        let order: Vec<(&str, usize, bool)> = reloaded
            .accounts
            .iter()
            .map(|a| (a.profile_id.as_str(), a.priority, a.enabled))
            .collect();
        assert_eq!(
            order,
            [
                ("Profile C", 1, true),
                ("Profile A", 2, false),
                ("Profile B", 3, true),
            ]
        );
        let b = reloaded.resolve("Profile B").unwrap();
        assert_eq!(b.mode, AccountMode::Chat);
        assert_eq!(b.email_sha256, b_sha);
        assert_eq!(b.models, b_models);
    }

    #[test]
    fn merge_scan_orders_new_accounts_agent_then_default_then_scan_order_and_preserves_user_order() {
        let mut p_chat1 = account("Profile X", "챗1", AccountMode::Chat, 1, true);
        p_chat1.is_default_profile = false;
        let mut p_agent_default = account("Profile Y", "에이전트기본", AccountMode::Agent, 2, true);
        p_agent_default.is_default_profile = true;
        let mut p_chat2 = account("Profile Z", "챗2", AccountMode::Chat, 3, true);
        p_chat2.is_default_profile = false;

        // First scan with profiles() order [chat, agent(default), chat]: agent(default) must be #1,
        // and the remaining chat accounts keep their profiles() discovery order.
        let mut reg = AccountsRegistry::default();
        reg.merge_scan(vec![p_chat1.clone(), p_agent_default.clone(), p_chat2.clone()]);
        let first_order: Vec<(&str, usize, AccountMode)> = reg
            .accounts
            .iter()
            .map(|a| (a.profile_id.as_str(), a.priority, a.mode))
            .collect();
        assert_eq!(
            first_order,
            [
                ("Profile Y", 1, AccountMode::Agent),
                ("Profile X", 2, AccountMode::Chat),
                ("Profile Z", 3, AccountMode::Chat),
            ]
        );

        // Also check full tie-break hierarchy for newly discovered accounts:
        // ① agent before chat, ② is_default_profile first, ③ profiles() order.
        let mut reg_tie = AccountsRegistry::default();
        let mut c_non = account("C1", "c1", AccountMode::Chat, 1, true);
        c_non.is_default_profile = false;
        let mut c_def = account("C2", "c2", AccountMode::Chat, 2, true);
        c_def.is_default_profile = true;
        let mut a_non = account("A1", "a1", AccountMode::Agent, 3, true);
        a_non.is_default_profile = false;
        let mut a_def = account("A2", "a2", AccountMode::Agent, 4, true);
        a_def.is_default_profile = true;
        reg_tie.merge_scan(vec![c_non, c_def, a_non, a_def]);
        let tie_ids: Vec<&str> = reg_tie.accounts.iter().map(|a| a.profile_id.as_str()).collect();
        assert_eq!(tie_ids, ["A2", "A1", "C2", "C1"]);

        // User moves Profile Z (chat) to #1 and disables Profile X; re-scan must preserve user order & enabled.
        reg.set_priority("Profile Z", 1).unwrap();
        reg.set_enabled("Profile X", false).unwrap();
        reg.merge_scan(vec![p_chat1, p_agent_default, p_chat2]);
        let rescan_order: Vec<(&str, usize, bool)> = reg
            .accounts
            .iter()
            .map(|a| (a.profile_id.as_str(), a.priority, a.enabled))
            .collect();
        assert_eq!(
            rescan_order,
            [
                ("Profile Z", 1, true),
                ("Profile Y", 2, true),
                ("Profile X", 3, false),
            ]
        );
    }

    #[test]
    fn enabled_models_union_excludes_disabled_accounts_and_backfills_english_titles() {
        let mut a = account("Profile A", "알파", AccountMode::Agent, 1, true);
        a.models = vec![
            AccountModelSummary {
                id: "m-1".into(),
                title: "카본".into(),
                english_title: None,
                mode_category: Some("MODE_CATEGORY_ULTRA".into()),
            },
            AccountModelSummary {
                id: "m-2".into(),
                title: "Neon".into(),
                english_title: Some("Neon".into()),
                mode_category: Some("MODE_CATEGORY_PRO".into()),
            },
        ];
        let mut b = account("Profile B", "베타", AccountMode::Chat, 2, false);
        b.models = vec![AccountModelSummary {
            id: "m-disabled-only".into(),
            title: "Disabled".into(),
            english_title: Some("Disabled".into()),
            mode_category: Some("MODE_CATEGORY_FAST".into()),
        }];
        let mut c = account("Profile C", "감마", AccountMode::Chat, 3, true);
        c.models = vec![
            AccountModelSummary {
                id: "m-1".into(),
                title: "카본".into(),
                english_title: Some("Carbon".into()),
                mode_category: Some("MODE_CATEGORY_ULTRA".into()),
            },
            AccountModelSummary {
                id: "m-3".into(),
                title: "4 Hydrogen".into(),
                english_title: Some("4 Hydrogen".into()),
                mode_category: Some("MODE_CATEGORY_FAST".into()),
            },
        ];

        let reg = AccountsRegistry {
            version: 1,
            accounts: vec![a, b, c],
        };
        let union = reg.enabled_models_union();
        let ids: Vec<&str> = union.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["m-1", "m-2", "m-3"]);
        assert_eq!(union[0].english_title.as_deref(), Some("Carbon"));
        assert_eq!(union[1].english_title.as_deref(), Some("Neon"));
        assert_eq!(union[2].english_title.as_deref(), Some("4 Hydrogen"));

        // Legacy JSON without `englishTitle` still deserializes cleanly.
        let legacy: AccountModelSummary =
            serde_json::from_str(r#"{"id":"m-old","title":"카본","modeCategory":"MODE_CATEGORY_ULTRA"}"#)
                .unwrap();
        assert_eq!(legacy.id, "m-old");
        assert_eq!(legacy.english_title, None);
    }

    #[test]
    fn legacy_v1_registry_without_usage_reads_and_saves_losslessly() {
        let dir = tempfile::tempdir().unwrap();
        let path = default_accounts_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let v1_json = r#"{
  "version": 1,
  "accounts": [
    {
      "profileId": "Profile A",
      "profileName": "알파",
      "isDefaultProfile": true,
      "maskedEmail": "al…@example.com",
      "emailSha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
      "mode": "agent",
      "enabled": true,
      "priority": 1,
      "status": "ready",
      "statusReason": "",
      "lastCheckedMs": 1700000000000,
      "models": [{"id": "m-1", "title": "Pro", "modeCategory": "MODE_CATEGORY_PRO"}]
    }
  ]
}"#;
        std::fs::write(&path, v1_json).unwrap();
        let reg = AccountsRegistry::read(&path).unwrap().unwrap();
        assert_eq!(reg.version, 1);
        assert_eq!(reg.accounts.len(), 1);
        assert_eq!(reg.accounts[0].usage, None);

        AccountsRegistry::write(&path, &reg).unwrap();
        let reloaded = AccountsRegistry::read(&path).unwrap().unwrap();
        assert_eq!(reloaded, reg);
    }

    #[test]
    fn a_rescan_signed_in_as_another_account_inherits_nothing_from_the_old_one() {
        use super::super::protocol::Effort;
        use super::super::usage::{ParsedUsagePage, UnresolvedLimitSignal, UsagePct, UsageWindow};

        let now = crate::config::now_ms();
        let mut old_usage = AccountUsage::default();
        old_usage.apply_query_ok(
            ParsedUsagePage {
                five_hour: None,
                weekly: Some(UsageWindow {
                    percent_used: UsagePct::FULL,
                    remaining_credits: Some(0),
                    reset_at_ms: Some(now + 5 * 86_400_000),
                }),
                daily_remaining: Some(3),
                subscription_tier: None,
            },
            now - 60_000,
        );
        old_usage.mark_unresolved_limit(UnresolvedLimitSignal::Unknown, now - 50_000);
        let mut old = account("Profile A", "알파", AccountMode::Agent, 1, false);
        old.email_sha256 = hash_email("first.owner@example.com");
        old.usage = Some(old_usage.clone());

        let rescan = |email: &str, status: AccountHealth| {
            let mut fresh = account("Profile A", "알파", AccountMode::Agent, 1, true);
            fresh.email_sha256 = hash_email(email);
            fresh.status = status;
            let mut failed = AccountUsage::default();
            failed.apply_query_err("사용량을 읽지 못함(응답 없음)".into());
            fresh.usage = Some(failed);
            let mut reg = AccountsRegistry { version: 1, accounts: vec![old.clone()] };
            reg.merge_scan_with_meta(vec![ScannedAccount {
                account: fresh,
                started_at_ms: Some(now - 1_000),
                query_ok: false,
                mode_quota_ok: false,
            }]);
            reg.accounts.remove(0)
        };

        for status in [AccountHealth::Ready, AccountHealth::Error] {
            let other = rescan("second.owner@example.com", status);
            let u = other.usage.as_ref().unwrap();
            assert_eq!(u.weekly, None, "another account's weekly limit is not carried over");
            assert_eq!(u.active_pre_send_limit(AccountMode::Agent, None, Effort::Auto, now), None);
            assert!(!other.has_unresolved_limit_at(now), "nor its pushed-back mark");
            assert!(!other.enabled, "the profile's own on/off choice stays");
        }

        // The same account keeps its last measurements, as before.
        let same = rescan("first.owner@example.com", AccountHealth::Ready);
        assert_eq!(same.usage.as_ref().unwrap().weekly, old_usage.weekly);
        assert!(same.has_unresolved_limit_at(now));
    }

    #[test]
    fn usage_persists_privately_and_merge_scan_preserves_measurements_on_failure() {
        use super::super::usage::{ParsedUsagePage, UsagePct, UsageWindow};

        let dir = tempfile::tempdir().unwrap();
        let path = default_accounts_path(dir.path());
        let raw_email = "secret.usage@example.com";

        let mut prev_usage = AccountUsage::default();
        prev_usage.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_ratio(0.25).unwrap(),
                    remaining_credits: Some(750),
                    reset_at_ms: Some(1_766_010_000_000),
                }),
                weekly: Some(UsageWindow {
                    percent_used: UsagePct::from_ratio(0.05).unwrap(),
                    remaining_credits: Some(9_500),
                    reset_at_ms: Some(1_766_500_000_000),
                }),
                daily_remaining: Some(20),
                subscription_tier: Some("AI_ULTRA".into()),
            },
            1_766_000_000_000,
        );

        let mut a = account("Profile A", "알파", AccountMode::Agent, 1, true);
        a.masked_email = mask_email(raw_email);
        a.email_sha256 = hash_email(raw_email);
        a.usage = Some(prev_usage.clone());
        let b = account("Profile B", "베타", AccountMode::Chat, 2, true);

        // Missing file: record_usage_at never creates file; update_usages_at returns account_not_found.
        AccountsRegistry::record_usage_at(&path, "Profile A", prev_usage.clone(), None);
        assert!(!path.exists());
        assert_eq!(
            AccountsRegistry::update_usages_at(&path, &[]).unwrap_err().kind(),
            "account_not_found"
        );

        let mut reg = AccountsRegistry {
            version: 1,
            accounts: vec![a.clone(), b],
        };
        AccountsRegistry::write(&path, &reg).unwrap();
        assert_ne!(teamproxy_platform::file_is_private(&path), Some(false));

        // Public views & AccountRef include usage but never expose email_sha256 or raw email.
        let view_json = serde_json::to_string(&reg.public_views()).unwrap();
        let ref_json = serde_json::to_string(&reg.accounts[0].account_ref()).unwrap();
        for text in [&view_json, &ref_json] {
            assert!(text.contains("25.0") || text.contains("25"), "{text}");
            assert!(!text.contains(&a.email_sha256), "hash leaked: {text}");
            assert!(!text.contains("email_sha256"), "hash key leaked: {text}");
            assert!(!text.contains(raw_email), "raw email leaked: {text}");
        }

        // merge_scan: failed profile (usage: None) keeps old usage; error-only usage preserves
        // prior measurements and fetched_at_ms while recording last_error.
        let mut failed_usage = AccountUsage::default();
        failed_usage.apply_query_err("사용량을 읽지 못함(웹 쿼리 오류)".into());
        let mut a_err_scan = account("Profile A", "알파", AccountMode::Agent, 1, true);
        a_err_scan.email_sha256 = a.email_sha256.clone();
        a_err_scan.usage = Some(failed_usage.clone());
        let mut b_none_scan = account("Profile B", "베타", AccountMode::Chat, 2, true);
        b_none_scan.status = AccountHealth::NeedsLogin;
        b_none_scan.usage = None;
        reg.accounts[1].usage = Some(prev_usage.clone());

        reg.merge_scan(vec![a_err_scan, b_none_scan]);
        let ra_usage = reg.resolve("Profile A").unwrap().usage.as_ref().unwrap();
        assert_eq!(ra_usage.five_hour, prev_usage.five_hour);
        assert_eq!(ra_usage.fetched_at_ms, prev_usage.fetched_at_ms);
        assert_eq!(ra_usage.last_error.as_deref(), Some("사용량을 읽지 못함(웹 쿼리 오류)"));
        let rb_usage = reg.resolve("Profile B").unwrap().usage.as_ref().unwrap();
        assert_eq!(rb_usage, &prev_usage);

        // record_usage_at and update_usages_at atomically persist usage updates.
        AccountsRegistry::record_usage_at(
            &path,
            "Profile A",
            failed_usage,
            Some((AccountHealth::Ready, String::new())),
        );
        let after_rec = AccountsRegistry::read(&path).unwrap().unwrap();
        let rec_u = after_rec.resolve("Profile A").unwrap().usage.as_ref().unwrap();
        assert_eq!(rec_u.five_hour, prev_usage.five_hour);
        assert_eq!(rec_u.last_error.as_deref(), Some("사용량을 읽지 못함(웹 쿼리 오류)"));

        let updated = AccountsRegistry::update_usages_at(
            &path,
            &[AccountUsageUpdate {
                profile_id: "Profile B".to_string(),
                usage: prev_usage.clone(),
                health: Some((AccountHealth::Ready, "정상".into())),
                started_at_ms: crate::config::now_ms(),
                query_ok: true,
                mode_quota_ok: true,
            }],
        )
        .unwrap();
        assert_eq!(updated.resolve("Profile B").unwrap().usage.as_ref(), Some(&prev_usage));
        assert_eq!(updated.resolve("Profile B").unwrap().status_reason, "정상");
    }

    #[test]
    fn apply_usage_update_protects_fresher_measurements_and_quota_hits_until_newer_refresh() {
        use super::super::usage::{ParsedModeQuota, ParsedUsagePage, QuotaScope, UsagePct, UsageWindow};

        let t0 = 1_766_000_000_000i64;
        let t1 = t0 + 10_000;
        let t2 = t0 + 20_000;
        let reset_future = t0 + 3_600_000;

        let mut reg = AccountsRegistry {
            version: 1,
            accounts: vec![account("Profile A", "알파", AccountMode::Agent, 1, true)],
        };

        // T1: live turn records fresher measurement (80%) + quota hit + RateLimited.
        let mut t1_usage = AccountUsage::default();
        t1_usage.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(8_000),
                    remaining_credits: Some(200),
                    reset_at_ms: Some(reset_future),
                }),
                weekly: None,
                daily_remaining: Some(2),
                subscription_tier: Some("AI_ULTRA".into()),
            },
            t1,
        );
        t1_usage.record_quota_hit_at(QuotaScope::Query, Some(reset_future), t1);
        reg.apply_usage_update(
            AccountUsageUpdate {
                profile_id: "Profile A".into(),
                usage: t1_usage.clone(),
                health: Some((AccountHealth::RateLimited, "한도 도달".into())),
                started_at_ms: t1,
                query_ok: true,
                mode_quota_ok: true,
            },
            t1,
        );

        // Late-arriving T0 refresh (started before T1) with older healthy snapshot must NOT
        // overwrite T1 measurement, quota hit, RateLimited health, or last_checked_ms.
        let mut stale_t0 = AccountUsage::default();
        stale_t0.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(200),
                    remaining_credits: Some(980),
                    reset_at_ms: Some(reset_future),
                }),
                weekly: None,
                daily_remaining: Some(10),
                subscription_tier: Some("AI_ULTRA".into()),
            },
            t0 + 500,
        );
        stale_t0.apply_mode_quota(ParsedModeQuota::default());
        reg.apply_usage_update(
            AccountUsageUpdate {
                profile_id: "Profile A".into(),
                usage: stale_t0.clone(),
                health: Some((AccountHealth::Ready, String::new())),
                started_at_ms: t0,
                query_ok: true,
                mode_quota_ok: true,
            },
            t1 + 5_000,
        );
        let acc = reg.resolve("Profile A").unwrap();
        assert_eq!(acc.status, AccountHealth::RateLimited);
        assert_eq!(acc.status_reason, "한도 도달");
        assert_eq!(acc.last_checked_ms, t1);
        let u = acc.usage.as_ref().unwrap();
        assert_eq!(u.fetched_at_ms, t1);
        assert_eq!(u.five_hour.as_ref().unwrap().percent_used.bps(), 8_000);
        assert_eq!(u.quota_limited_until_ms, Some(reset_future));
        assert_eq!(u.quota_recorded_at_ms, Some(t1));

        // Even if T1 had no fresher fetched_at_ms (fetched_at_ms == 0, quota-hit only), a late T0
        // refresh still cannot clear the T1 quota hit or downgrade RateLimited to Ready.
        let mut reg_quota_only = AccountsRegistry {
            version: 1,
            accounts: vec![account("Profile A", "알파", AccountMode::Agent, 1, true)],
        };
        let mut quota_only = AccountUsage::default();
        quota_only.record_quota_hit_at(QuotaScope::Agent, Some(reset_future), t1);
        reg_quota_only.apply_usage_update(
            AccountUsageUpdate {
                profile_id: "Profile A".into(),
                usage: quota_only,
                health: Some((AccountHealth::RateLimited, "에이전트(Remy) 한도 도달".into())),
                started_at_ms: t1,
                query_ok: false,
                mode_quota_ok: false,
            },
            t1,
        );
        reg_quota_only.apply_usage_update(
            AccountUsageUpdate {
                profile_id: "Profile A".into(),
                usage: stale_t0,
                health: Some((AccountHealth::Ready, String::new())),
                started_at_ms: t0,
                query_ok: true,
                mode_quota_ok: true,
            },
            t1 + 5_000,
        );
        let acc_q = reg_quota_only.resolve("Profile A").unwrap();
        assert_eq!(acc_q.status, AccountHealth::RateLimited);
        let u_q = acc_q.usage.as_ref().unwrap();
        assert_eq!(u_q.quota_limited_until_ms, Some(reset_future));
        assert_eq!(u_q.quota_limited_scope, Some(QuotaScope::Agent));
        assert_eq!(u_q.quota_recorded_at_ms, Some(t1));

        // T2 (>= T1) fresh healthy refresh cleanly clears the quota hit and restores Ready.
        let mut fresh_t2 = AccountUsage::default();
        fresh_t2.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(100),
                    remaining_credits: Some(990),
                    reset_at_ms: Some(reset_future),
                }),
                weekly: None,
                daily_remaining: Some(15),
                subscription_tier: Some("AI_ULTRA".into()),
            },
            t2,
        );
        fresh_t2.apply_mode_quota(ParsedModeQuota::default());
        reg.apply_usage_update(
            AccountUsageUpdate {
                profile_id: "Profile A".into(),
                usage: fresh_t2,
                health: Some((AccountHealth::Ready, String::new())),
                started_at_ms: t2,
                query_ok: true,
                mode_quota_ok: true,
            },
            t2 + 100,
        );
        let recovered = reg.resolve("Profile A").unwrap();
        assert_eq!(recovered.status, AccountHealth::Ready);
        assert_eq!(recovered.status_reason, "");
        let u_rec = recovered.usage.as_ref().unwrap();
        assert_eq!(u_rec.fetched_at_ms, t2);
        assert_eq!(u_rec.five_hour.as_ref().unwrap().percent_used.bps(), 100);
        assert_eq!(u_rec.quota_limited_until_ms, None);
        assert_eq!(u_rec.quota_recorded_at_ms, None);

        // A long turn started before T2 (started_at_ms = t1) whose post-turn read finished after
        // T2 (fetched_at_ms = t2 + 5_000) still updates the measurement because its fetched_at_ms
        // is strictly newer than the stored snapshot.
        let t3 = t2 + 5_000;
        let mut fresher_long_turn = AccountUsage::default();
        fresher_long_turn.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(250),
                    remaining_credits: Some(975),
                    reset_at_ms: Some(reset_future),
                }),
                weekly: None,
                daily_remaining: Some(14),
                subscription_tier: Some("AI_ULTRA".into()),
            },
            t3,
        );
        fresher_long_turn.apply_mode_quota(ParsedModeQuota::default());
        reg.apply_usage_update(
            AccountUsageUpdate {
                profile_id: "Profile A".into(),
                usage: fresher_long_turn,
                health: Some((AccountHealth::Ready, String::new())),
                started_at_ms: t1,
                query_ok: true,
                mode_quota_ok: true,
            },
            t3 + 50,
        );
        let after_long = reg.resolve("Profile A").unwrap().usage.as_ref().unwrap();
        assert_eq!(after_long.fetched_at_ms, t3);
        assert_eq!(after_long.five_hour.as_ref().unwrap().percent_used.bps(), 250);

        // Post-turn afterUsage observed at t4 >= t3 where UsagePageQuery failed (`query_ok = false`)
        // but VxUbXb succeeded (`mode_quota_ok = true`, new mode lock) preserves t3's measurements
        // while applying the fresh mode lock.
        let t4 = t3 + 1_000;
        let mut vx_only = AccountUsage::default();
        vx_only.apply_query_err("UsagePageQuery 실패".to_string());
        vx_only.apply_mode_quota(ParsedModeQuota {
            disabled_modes: vec![super::super::usage::DisabledModeInfo {
                mode_category: "MODE_CATEGORY_AGENT".into(),
                disabled_thinking_levels: vec![],
                hosts: vec![],
                refill_at_ms: Some(t4 + 1_800_000),
            }],
            refill_at_ms: Some(t4 + 1_800_000),
            budget_warning: super::super::usage::BudgetWarningLevel::Low,
        });
        reg.apply_usage_update(
            AccountUsageUpdate {
                profile_id: "Profile A".into(),
                usage: vx_only,
                health: None,
                started_at_ms: t4,
                query_ok: false,
                mode_quota_ok: true,
            },
            t4,
        );
        let after_vx = reg.resolve("Profile A").unwrap().usage.as_ref().unwrap();
        assert_eq!(after_vx.fetched_at_ms, t3);
        assert_eq!(after_vx.five_hour.as_ref().unwrap().percent_used.bps(), 250);
        assert_eq!(after_vx.disabled_modes.len(), 1);
        assert_eq!(after_vx.disabled_modes[0].mode_category, "MODE_CATEGORY_AGENT");
    }

    #[test]
    fn guessing_helpers_are_test_only_and_explicit_meta_clears_mode_locks_on_query_error() {
        use super::super::usage::{
            BudgetWarningLevel, DisabledModeInfo, ParsedModeQuota, ParsedUsagePage, UsagePct,
            UsageWindow,
        };

        // Production code must use the explicit-meta APIs (`merge_scan_with_meta`,
        // `merge_scan_at_with_meta`, `apply_usage_update`, `record_usage_update_at`) so
        // `mode_quota_ok` is never mis-guessed from `last_error.is_none()`.
        let src = include_str!("accounts.rs");
        let prod_src = src.split("\n#[cfg(test)]\nmod tests").next().unwrap_or(src);
        for forbidden in [
            "pub fn merge_scan(",
            "pub fn merge_scan_at(",
            "pub fn update_usage(",
            "pub fn record_usage_at(",
        ] {
            assert!(
                !prod_src.contains(forbidden),
                "guessing helper must not remain public production API: {forbidden}"
            );
        }

        let t1 = 1_766_000_000_000i64;
        let t2 = t1 + 60_000;
        let mut locked = AccountUsage::default();
        locked.apply_query_ok(
            ParsedUsagePage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(400),
                    remaining_credits: Some(960),
                    reset_at_ms: Some(t1 + 3_600_000),
                }),
                weekly: None,
                daily_remaining: Some(10),
                subscription_tier: Some("AI_PRO".into()),
            },
            t1,
        );
        locked.apply_mode_quota(ParsedModeQuota {
            disabled_modes: vec![DisabledModeInfo {
                mode_category: "AGENT".into(),
                disabled_thinking_levels: vec![],
                hosts: vec![],
                refill_at_ms: Some(t1 + 1_800_000),
            }],
            refill_at_ms: Some(t1 + 1_800_000),
            budget_warning: BudgetWarningLevel::Low,
        });

        let mut acc = account("Profile A", "알파", AccountMode::Agent, 1, true);
        acc.usage = Some(locked.clone());
        let mut reg = AccountsRegistry {
            accounts: vec![acc.clone()],
            ..AccountsRegistry::default()
        };

        // UsagePageQuery failed (`last_error = Some(...)`, `query_ok = false`),
        // while VxUbXb succeeded with cleared locks (`mode_quota_ok = true`, `disabled_modes: []`).
        let mut partial = AccountUsage {
            last_error: Some("UsagePageQuery 실패".into()),
            ..AccountUsage::default()
        };
        partial.apply_mode_quota(ParsedModeQuota::default());

        // 1. Explicit `apply_usage_update` preserves old 5h measurements while clearing old locks.
        reg.apply_usage_update(
            AccountUsageUpdate {
                profile_id: "Profile A".into(),
                usage: partial.clone(),
                health: None,
                started_at_ms: t2,
                query_ok: false,
                mode_quota_ok: true,
            },
            t2,
        );
        let after_update = reg.resolve("Profile A").unwrap().usage.as_ref().unwrap();
        assert_eq!(after_update.five_hour.as_ref().unwrap().percent_used.bps(), 400);
        assert!(after_update.disabled_modes.is_empty(), "cleared mode locks must not be revived");
        assert_eq!(after_update.refill_at_ms, None);
        assert_eq!(after_update.budget_warning, BudgetWarningLevel::Unspecified);
        assert_eq!(after_update.last_error.as_deref(), Some("UsagePageQuery 실패"));

        // 2. Same guarantee via `merge_scan_with_meta`.
        let mut reg_scan = AccountsRegistry {
            accounts: vec![acc],
            ..AccountsRegistry::default()
        };
        let mut scanned_acc = account("Profile A", "알파", AccountMode::Agent, 1, true);
        scanned_acc.usage = Some(partial);
        reg_scan.merge_scan_with_meta(vec![ScannedAccount {
            account: scanned_acc,
            started_at_ms: Some(t2),
            query_ok: false,
            mode_quota_ok: true,
        }]);
        let after_scan = reg_scan.resolve("Profile A").unwrap().usage.as_ref().unwrap();
        assert_eq!(after_scan.five_hour.as_ref().unwrap().percent_used.bps(), 400);
        assert!(after_scan.disabled_modes.is_empty(), "merge_scan_with_meta must not revive cleared locks");
        assert_eq!(after_scan.refill_at_ms, None);
        assert_eq!(after_scan.budget_warning, BudgetWarningLevel::Unspecified);
    }

    #[test]
    fn failed_or_logged_out_new_profile_never_outranks_ready_chat_account() {
        let mut p_bad_default = account("Profile Bad", "미로그인", AccountMode::Agent, 1, true);
        p_bad_default.is_default_profile = true;
        p_bad_default.status = AccountHealth::NeedsLogin;
        p_bad_default.status_reason = "로그인 필요".into();

        let mut p_err = account("Profile Err", "오류", AccountMode::Agent, 2, true);
        p_err.is_default_profile = false;
        p_err.status = AccountHealth::Error;
        p_err.status_reason = "네트워크 오류".into();

        let mut p_good_chat = account("Profile GoodChat", "정상챗", AccountMode::Chat, 3, true);
        p_good_chat.is_default_profile = false;
        p_good_chat.status = AccountHealth::Ready;

        let mut p_good_agent = account("Profile GoodAgent", "정상에이전트", AccountMode::Agent, 4, true);
        p_good_agent.is_default_profile = false;
        p_good_agent.status = AccountHealth::Ready;

        let mut reg = AccountsRegistry::default();
        reg.merge_scan_with_meta(
            vec![p_bad_default, p_err, p_good_chat, p_good_agent]
                .into_iter()
                .map(|account| ScannedAccount {
                    account,
                    started_at_ms: None,
                    query_ok: false,
                    mode_quota_ok: false,
                })
                .collect(),
        );
        let ids: Vec<&str> = reg.accounts.iter().map(|a| a.profile_id.as_str()).collect();
        assert_eq!(
            ids,
            ["Profile GoodAgent", "Profile GoodChat", "Profile Bad", "Profile Err"]
        );
    }
}
