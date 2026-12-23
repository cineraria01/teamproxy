//! Account metadata enrichment shared by every front end (CLI `login`/`import`, GUI import):
//! one rule for when a token is refreshed first and which provider calls fill identity, plan,
//! tier and project. Config writes stay with the caller (see [`EnrichOutcome`]).

use super::agy::{load_agy_code_assist, refresh_agy_access_token, resolve_agy_bin, resolve_agy_oauth_client};
use super::anthropic::fetch_profile;
use super::cursor::{fetch_cursor_me, fetch_cursor_usage};
use super::grok::{fetch_grok_user, refresh_grok_access_token};
use super::{LookupStatusError, RefreshedTokens};
use crate::config::{now_ms, OAuthImportInput, PoolKind, TeamProxyConfig, SETUP_TOKEN_SOURCE};
use crate::lifecycle::token_user_id;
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
/// - Anthropic: an expired token is rejected (refreshing it would log the Claude CLI it came from
///   out); the profile fills identity and, when the login states none, the plan.
/// - Codex: its tokens already name the account; Gateway: nothing to add.
///
/// This is also the one gate for "whose login is this": when the provider does not confirm the
/// account, the result is an error and the caller saves nothing — a login stored without its
/// identity became a duplicate, or replaced another account's token by name. Plan, usage and
/// project lookups that fail only keep what `input` already had. `grok_client_id` is the OAuth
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
            let refreshed = expires_within(input.expires_at, IMPORT_REFRESH_MARGIN_MS, now_ms());
            if refreshed {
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
            let user = fetch_grok_user(
                &input.access_token,
                &cfg.effective_upstream(),
                cfg.grok_client_version.as_deref(),
            )
            .await;
            match user {
                Ok(user) if user.user_id.is_some() => {
                    input.account_uuid = user.user_id;
                    input.email = user.email.or(input.email.take());
                    input.team_id = user.team_id.or(input.team_id.take());
                    input.plan_type = user.tier.or(input.plan_type.take());
                }
                // The refresh above spent the token the Grok CLI still holds, so refusing now
                // would lose the login for good: it is kept under the id the login itself states.
                _ if refreshed && input.account_uuid.is_some() => {}
                other => return Err(identity_unconfirmed(pool, lookup_status(&other))),
            }
        }
        PoolKind::Cursor => {
            if expires_within(input.expires_at, 0, now_ms()) {
                return Err(anyhow!(
                    "Cursor 로그인 토큰이 만료되었습니다. `cursor-agent login` 또는 `teambuild login`으로 다시 로그인하세요."
                ));
            }
            let upstream = cfg.effective_upstream();
            // `GetMe` states a numeric user id, the token's own subject is another value: standing
            // one in for the other made the same user a second account.
            match fetch_cursor_me(&input.access_token, &upstream).await {
                Ok(me) if me.user_id.is_some() => {
                    input.account_uuid = me.user_id;
                    input.email = me.email.or(input.email.take());
                }
                other => return Err(identity_unconfirmed(pool, lookup_status(&other))),
            }
            if let Ok(usage) = fetch_cursor_usage(&input.access_token, &upstream).await {
                input.plan_type = usage.plan_name.or(input.plan_type.take());
            }
        }
        PoolKind::Anthropic => {
            if expires_within(input.expires_at, 0, now_ms()) {
                return Err(anyhow!(
                    "Claude 로그인 토큰이 만료되어 어느 계정인지 확인할 수 없습니다. 저장하지 않았습니다. `claude`를 한 번 실행해 토큰을 갱신한 뒤 다시 가져오거나 `teamclaude login`으로 다시 로그인하세요."
                ));
            }
            let profile = fetch_profile(&input.access_token, cfg.anthropic_profile_url.as_deref()).await;
            // A long-lived `claude setup-token` token (nothing to refresh it with) is valid but may
            // not read its profile: the user says whose it is by naming it on import. Where it may
            // go is `place_oauth_import`'s to decide.
            if profile.error_status == Some(403) && !has_refresh_token(input) {
                let named = input.preferred_name.as_deref().is_some_and(|n| !n.trim().is_empty());
                if !(named && input.source == "import") {
                    return Err(anyhow!(
                        "이 토큰에는 계정 정보를 볼 권한이 없어(HTTP 403) 어느 계정인지 확인할 수 없습니다. 저장하지 않았습니다. `claude setup-token`으로 만든 장기 토큰이면 이름을 정해 `teamclaude import --name <이름> --file <토큰 JSON 파일>`로 넣으세요(앱에서는 이름 칸을 채우고 가져오기)."
                    ));
                }
                input.source = SETUP_TOKEN_SOURCE.to_string();
                return Ok(outcome);
            }
            if profile.account_uuid.as_deref().is_none_or(|u| u.trim().is_empty()) {
                return Err(identity_unconfirmed(pool, profile.error_status));
            }
            input.account_uuid = profile.account_uuid;
            input.email = profile.email.or(input.email.take());
            input.plan_type = input.plan_type.take().or_else(|| {
                let plan = match (profile.has_claude_max, profile.has_claude_pro) {
                    (Some(true), _) => "max",
                    (_, Some(true)) => "pro",
                    _ => return None,
                };
                Some(plan.to_string())
            });
        }
        PoolKind::Codex => {
            let named = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
            let user = token_user_id(pool, input.id_token.as_deref(), &input.access_token);
            if !named(&input.account_uuid) || !(user.is_some() || named(&input.email)) {
                return Err(anyhow!(
                    "Codex 로그인 토큰에 사용자 정보가 없어 어느 계정인지 확인할 수 없습니다. 저장하지 않았습니다. `teamcodex login`으로 다시 로그인하세요."
                ));
            }
        }
        PoolKind::Gateway => {}
    }
    Ok(outcome)
}

fn has_refresh_token(input: &OAuthImportInput) -> bool {
    input.refresh_token.as_deref().is_some_and(|t| !t.trim().is_empty())
}

/// The HTTP status a failed account lookup got (`None`: no answer, or one without a user id).
fn lookup_status<T>(lookup: &Result<T>) -> Option<u16> {
    lookup.as_ref().err()?.downcast_ref::<LookupStatusError>().map(|e| e.status)
}

/// Why a login is not saved: the provider did not say whose it is. Names no account and quotes
/// nothing of the answer.
fn identity_unconfirmed(pool: PoolKind, status: Option<u16>) -> anyhow::Error {
    let title = pool.display_title();
    match status {
        Some(code @ (401 | 403)) => anyhow!(
            "{title} 로그인 토큰이 거부되어(HTTP {code}) 어느 계정인지 확인하지 못했습니다. 저장하지 않았습니다. `{} login`으로 다시 로그인하세요.",
            pool.cli_name()
        ),
        Some(code) => anyhow!(
            "{title} 계정 조회가 실패해(HTTP {code}) 어느 계정인지 확인하지 못했습니다. 저장하지 않았습니다. 잠시 뒤 다시 시도하세요."
        ),
        None => anyhow!(
            "{title} 계정 조회에서 답을 받지 못해 어느 계정인지 확인하지 못했습니다. 저장하지 않았습니다. 잠시 뒤 다시 시도하세요."
        ),
    }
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
    use crate::providers::test_support::{fake_jwt, spawn_mock, MockResponse};
    use serde_json::json;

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

        for pool in [PoolKind::Codex, PoolKind::Gateway] {
            let cfg = TeamProxyConfig::create_default(pool);
            let mut i = input(pool, Some(1));
            let before = format!("{i:?}");
            let out = enrich_oauth_input(pool, &cfg, &mut i, None).await.unwrap();
            assert_eq!(out, EnrichOutcome::default());
            assert_eq!(format!("{i:?}"), before);
        }
    }

    fn config(pool: PoolKind, fields: serde_json::Value) -> TeamProxyConfig {
        let mut all = serde_json::to_value(TeamProxyConfig::create_default(pool)).unwrap();
        for (k, v) in fields.as_object().unwrap() {
            all[k] = v.clone();
        }
        serde_json::from_value(all).unwrap()
    }

    /// A login whose own identity is unknown until the provider is asked.
    fn unidentified(pool: PoolKind, expires_at: Option<i64>) -> OAuthImportInput {
        OAuthImportInput {
            account_uuid: None,
            email: None,
            plan_type: None,
            access_token: "secret-at".into(),
            ..input(pool, expires_at)
        }
    }

    #[tokio::test]
    async fn a_login_whose_identity_lookup_fails_is_refused_with_the_reason() {
        for (status, relogin) in [(401, true), (403, true), (500, false), (429, false)] {
            let mock = spawn_mock(move |_| MockResponse::json(status, r#"{"who":"a@x.com"}"#)).await;
            for pool in [PoolKind::Anthropic, PoolKind::Grok, PoolKind::Cursor] {
                let cfg = config(pool, json!({ "upstream": mock.url(""), "anthropicProfileUrl": mock.url("/profile") }));
                // The token's own subject is not the provider's user id: it never stands in for it.
                let mut i = OAuthImportInput {
                    access_token: fake_jwt(&json!({ "sub": "auth0|user_1" })),
                    account_uuid: (pool != PoolKind::Anthropic).then(|| "auth0|user_1".into()),
                    ..unidentified(pool, None)
                };
                let err = enrich_oauth_input(pool, &cfg, &mut i, None).await.unwrap_err().to_string();
                assert!(err.contains("저장하지 않았습니다"), "{pool:?} {status}: {err}");
                // A long-lived `claude setup-token` token is refused the profile for good: what it
                // lacks is not a new login but a name.
                let long_lived = pool == PoolKind::Anthropic && status == 403 && i.refresh_token.is_none();
                assert_eq!(err.contains("import --name"), long_lived, "{pool:?} {status}: {err}");
                let relogin = relogin && !long_lived;
                assert_eq!(err.contains("로그인하세요"), relogin, "{pool:?} {status}: {err}");
                assert_eq!(err.contains("잠시 뒤"), !relogin && !long_lived, "{pool:?} {status}: {err}");
                assert!(!err.contains("a@x.com") && !err.contains(&i.access_token), "{err}");
            }
        }
    }

    /// Refreshing spends the token the Grok CLI still holds: the new one must not be dropped just
    /// because the lookup right after it failed.
    #[tokio::test]
    async fn a_refreshed_grok_login_is_kept_when_only_the_lookup_fails() {
        let mock = spawn_mock(|req| match req.target.as_str() {
            "/token" => MockResponse::json(200, r#"{"access_token":"at-2","refresh_token":"rt-2","expires_in":3600}"#),
            _ => MockResponse::json(500, "{}"),
        })
        .await;
        let cfg = config(PoolKind::Grok, json!({ "upstream": mock.url(""), "grokTokenUrl": mock.url("/token") }));
        let mut i = input(PoolKind::Grok, Some(1));
        enrich_oauth_input(PoolKind::Grok, &cfg, &mut i, None).await.unwrap();
        assert_eq!((i.access_token.as_str(), i.refresh_token.as_deref()), ("at-2", Some("rt-2")));
        assert_eq!(i.account_uuid.as_deref(), Some("u"));
    }

    #[tokio::test]
    async fn an_unreachable_identity_server_is_a_try_again_later() {
        let url = format!("http://127.0.0.1:{}", teamproxy_testkit::closed_port());
        for pool in [PoolKind::Anthropic, PoolKind::Grok, PoolKind::Cursor] {
            let cfg = config(pool, json!({ "upstream": url, "anthropicProfileUrl": url }));
            let err = enrich_oauth_input(pool, &cfg, &mut unidentified(pool, None), None).await.unwrap_err().to_string();
            assert!(err.contains("잠시 뒤"), "{pool:?}: {err}");
        }
    }

    #[tokio::test]
    async fn an_expired_claude_token_asks_for_a_new_login_without_a_request() {
        let mock = spawn_mock(|_| MockResponse::json(200, "{}")).await;
        let cfg = config(PoolKind::Anthropic, json!({ "anthropicProfileUrl": mock.url("/profile") }));
        let mut i = unidentified(PoolKind::Anthropic, Some(1));
        let err = enrich_oauth_input(PoolKind::Anthropic, &cfg, &mut i, None).await.unwrap_err().to_string();
        assert!(err.contains("만료") && err.contains("다시 로그인"), "{err}");
        assert!(mock.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_claude_profile_fills_identity_and_missing_plan() {
        let mock = spawn_mock(|_| {
            MockResponse::json(200, r#"{"account":{"uuid":"u-1","email":"a@x.com","has_claude_max":true}}"#)
        })
        .await;
        let cfg = config(PoolKind::Anthropic, json!({ "anthropicProfileUrl": mock.url("/profile") }));
        let mut i = unidentified(PoolKind::Anthropic, None);
        enrich_oauth_input(PoolKind::Anthropic, &cfg, &mut i, None).await.unwrap();
        assert_eq!((i.account_uuid.as_deref(), i.email.as_deref()), (Some("u-1"), Some("a@x.com")));
        assert_eq!(i.plan_type.as_deref(), Some("max"));
        // The plan the imported login states wins over the profile's flags.
        let mut i = OAuthImportInput { plan_type: Some("team".into()), ..unidentified(PoolKind::Anthropic, None) };
        enrich_oauth_input(PoolKind::Anthropic, &cfg, &mut i, None).await.unwrap();
        assert_eq!(i.plan_type.as_deref(), Some("team"));
    }

    #[tokio::test]
    async fn a_codex_login_that_names_nobody_is_refused() {
        let cfg = TeamProxyConfig::create_default(PoolKind::Codex);
        let mut i = OAuthImportInput { account_uuid: Some("ws-1".into()), ..unidentified(PoolKind::Codex, None) };
        let err = enrich_oauth_input(PoolKind::Codex, &cfg, &mut i, None).await.unwrap_err().to_string();
        assert!(err.contains("저장하지 않았습니다"), "{err}");
        i.access_token = fake_jwt(&json!({ "https://api.openai.com/auth": { "chatgpt_user_id": "user-a" } }));
        enrich_oauth_input(PoolKind::Codex, &cfg, &mut i, None).await.unwrap();
    }
}
