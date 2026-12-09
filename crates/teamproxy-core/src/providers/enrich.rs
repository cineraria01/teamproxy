//! Account metadata enrichment shared by every front end (CLI `login`/`import`, GUI import):
//! one rule for when a token is refreshed first and which provider calls fill identity, plan,
//! tier and project. Config writes stay with the caller (see [`EnrichOutcome`]).

use super::agy::{load_agy_code_assist, refresh_agy_access_token, resolve_agy_bin, resolve_agy_oauth_client};
use super::cursor::{fetch_cursor_me, fetch_cursor_usage};
use super::grok::{fetch_grok_user, refresh_grok_access_token};
use super::RefreshedTokens;
use crate::config::{now_ms, OAuthImportInput, PoolKind, TeamProxyConfig};
use anyhow::{anyhow, Result};

/// How close to expiry a token may be before login/import refreshes it first.
pub const IMPORT_REFRESH_MARGIN_MS: i64 = 5 * 60 * 1000;

/// What enrichment learned that the caller should persist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnrichOutcome {
    /// Antigravity OAuth client `(client_id, client_secret)` resolved to refresh the token.
    /// The caller caches it in the (0600) config; a failed cache write is not an error.
    pub agy_oauth_client: Option<(String, String)>,
}

/// Whether `expires_at` (epoch ms) falls within `margin_ms` of `now`.
pub fn expires_within(expires_at: Option<i64>, margin_ms: i64, now: i64) -> bool {
    expires_at.is_some_and(|t| t <= now + margin_ms)
}

/// Fill the account metadata the server needs (identity, plan, tier, project) for an OAuth
/// login or import of `pool`, the same way for every front end:
/// - Agy / Grok: refresh first only when the token expires within
///   [`IMPORT_REFRESH_MARGIN_MS`] (Agy resolves its OAuth client only then), then read
///   Code Assist (Agy) or the xAI user (Grok).
/// - Cursor: an expired token is rejected (nothing to refresh it with); `GetMe` and usage fill
///   identity and plan.
/// - Anthropic / Codex / Gateway: nothing to add.
///
/// Metadata lookups that fail keep what `input` already had. `grok_client_id` is the OAuth
/// client the imported Grok tokens were issued to (falls back to the config's).
pub async fn enrich_oauth_input(
    pool: PoolKind,
    cfg: &TeamProxyConfig,
    input: &mut OAuthImportInput,
    grok_client_id: Option<&str>,
) -> Result<EnrichOutcome> {
    let mut outcome = EnrichOutcome::default();
    match pool {
        PoolKind::Agy => {
            if expires_within(input.expires_at, IMPORT_REFRESH_MARGIN_MS, now_ms()) {
                let refresh = input.refresh_token.clone().ok_or_else(|| {
                    anyhow!("Antigravity 토큰이 만료되었고 갱신 토큰이 없습니다. 다시 로그인하세요.")
                })?;
                let bin = resolve_agy_bin();
                let resolved =
                    resolve_agy_oauth_client(cfg, None, bin.is_file().then_some(bin.as_path()), None)
                        .await?;
                let fresh = refresh_agy_access_token(
                    &refresh,
                    Some(&resolved.client_id),
                    Some(&resolved.client_secret),
                    cfg.agy_token_url.as_deref(),
                )
                .await
                .map_err(|e| anyhow!("Antigravity 토큰 갱신 실패: {e}"))?;
                apply_refreshed(input, fresh);
                outcome.agy_oauth_client = Some((resolved.client_id, resolved.client_secret));
            }
            if let Ok(ca) =
                load_agy_code_assist(&input.access_token, &cfg.effective_upstream(), None).await
            {
                input.plan_type = ca.tier_id.clone().or(input.plan_type.take());
                input.tier_id = ca.tier_id.or(input.tier_id.take());
                input.project_id = ca.project_id.or(input.project_id.take());
            }
        }
        PoolKind::Grok => {
            if expires_within(input.expires_at, IMPORT_REFRESH_MARGIN_MS, now_ms()) {
                let refresh = input.refresh_token.clone().ok_or_else(|| {
                    anyhow!("Grok 토큰이 만료되었고 갱신 토큰이 없습니다. 다시 로그인하세요.")
                })?;
                let client_id = grok_client_id.or(cfg.grok_oauth_client_id.as_deref());
                let fresh =
                    refresh_grok_access_token(&refresh, client_id, cfg.grok_token_url.as_deref())
                        .await
                        .map_err(|e| anyhow!("Grok 토큰 갱신 실패: {e}"))?;
                apply_refreshed(input, fresh);
            }
            if let Ok(user) = fetch_grok_user(
                &input.access_token,
                &cfg.effective_upstream(),
                cfg.grok_client_version.as_deref(),
            )
            .await
            {
                input.account_uuid = user.user_id.or(input.account_uuid.take());
                input.email = user.email.or(input.email.take());
                input.team_id = user.team_id.or(input.team_id.take());
                input.plan_type = user.tier.or(input.plan_type.take());
            }
        }
        PoolKind::Cursor => {
            if expires_within(input.expires_at, 0, now_ms()) {
                return Err(anyhow!(
                    "Cursor 로그인 토큰이 만료되었습니다. `cursor-agent login` 또는 `teambuild login`으로 다시 로그인하세요."
                ));
            }
            let upstream = cfg.effective_upstream();
            if let Ok(me) = fetch_cursor_me(&input.access_token, &upstream).await {
                input.account_uuid = me.user_id.or(input.account_uuid.take());
                input.email = me.email.or(input.email.take());
            }
            if let Ok(usage) = fetch_cursor_usage(&input.access_token, &upstream).await {
                input.plan_type = usage.plan_name.or(input.plan_type.take());
            }
        }
        PoolKind::Anthropic | PoolKind::Codex | PoolKind::Gateway => {}
    }
    Ok(outcome)
}

/// Fold a refresh result into the import input (a refresh that rotates nothing keeps the old values).
pub fn apply_refreshed(input: &mut OAuthImportInput, fresh: RefreshedTokens) {
    input.access_token = fresh.access_token;
    if let Some(rt) = fresh.refresh_token.filter(|s| !s.is_empty()) {
        input.refresh_token = Some(rt);
    }
    if fresh.id_token.is_some() {
        input.id_token = fresh.id_token;
    }
    if fresh.expires_at.is_some() {
        input.expires_at = fresh.expires_at;
    }
    if fresh.email.is_some() {
        input.email = fresh.email;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(provider: PoolKind, expires_at: Option<i64>) -> OAuthImportInput {
        OAuthImportInput {
            preferred_name: None,
            provider,
            source: "import".into(),
            account_uuid: Some("u".into()),
            account_id: None,
            email: Some("a@x.com".into()),
            team_id: None,
            plan_type: Some("pro".into()),
            tier_id: None,
            project_id: None,
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            id_token: None,
            expires_at,
        }
    }

    #[test]
    fn expiry_margin_rule() {
        let now = 1_000_000;
        assert!(expires_within(Some(now + 60_000), IMPORT_REFRESH_MARGIN_MS, now));
        assert!(!expires_within(Some(now + IMPORT_REFRESH_MARGIN_MS + 1), IMPORT_REFRESH_MARGIN_MS, now));
        assert!(expires_within(Some(now), 0, now));
        assert!(!expires_within(None, IMPORT_REFRESH_MARGIN_MS, now));
    }

    #[test]
    fn refresh_keeps_values_it_does_not_rotate() {
        let mut i = input(PoolKind::Grok, Some(1));
        apply_refreshed(
            &mut i,
            RefreshedTokens {
                access_token: "at2".into(),
                refresh_token: None,
                id_token: None,
                account_id: None,
                email: None,
                plan_type: None,
                expires_at: Some(99),
            },
        );
        assert_eq!(i.access_token, "at2");
        assert_eq!(i.refresh_token.as_deref(), Some("rt"));
        assert_eq!(i.email.as_deref(), Some("a@x.com"));
        assert_eq!(i.expires_at, Some(99));
    }

    #[tokio::test]
    async fn expired_cursor_token_is_rejected_without_network_and_noop_pools_stay_untouched() {
        let cfg = TeamProxyConfig::create_default(PoolKind::Cursor);
        let mut i = input(PoolKind::Cursor, Some(1));
        let err = enrich_oauth_input(PoolKind::Cursor, &cfg, &mut i, None).await.unwrap_err();
        assert!(err.to_string().contains("만료"), "{err}");

        for pool in [PoolKind::Anthropic, PoolKind::Codex, PoolKind::Gateway] {
            let cfg = TeamProxyConfig::create_default(pool);
            let mut i = input(pool, Some(1));
            let before = format!("{i:?}");
            let out = enrich_oauth_input(pool, &cfg, &mut i, None).await.unwrap();
            assert_eq!(out, EnrichOutcome::default());
            assert_eq!(format!("{i:?}"), before);
        }
    }
}
