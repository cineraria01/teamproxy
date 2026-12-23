//! Auto-selection after a post-send quota error without a reset time (#98): the account moves
//! behind healthy ones and only comes back on a later measured recovery of the same signal, a
//! successful turn on it, or an explicit user toggle/priority change. Also the 2.0.40
//! compatibility rows for the two optional `AccountUsage` fields.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use teamproxy_testkit::within;

use super::accounts::{
    default_accounts_path, hash_email, mask_email, AccountHealth, AccountMode, AccountModelSummary,
    AccountUsageUpdate, AccountsRegistry, GeminiWebAccount,
};
use super::ego::fake::Fake;
use super::protocol::Effort;
use super::relay::{self, RelayThreadState};
use super::usage::{
    format_usage_summary_ko, AccountUsage, BudgetWarningLevel, DisabledModeInfo, ParsedUsagePage,
    QuotaScope, UnresolvedLimitSignal, UsagePct, UsageWindow,
};
use super::web::{GeminiWeb, ThreadKind, TurnRequest};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

fn account(
    id: &str,
    name: &str,
    email: &str,
    mode: AccountMode,
    priority: usize,
) -> GeminiWebAccount {
    GeminiWebAccount {
        profile_id: id.to_string(),
        profile_name: name.to_string(),
        is_default_profile: id == "Profile A",
        masked_email: mask_email(email),
        email_sha256: hash_email(email),
        mode,
        enabled: true,
        priority,
        status: AccountHealth::Ready,
        status_reason: String::new(),
        last_checked_ms: 1_700_000_000_000,
        models: Vec::new(),
        usage: None,
    }
}

fn seed(dir: &Path) -> PathBuf {
    let path = default_accounts_path(dir);
    let reg = AccountsRegistry {
        version: 1,
        accounts: vec![
            account(
                "Profile A",
                "알파",
                "alpha.one@example.com",
                AccountMode::Agent,
                1,
            ),
            account(
                "Profile B",
                "베타",
                "beta.two@example.com",
                AccountMode::Chat,
                2,
            ),
            account(
                "Profile C",
                "감마",
                "gamma.three@example.com",
                AccountMode::Chat,
                3,
            ),
        ],
    };
    AccountsRegistry::write(&path, &reg).unwrap();
    path
}

fn read(path: &Path) -> AccountsRegistry {
    AccountsRegistry::read(path).unwrap().unwrap()
}

fn order(path: &Path, now_ms: i64) -> Vec<String> {
    read(path)
        .auto_select_order_at(now_ms)
        .iter()
        .map(|a| a.profile_id.clone())
        .collect()
}

/// `(profile_id, priority, enabled)` for every registered account — the fields this design must
/// never write.
fn identity(path: &Path) -> Vec<(String, usize, bool)> {
    let mut out: Vec<_> = read(path)
        .accounts
        .iter()
        .map(|a| (a.profile_id.clone(), a.priority, a.enabled))
        .collect();
    out.sort();
    out
}

fn disk_usage(path: &Path, id: &str) -> Value {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    v["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["profileId"] == id)
        .map(|a| a["usage"].clone())
        .unwrap_or(Value::Null)
}

fn mark_at(path: &Path, id: &str) -> Option<i64> {
    disk_usage(path, id)["unresolvedLimitAtMs"].as_i64()
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

fn web(fake: &Fake, path: &Path) -> GeminiWeb {
    GeminiWeb::with_transport(fake.transport.clone()).with_accounts_path(path.to_path_buf())
}

/// One auto-selected turn under `scenario`; returns the answering profile or the error kind.
async fn auto_turn(scenario: &str, path: &Path) -> Result<String, String> {
    let fake = Fake::new(scenario);
    within(scenario, web(&fake, path).ask(None, "질문", Effort::Auto))
        .await
        .map(|a| a.account.unwrap().profile_id)
        .map_err(|e| e.kind().to_string())
}

fn window(pct_bps: u32, reset_at_ms: i64) -> UsageWindow {
    UsageWindow {
        percent_used: UsagePct::from_bps(pct_bps),
        remaining_credits: Some(100),
        reset_at_ms: Some(reset_at_ms),
    }
}

/// Persist one measured `UsagePageQuery` + `VxUbXb` reading taken at `fetched_at_ms` the same
/// way `accounts usage` / 「사용량 새로고침」 do.
fn measure(path: &Path, id: &str, page: ParsedUsagePage, fetched_at_ms: i64) {
    let mut usage = AccountUsage::default();
    usage.apply_query_ok(page, fetched_at_ms);
    AccountsRegistry::update_usages_at(
        path,
        &[AccountUsageUpdate {
            profile_id: id.to_string(),
            usage,
            health: None,
            started_at_ms: fetched_at_ms,
            query_ok: true,
            mode_quota_ok: true,
        }],
    )
    .unwrap();
}

fn page(daily: u64, five: UsageWindow, weekly: UsageWindow) -> ParsedUsagePage {
    ParsedUsagePage {
        five_hour: Some(five),
        weekly: Some(weekly),
        daily_remaining: Some(daily),
        subscription_tier: Some("GOOGLE_AI_ULTRA".into()),
    }
}

/// A time strictly after the account's mark that is also not in the future.
fn after_mark(path: &Path, id: &str, step: i64) -> i64 {
    let at = mark_at(path, id).unwrap_or_else(crate::config::now_ms);
    crate::config::now_ms().max(at + step)
}

fn block_pre_send(path: &Path, id: &str) {
    let now = crate::config::now_ms();
    measure(
        path,
        id,
        page(
            5,
            window(10_000, now + 2 * HOUR_MS),
            window(1_000, now + 3 * DAY_MS),
        ),
        now,
    );
}

#[tokio::test]
async fn post_send_quota_without_reset_moves_account_behind_healthy_ones() {
    for scenario in [
        "multiPostSendQuota1037NoExhaustion",
        "multiPostSendQuotaDailyZero",
        "multiPostSendFail429",
        "multiPostSend429WithNormalUsage",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = seed(dir.path());
        let before = identity(&path);
        assert!(auto_turn(scenario, &path).await.is_err(), "{scenario}");

        let reg = read(&path);
        let a = reg.resolve("Profile A").unwrap();
        let u = a.usage.as_ref().expect("usage carries the mark");
        assert_eq!(
            u.quota_limited_until_ms, None,
            "{scenario}: no pre-send hard block"
        );
        assert!(
            mark_at(&path, "Profile A").is_some(),
            "{scenario}: mark persisted"
        );
        let now = crate::config::now_ms();
        assert_eq!(
            order(&path, now),
            ids(&["Profile B", "Profile C", "Profile A"]),
            "{scenario}"
        );
        assert_eq!(
            identity(&path),
            before,
            "{scenario}: priority/enabled/accounts untouched"
        );
    }
}

fn model(id: &str, category: &str) -> AccountModelSummary {
    AccountModelSummary {
        id: id.to_string(),
        title: id.to_string(),
        english_title: None,
        mode_category: Some(category.to_string()),
    }
}

#[tokio::test]
async fn a_locked_mode_behind_a_quota_error_blocks_only_that_mode() {
    for (scenario, kind) in [
        ("multiPostSendQuota1037ProLocked", "quota_exhausted"),
        ("multiPostSendQuota1037ProLockedAgentHost", "quota_exhausted"),
        ("multiPostSend429ProLocked", "rate_limited"),
        ("multiPostSend429ProLockedAgentHost", "rate_limited"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = seed(dir.path());
        let mut reg = read(&path);
        reg.accounts[0].models = vec![
            model("m-agent", "MODE_CATEGORY_PRO"),
            model("m-shared", "MODE_CATEGORY_FAST"),
        ];
        AccountsRegistry::write(&path, &reg).unwrap();

        let limited = Fake::new(scenario);
        let err = within(
            "pro turn hits the limit",
            web(&limited, &path).ask(Some("m-agent"), "질문", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), kind);
        let shown = &read(&path).accounts[0].status_reason;
        assert!(shown.contains("한도 도달 · "), "{scenario}: the refill time is shown: {shown}");
        let usage = read(&path).accounts[0].usage.clone().unwrap();
        assert_eq!(usage.quota_limited_until_ms, None, "no account-wide block from one mode's lock");
        assert_eq!(mark_at(&path, "Profile A"), None, "the mode check alone holds that mode back");

        // The other mode and the web default still go to the same account.
        for other in [Some("m-shared"), None] {
            let ok = Fake::new("multiOk");
            let answer = within("other mode", web(&ok, &path).ask(other, "질문", Effort::Auto))
                .await
                .unwrap();
            assert_eq!(answer.account.unwrap().profile_id, "Profile A", "{other:?}");
            // That turn read normal usage: put the lock back for the next check.
            let mut reg = read(&path);
            reg.accounts[0].usage = Some(usage.clone());
            AccountsRegistry::write(&path, &reg).unwrap();
        }

        // The locked mode itself is refused before anything is sent.
        let locked = Fake::new("multiOk");
        let err = within(
            "locked mode",
            web(&locked, &path).ask_with_account(Some("Profile A"), Some("m-agent"), "질문", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "agent_quota_exhausted");
        assert!(locked.records().is_empty(), "nothing sent");
    }
}

/// The registry may not know the asked model (its list was never read, or the model is newer than
/// the last scan): the pre-send check cannot hold that mode back, so the account moves back.
#[tokio::test]
async fn a_locked_mode_the_registry_cannot_tell_moves_the_account_back() {
    for (scenario, kind, known) in [
        ("multiPostSendQuota1037ProLocked", "quota_exhausted", Vec::new()),
        (
            "multiPostSendQuota1037ProLocked",
            "quota_exhausted",
            vec![model("m-shared", "MODE_CATEGORY_FAST")],
        ),
        ("multiPostSend429ProLocked", "rate_limited", Vec::new()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = seed(dir.path());
        let mut reg = read(&path);
        reg.accounts[0].models = known.clone();
        AccountsRegistry::write(&path, &reg).unwrap();

        let limited = Fake::new(scenario);
        let err = within(
            "pro turn hits the limit",
            web(&limited, &path).ask(Some("m-agent"), "질문", Effort::Auto),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), kind);

        for turn in ["second", "third"] {
            let ok = Fake::new("multiOkProOnBoth");
            let answer = within(turn, web(&ok, &path).ask(Some("m-agent"), "질문", Effort::Auto))
                .await
                .unwrap();
            assert_eq!(answer.account.unwrap().profile_id, "Profile B", "{turn} question, {known:?}");
        }
        assert_eq!(
            read(&path).accounts[0].usage.as_ref().unwrap().unresolved_limit_signal,
            Some(UnresolvedLimitSignal::Mode("MODE_CATEGORY_PRO".into()))
        );
        // Back in its slot once the reported refill time has passed.
        let now = crate::config::now_ms();
        assert_eq!(order(&path, now), ids(&["Profile B", "Profile C", "Profile A"]));
        assert_eq!(order(&path, now + 25 * HOUR_MS), ids(&["Profile A", "Profile B", "Profile C"]));
    }
}

#[tokio::test]
async fn a_locked_mode_that_does_not_cover_the_failed_request_only_moves_the_account_back() {
    // The web default hit a limit while only one mode is reported locked: Ultra for the agent
    // (3 hours), or Pro for the plain chat only (a day).
    for (scenario, kind, refilled_after) in [
        ("multiPostSendQuota1173", "agent_quota_exhausted", 4 * HOUR_MS),
        ("multiPostSendQuota1037ProLockedChatHost", "quota_exhausted", 25 * HOUR_MS),
        ("multiPostSend429ProLocked", "rate_limited", 25 * HOUR_MS),
        ("multiPostSend429ProLockedChatHost", "rate_limited", 25 * HOUR_MS),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = seed(dir.path());
        assert_eq!(auto_turn(scenario, &path).await.unwrap_err(), kind);
        let usage = read(&path).accounts[0].usage.clone().unwrap();
        assert_eq!(usage.quota_limited_until_ms, None, "{scenario}");
        let now = crate::config::now_ms();
        assert_eq!(usage.active_pre_send_limit(AccountMode::Agent, None, Effort::Auto, now), None);
        assert_eq!(order(&path, now), ids(&["Profile B", "Profile C", "Profile A"]), "{scenario}");
        // Once the reported refill time has passed it is back in its slot without a new reading.
        assert_eq!(
            order(&path, now + refilled_after),
            ids(&["Profile A", "Profile B", "Profile C"]),
            "{scenario}"
        );
    }
}

/// A 429 with the whole account used up is held back by that reading alone, without a mark that
/// would outlive the reset.
#[tokio::test]
async fn a_429_on_a_used_up_account_leaves_no_mark() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    assert_eq!(auto_turn("multiPostSend429Exhausted", &path).await.unwrap_err(), "rate_limited");
    let usage = read(&path).accounts[0].usage.clone().unwrap();
    assert_eq!((mark_at(&path, "Profile A"), usage.quota_limited_until_ms), (None, None));
    assert_eq!(auto_turn("multiOk", &path).await.unwrap(), "Profile B");
}

/// 2.0.45 wrote one locked mode's refill time as a block of the whole account. Such a record is
/// judged again when the registry is read; a block of the whole account stays.
#[tokio::test]
async fn an_old_whole_account_block_from_one_locked_mode_is_read_as_that_mode() {
    let now = crate::config::now_ms();
    let (mode_refill, other) = (now + 20 * HOUR_MS, now + 5 * HOUR_MS);
    let locked = |refill_at_ms: Option<i64>, top: Option<i64>, until: i64| AccountUsage {
        disabled_modes: vec![DisabledModeInfo {
            mode_category: "MODE_CATEGORY_PRO".into(),
            disabled_thinking_levels: Vec::new(),
            hosts: vec!["agent".into(), "chat".into()],
            refill_at_ms,
        }],
        refill_at_ms: top,
        fetched_at_ms: now - HOUR_MS,
        quota_limited_until_ms: Some(until),
        quota_limited_scope: Some(QuotaScope::Query),
        quota_recorded_at_ms: Some(now - HOUR_MS),
        ..AccountUsage::default()
    };
    let used_up = AccountUsage {
        five_hour: Some(window(10_000, mode_refill)),
        ..locked(Some(mode_refill), None, mode_refill)
    };
    let spent = AccountUsage {
        budget_warning: BudgetWarningLevel::Exhausted,
        ..locked(None, Some(mode_refill), mode_refill)
    };
    for (case, usage, whole_account) in [
        ("the mode's own refill", locked(Some(mode_refill), None, mode_refill), false),
        ("the shared refill", locked(None, Some(mode_refill), mode_refill), false),
        ("the shared refill beside the mode's own", locked(Some(other), Some(mode_refill), mode_refill), false),
        ("another time", locked(Some(mode_refill), None, other), true),
        ("a used-up window", used_up, true),
        ("a spent budget", spent, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = seed(dir.path());
        let mut reg = read(&path);
        reg.accounts[0].models = vec![
            model("m-agent", "MODE_CATEGORY_PRO"),
            model("m-shared", "MODE_CATEGORY_FAST"),
        ];
        reg.accounts[0].usage = Some(usage);
        AccountsRegistry::write(&path, &reg).unwrap();

        let shown = format_usage_summary_ko(read(&path).accounts[0].usage.as_ref().unwrap(), now);
        assert_eq!(shown.contains("한도 도달 · "), whole_account, "{case}: {shown}");
        let ok = Fake::new("multiOk");
        let other_mode = within(case, web(&ok, &path).ask(Some("m-shared"), "질문", Effort::Auto))
            .await
            .unwrap();
        let want = if whole_account { "Profile B" } else { "Profile A" };
        assert_eq!(other_mode.account.unwrap().profile_id, want, "{case}");
    }

    // The locked mode itself stays held back, and a reading that failed in part (the lock is
    // gone, the windows were not read) does not bring the old block back.
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let mut reg = read(&path);
    reg.accounts[0].models = vec![model("m-agent", "MODE_CATEGORY_PRO")];
    reg.accounts[0].usage = Some(locked(Some(mode_refill), None, mode_refill));
    AccountsRegistry::write(&path, &reg).unwrap();
    let held = Fake::new("multiOk");
    let err = within(
        "locked mode",
        web(&held, &path).ask_with_account(Some("Profile A"), Some("m-agent"), "질문", Effort::Auto),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind(), "agent_quota_exhausted");
    let partly = Fake::new("multiUsageSigMissing");
    within("partial refresh", web(&partly, &path).refresh_usage(Some("Profile A"), false))
        .await
        .unwrap();
    assert_eq!(disk_usage(&path, "Profile A")["quotaLimitedUntilMs"], Value::Null);
    assert_eq!(auto_turn("multiOk", &path).await.unwrap(), "Profile A");
}

#[tokio::test]
async fn two_turns_after_timeless_quota_error_second_turn_uses_profile_b() {
    for scenario in ["multiPostSendQuota1037NoExhaustion", "multiPostSendFail429"] {
        let dir = tempfile::tempdir().unwrap();
        let path = seed(dir.path());
        let fake = Fake::new(scenario);
        let w = web(&fake, &path);
        let first = within(scenario, w.ask(None, "첫 질문", Effort::Auto)).await;
        assert!(first.is_err(), "{scenario}");
        let second = within(scenario, w.ask(None, "둘째 질문", Effort::Auto))
            .await
            .unwrap();
        assert_eq!(
            second.account.unwrap().profile_id,
            "Profile B",
            "{scenario}"
        );
        let subs: Vec<String> = fake
            .records()
            .iter()
            .filter(|r| {
                r["input"]["path"]
                    .as_str()
                    .is_some_and(|p| p.ends_with("/executeSubscription"))
            })
            .map(|r| r["input"]["profileId"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(subs, ids(&["Profile A", "Profile B"]), "{scenario}");
    }
}

#[tokio::test]
async fn daily_zero_mark_returns_only_after_a_later_daily_reading_above_zero() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let before = identity(&path);
    assert!(auto_turn("multiPostSendQuotaDailyZero", &path)
        .await
        .is_err());
    assert_eq!(
        disk_usage(&path, "Profile A")["unresolvedLimitSignal"],
        "daily_zero",
        "signal comes from the same run's usage"
    );

    // A later reading that still shows zero keeps it behind.
    let t1 = after_mark(&path, "Profile A", 1);
    let far = t1 + 2 * DAY_MS;
    measure(
        &path,
        "Profile A",
        page(0, window(500, far), window(1_000, far)),
        t1,
    );
    assert_eq!(
        order(&path, t1),
        ids(&["Profile B", "Profile C", "Profile A"])
    );

    // A later reading above zero returns it to its priority slot.
    let t2 = after_mark(&path, "Profile A", 2).max(t1 + 1);
    measure(
        &path,
        "Profile A",
        page(4, window(500, far), window(1_000, far)),
        t2,
    );
    assert_eq!(
        order(&path, t2),
        ids(&["Profile A", "Profile B", "Profile C"])
    );
    assert_eq!(identity(&path), before);

    // The same happens through a real 「사용량 새로고침」 run (fake EGO reports 10 left).
    let dir2 = tempfile::tempdir().unwrap();
    let path2 = seed(dir2.path());
    assert!(auto_turn("multiPostSendQuotaDailyZero", &path2)
        .await
        .is_err());
    let fake_zero = Fake::new("multiPostSendQuotaDailyZero");
    within(
        "refresh zero",
        web(&fake_zero, &path2).refresh_usage(Some("Profile A"), false),
    )
    .await
    .unwrap();
    let now = crate::config::now_ms();
    assert_eq!(
        order(&path2, now),
        ids(&["Profile B", "Profile C", "Profile A"])
    );
    let fake_ok = Fake::new("multiOk");
    within(
        "refresh ok",
        web(&fake_ok, &path2).refresh_usage(Some("Profile A"), false),
    )
    .await
    .unwrap();
    let now = crate::config::now_ms();
    assert_eq!(
        order(&path2, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );
    assert_eq!(
        mark_at(&path2, "Profile A"),
        None,
        "recovered mark is dropped from the file"
    );
}

#[tokio::test]
async fn stale_or_unrelated_past_reset_never_returns_marked_account() {
    // ① Daily-zero mark: a later reading still at zero whose other windows carry past reset
    //    times never returns the account (the daily signal has no reset of its own).
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    assert!(auto_turn("multiPostSendQuotaDailyZero", &path)
        .await
        .is_err());
    let at = mark_at(&path, "Profile A").expect("marked");
    let t1 = after_mark(&path, "Profile A", 1);
    measure(
        &path,
        "Profile A",
        page(
            0,
            window(3_000, at - HOUR_MS),
            window(2_000, at - 2 * HOUR_MS),
        ),
        t1,
    );
    for now in [t1, t1 + HOUR_MS, t1 + 3 * DAY_MS] {
        assert_eq!(
            order(&path, now),
            ids(&["Profile B", "Profile C", "Profile A"]),
            "now={now}"
        );
    }

    // ② 429 right after yesterday's reading whose exhausted window reset time is already past:
    //    the stale timestamp must not bring the just-limited account straight back.
    let dir2 = tempfile::tempdir().unwrap();
    let path2 = seed(dir2.path());
    let now = crate::config::now_ms();
    let yesterday = now - DAY_MS;
    measure(
        &path2,
        "Profile A",
        page(
            0,
            window(10_000, yesterday + HOUR_MS),
            window(4_000, yesterday + 2 * HOUR_MS),
        ),
        yesterday,
    );
    let before = identity(&path2);
    assert_eq!(
        auto_turn("multiPostSendFail429", &path2).await,
        Err("rate_limited".into())
    );
    let now = crate::config::now_ms();
    for at in [now, now + HOUR_MS, now + 3 * DAY_MS] {
        assert_eq!(
            order(&path2, at),
            ids(&["Profile B", "Profile C", "Profile A"]),
            "now={at}"
        );
    }
    assert_eq!(identity(&path2), before);
}

#[tokio::test]
async fn unknown_signal_mark_returns_after_successful_last_resort_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let before = identity(&path);
    assert_eq!(
        auto_turn("multiPostSendFail429", &path).await,
        Err("rate_limited".into())
    );
    assert_eq!(
        disk_usage(&path, "Profile A")["unresolvedLimitSignal"],
        "unknown"
    );

    // A healthy-looking reading is no evidence for an unknown cause.
    let fake_ok = Fake::new("multiOk");
    within(
        "refresh ok",
        web(&fake_ok, &path).refresh_usage(Some("Profile A"), false),
    )
    .await
    .unwrap();
    let now = crate::config::now_ms();
    assert_eq!(
        order(&path, now),
        ids(&["Profile B", "Profile C", "Profile A"])
    );

    // Every other account is blocked, so A is tried last and succeeds → back in front.
    block_pre_send(&path, "Profile B");
    block_pre_send(&path, "Profile C");
    assert_eq!(auto_turn("multiOk", &path).await, Ok("Profile A".into()));
    let now = crate::config::now_ms();
    assert_eq!(
        order(&path, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );
    assert_eq!(mark_at(&path, "Profile A"), None);

    // A turn on the explicitly chosen account also counts as a successful turn.
    assert_eq!(
        auto_turn("multiPostSendFail429", &path).await,
        Err("rate_limited".into())
    );
    assert!(mark_at(&path, "Profile A").is_some());
    let fake_explicit = Fake::new("multiOk");
    let ans = within(
        "explicit A",
        web(&fake_explicit, &path).ask_with_account(Some("Profile A"), None, "직접", Effort::Auto),
    )
    .await
    .unwrap();
    assert_eq!(ans.account.unwrap().profile_id, "Profile A");
    assert_eq!(mark_at(&path, "Profile A"), None);
    assert_eq!(identity(&path), before);
}

#[tokio::test]
async fn user_toggle_or_priority_change_clears_mark() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    assert!(auto_turn("multiPostSendFail429", &path).await.is_err());
    let now = crate::config::now_ms();
    assert_eq!(
        order(&path, now),
        ids(&["Profile B", "Profile C", "Profile A"])
    );

    AccountsRegistry::set_enabled_at(&path, "Profile A", false).unwrap();
    AccountsRegistry::set_enabled_at(&path, "Profile A", true).unwrap();
    assert_eq!(
        order(&path, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );

    assert!(auto_turn("multiPostSendFail429", &path).await.is_err());
    // Touching another account leaves A's mark alone.
    AccountsRegistry::set_enabled_at(&path, "Profile B", false).unwrap();
    AccountsRegistry::set_enabled_at(&path, "Profile B", true).unwrap();
    let now = crate::config::now_ms();
    assert_eq!(
        order(&path, now),
        ids(&["Profile B", "Profile C", "Profile A"])
    );

    AccountsRegistry::set_priority_at(&path, "Profile A", 2).unwrap();
    assert_eq!(
        order(&path, now),
        ids(&["Profile B", "Profile A", "Profile C"])
    );
    assert_eq!(mark_at(&path, "Profile A"), None);
}

fn pin_thread_to_a(relay_dir: &Path, key: &str) {
    let state_dir = relay::relay_state_dir(relay_dir);
    relay::save_session_thread_with(
        &state_dir,
        key,
        Some(RelayThreadState {
            account_profile_id: Some("Profile A".into()),
            account_email_sha256: Some(hash_email("alpha.one@example.com")),
            conversation_id: "c_pinned_a".into(),
            parent_request_id: "r_pinned_a".into(),
            parent_response_id: "rc_pinned_a".into(),
            updated_at_ms: crate::config::now_ms(),
        }),
        crate::config::now_ms(),
    )
    .unwrap();
}

async fn pinned_turn(path: &Path, relay_dir: &Path, key: &str) -> super::web::TurnAnswer {
    let fake = Fake::new("multiOk");
    let w = web(&fake, path).with_relay_config_dir(relay_dir.to_path_buf());
    within(
        "pinned turn",
        w.ask_turn_detailed(&TurnRequest {
            account: None,
            model: None,
            prompt: "이어서",
            effort: Effort::Auto,
            conversation_key: Some(key),
            images: &[],
        }),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn pinned_thread_on_marked_account_starts_new_thread_on_next_healthy_account() {
    let dir = tempfile::tempdir().unwrap();
    let relay_dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    assert!(auto_turn("multiPostSendFail429", &path).await.is_err());

    pin_thread_to_a(relay_dir.path(), "conv-marked");
    let ans = pinned_turn(&path, relay_dir.path(), "conv-marked").await;
    assert_eq!(ans.account.as_ref().unwrap().profile_id, "Profile B");
    assert_eq!(ans.thread, ThreadKind::New);
    let reason = ans.thread_reason.as_deref().unwrap_or("");
    assert!(
        reason.contains("이전 계정") && reason.contains("다음 계정의 새 대화로 시작"),
        "{reason}"
    );

    // With no healthy account left, the pinned (marked) account keeps its own thread.
    AccountsRegistry::set_enabled_at(&path, "Profile B", false).unwrap();
    AccountsRegistry::set_enabled_at(&path, "Profile C", false).unwrap();
    pin_thread_to_a(relay_dir.path(), "conv-marked");
    let ans = pinned_turn(&path, relay_dir.path(), "conv-marked").await;
    assert_eq!(ans.account.as_ref().unwrap().profile_id, "Profile A");
    assert_eq!(ans.thread, ThreadKind::Continued);
    assert_eq!(
        mark_at(&path, "Profile A"),
        None,
        "successful turn on A clears its mark"
    );
}

#[tokio::test]
async fn daily_zero_reading_without_failure_does_not_mark() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let fake = Fake::new("multiPostSendQuotaDailyZero");
    within(
        "refresh zero",
        web(&fake, &path).refresh_usage(Some("Profile A"), false),
    )
    .await
    .unwrap();
    let reg = read(&path);
    let u = reg.resolve("Profile A").unwrap().usage.clone().unwrap();
    assert_eq!(u.daily_remaining, Some(0));
    assert_eq!(mark_at(&path, "Profile A"), None);
    let now = crate::config::now_ms();
    assert_eq!(
        order(&path, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );

    // A post-send non-quota failure with a zero daily reading does not mark either.
    let fake_500 = Fake::new("multiPostSendFail500");
    let err = within("500", web(&fake_500, &path).ask(None, "질문", Effort::Auto))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), "upstream");
    assert_eq!(mark_at(&path, "Profile A"), None);
    assert_eq!(
        order(&path, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );
}

#[tokio::test]
async fn scan_merge_keeps_mark_until_the_measured_signal_recovers() {
    // Unknown cause: a scan reading is no evidence, the mark survives the merge.
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    assert!(auto_turn("multiPostSendFail429", &path).await.is_err());
    let fake = Fake::new("multiOk");
    within("scan", web(&fake, &path).scan_accounts(false))
        .await
        .unwrap();
    let now = crate::config::now_ms();
    assert!(mark_at(&path, "Profile A").is_some());
    assert_eq!(
        order(&path, now),
        ids(&["Profile B", "Profile C", "Profile A"])
    );

    // Daily-zero cause: the scan's later reading (10 left) is the recovery evidence.
    let dir2 = tempfile::tempdir().unwrap();
    let path2 = seed(dir2.path());
    assert!(auto_turn("multiPostSendQuotaDailyZero", &path2)
        .await
        .is_err());
    let fake2 = Fake::new("multiOk");
    within("scan2", web(&fake2, &path2).scan_accounts(false))
        .await
        .unwrap();
    let now = crate::config::now_ms();
    assert_eq!(mark_at(&path2, "Profile A"), None);
    assert_eq!(
        order(&path2, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );
}

// ── 2.0.40 compatibility (design 2-6) ───────────────────────────────────────────────────────

/// Field-for-field copy of the 2.0.40 `AccountUsage` (no `deny_unknown_fields`, no `extra`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyAccountUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    five_hour: Option<UsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    weekly: Option<UsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daily_remaining: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subscription_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    disabled_modes: Vec<DisabledModeInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refill_at_ms: Option<i64>,
    #[serde(default)]
    budget_warning: BudgetWarningLevel,
    #[serde(default)]
    fetched_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota_limited_until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota_limited_scope: Option<QuotaScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota_recorded_at_ms: Option<i64>,
}

/// Rewrite every account's `usage` the way 2.0.40 does (read into its struct, serialize back).
fn legacy_rewrite(path: &Path) {
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for acc in v["accounts"].as_array_mut().unwrap() {
        if acc["usage"].is_object() {
            let legacy: LegacyAccountUsage = serde_json::from_value(acc["usage"].clone()).unwrap();
            acc["usage"] = serde_json::to_value(legacy).unwrap();
        }
    }
    std::fs::write(path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
}

#[tokio::test]
async fn compat_new_fields_are_ignored_by_a_2_0_40_reader() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    assert!(auto_turn("multiPostSendQuotaDailyZero", &path)
        .await
        .is_err());
    let usage = disk_usage(&path, "Profile A");
    assert!(usage["unresolvedLimitAtMs"].is_i64(), "{usage}");
    assert!(usage["unresolvedLimitSignal"].is_string(), "{usage}");
    let legacy: LegacyAccountUsage = serde_json::from_value(usage.clone()).unwrap();
    assert_eq!(legacy.daily_remaining, Some(0));
    assert_eq!(legacy.quota_limited_until_ms, None);
}

#[tokio::test]
async fn compat_2_0_40_rewrite_drops_only_the_mark_and_restores_priority_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    assert!(auto_turn("multiPostSendFail429", &path).await.is_err());
    let before = identity(&path);
    let before_reg = read(&path);
    let now = crate::config::now_ms();
    assert_eq!(
        order(&path, now),
        ids(&["Profile B", "Profile C", "Profile A"])
    );

    legacy_rewrite(&path);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("unresolvedLimit"), "{text}");
    assert_eq!(identity(&path), before);
    let after_reg = read(&path);
    for (b, a) in before_reg.accounts.iter().zip(after_reg.accounts.iter()) {
        assert_eq!(
            (
                &b.profile_id,
                b.priority,
                b.enabled,
                b.status,
                &b.status_reason
            ),
            (
                &a.profile_id,
                a.priority,
                a.enabled,
                a.status,
                &a.status_reason
            )
        );
    }
    assert_eq!(
        order(&path, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );

    // The next failure marks it again.
    assert!(auto_turn("multiPostSendFail429", &path).await.is_err());
    assert!(mark_at(&path, "Profile A").is_some());
}

#[test]
fn compat_legacy_rate_limited_account_without_mark_keeps_priority_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let mut reg = read(&path);
    let a = reg
        .accounts
        .iter_mut()
        .find(|a| a.profile_id == "Profile A")
        .unwrap();
    a.status = AccountHealth::RateLimited;
    a.status_reason = "요청 한도(429)".into();
    let mut usage = AccountUsage::default();
    let now = crate::config::now_ms();
    usage.apply_query_ok(
        page(0, window(500, now + HOUR_MS), window(800, now + DAY_MS)),
        now,
    );
    a.usage = Some(usage);
    AccountsRegistry::write(&path, &reg).unwrap();
    assert_eq!(
        order(&path, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );
}

#[tokio::test]
async fn compat_each_machine_keeps_its_own_accounts_file() {
    let here = tempfile::tempdir().unwrap();
    let there = tempfile::tempdir().unwrap();
    let path_here = seed(here.path());
    let path_there = seed(there.path());
    assert_ne!(path_here, path_there);
    let there_bytes = std::fs::read(&path_there).unwrap();
    assert!(auto_turn("multiPostSendFail429", &path_here).await.is_err());
    assert!(mark_at(&path_here, "Profile A").is_some());
    assert_eq!(std::fs::read(&path_there).unwrap(), there_bytes);
    let now = crate::config::now_ms();
    assert_eq!(
        order(&path_there, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );
}

// ── audit atq9pwf 중간 3: signal choice and recovery boundaries (pure, time injected) ─────

const AT: i64 = 1_800_000_000_000;

fn locked_mode(cat: &str, host: &str) -> DisabledModeInfo {
    DisabledModeInfo {
        mode_category: cat.to_string(),
        disabled_thinking_levels: Vec::new(),
        hosts: vec![host.to_string()],
        refill_at_ms: None,
    }
}

/// A same-run reading: windows at the given use, `daily` left, the given locked modes.
fn reading(five_bps: u32, weekly_bps: u32, daily: u64, modes: Vec<DisabledModeInfo>) -> AccountUsage {
    AccountUsage {
        five_hour: Some(window(five_bps, AT - HOUR_MS)),
        weekly: Some(window(weekly_bps, AT - DAY_MS)),
        daily_remaining: Some(daily),
        disabled_modes: modes,
        fetched_at_ms: AT,
        ..AccountUsage::default()
    }
}

#[test]
fn same_run_signal_picks_window_mode_or_unknown_when_query_failed() {
    use UnresolvedLimitSignal as S;
    let pick = |u: &AccountUsage, q: bool, m: bool, mode: AccountMode| {
        UnresolvedLimitSignal::from_same_run(u, q, m, mode)
    };
    let five = reading(10_000, 4_000, 0, Vec::new());
    assert_eq!(pick(&five, true, true, AccountMode::Agent), S::FiveHour);
    let weekly = reading(3_000, 10_000, 5, Vec::new());
    assert_eq!(pick(&weekly, true, true, AccountMode::Chat), S::Weekly);
    let mode = reading(3_000, 4_000, 5, vec![locked_mode("MODE_CATEGORY_PRO", "agent")]);
    assert_eq!(
        pick(&mode, true, true, AccountMode::Agent),
        S::Mode("MODE_CATEGORY_PRO".into())
    );
    // A lock on the other host is not this account's cause.
    assert_eq!(pick(&mode, true, true, AccountMode::Chat), S::Unknown);
    // `VxUbXb` failed: its (older) locks are ignored.
    assert_eq!(pick(&mode, true, false, AccountMode::Agent), S::Unknown);
    // `UsagePageQuery` failed: the older windows and daily zero carried over are ignored.
    assert_eq!(pick(&five, false, true, AccountMode::Agent), S::Unknown);
    let daily_only = reading(3_000, 4_000, 0, Vec::new());
    assert_eq!(pick(&daily_only, false, true, AccountMode::Agent), S::Unknown);
    assert_eq!(pick(&daily_only, true, true, AccountMode::Agent), S::DailyZero);
}

#[test]
fn each_signal_recovers_only_on_a_reading_strictly_after_the_mark_and_not_in_the_future() {
    use UnresolvedLimitSignal as S;
    let cat = "MODE_CATEGORY_PRO";
    // (signal, a reading still showing that cause, a reading showing it recovered)
    let cases = [
        (
            S::DailyZero,
            reading(3_000, 4_000, 0, Vec::new()),
            reading(3_000, 4_000, 4, Vec::new()),
        ),
        (
            S::FiveHour,
            reading(10_000, 4_000, 4, Vec::new()),
            reading(2_000, 4_000, 4, Vec::new()),
        ),
        (
            S::Weekly,
            reading(3_000, 10_000, 4, Vec::new()),
            reading(3_000, 5_000, 4, Vec::new()),
        ),
        (
            S::Mode(cat.into()),
            reading(3_000, 4_000, 4, vec![locked_mode(cat, "agent")]),
            reading(3_000, 4_000, 4, vec![locked_mode("MODE_CATEGORY_FAST", "agent")]),
        ),
    ];
    let now = AT + 10;
    for (signal, stuck, recovered) in cases {
        let marked = |base: &AccountUsage, fetched_at: i64| {
            let mut u = base.clone();
            u.fetched_at_ms = fetched_at;
            u.mark_unresolved_limit(signal.clone(), AT);
            u
        };
        // Same-run reading (== at), an older one (at-1) and a future one never recover it.
        for fetched_at in [AT, AT - 1, now + 1] {
            let u = marked(&recovered, fetched_at);
            assert!(u.has_unresolved_limit(now), "{signal:?} fetched_at={fetched_at}");
            let mut settled = u.clone();
            settled.settle_unresolved_limit(now);
            assert_eq!(settled.unresolved_limit_at_ms, Some(AT), "{signal:?} {fetched_at}");
        }
        // A later reading that still shows the cause keeps it.
        assert!(marked(&stuck, AT + 1).has_unresolved_limit(now), "{signal:?} stuck");
        // A later reading showing that same signal recovered returns it.
        let mut back = marked(&recovered, AT + 1);
        assert!(!back.has_unresolved_limit(now), "{signal:?} recovered");
        back.settle_unresolved_limit(now);
        assert_eq!(back.unresolved_limit_at_ms, None, "{signal:?}");
        assert_eq!(back.unresolved_limit_signal, None, "{signal:?}");
    }
    // An unknown cause never recovers by measurement, however healthy the reading.
    let mut healthy = reading(0, 0, 9, Vec::new());
    healthy.fetched_at_ms = AT + 1;
    healthy.mark_unresolved_limit(S::Unknown, AT);
    assert!(healthy.has_unresolved_limit(now));
}

#[tokio::test]
async fn post_send_429_with_same_run_daily_zero_records_daily_zero_and_ignores_older_readings() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    assert_eq!(
        auto_turn("multiPostSend429DailyZero", &path).await,
        Err("rate_limited".into())
    );
    assert_eq!(
        disk_usage(&path, "Profile A")["unresolvedLimitSignal"],
        "daily_zero"
    );
    let at = mark_at(&path, "Profile A").expect("marked");
    let far = at + 2 * DAY_MS;
    // A reading taken before the mark (daily > 0) is no evidence of recovery.
    measure(&path, "Profile A", page(6, window(500, far), window(1_000, far)), at - 1);
    let now = after_mark(&path, "Profile A", 1);
    assert_eq!(
        order(&path, now),
        ids(&["Profile B", "Profile C", "Profile A"])
    );
    // The same value read after the mark is.
    measure(&path, "Profile A", page(6, window(500, far), window(1_000, far)), now);
    assert_eq!(
        order(&path, now),
        ids(&["Profile A", "Profile B", "Profile C"])
    );
}

// ── audit atq9pwf 낮음 17: a turn-start snapshot must not revive a cleared mark ──────────────

#[test]
fn turn_start_snapshot_never_revives_a_mark_the_user_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let mut reg = read(&path);
    let mut snapshot = reading(3_000, 4_000, 5, Vec::new());
    snapshot.mark_unresolved_limit(UnresolvedLimitSignal::Unknown, AT);
    reg.accounts[0].usage = Some(snapshot.clone());
    // The turn started with `snapshot`; meanwhile the user toggled the account off and on.
    reg.set_enabled("Profile A", false).unwrap();
    reg.set_enabled("Profile A", true).unwrap();
    // The turn then ends with a non-quota error; its same-run reading is merged with the
    // turn-start snapshot exactly as `finalize_post_send_error` does.
    let mut fresh = reading(3_000, 4_000, 5, Vec::new());
    fresh.fetched_at_ms = AT + 5;
    fresh.merge_from_previous_parts(&snapshot, true, true);
    reg.apply_usage_update(
        AccountUsageUpdate {
            profile_id: "Profile A".into(),
            usage: fresh,
            health: None,
            started_at_ms: AT + 5,
            query_ok: true,
            mode_quota_ok: true,
        },
        AT + 5,
    );
    let a = reg.resolve("Profile A").unwrap();
    assert_eq!(a.usage.as_ref().unwrap().unresolved_limit_at_ms, None);
    let order: Vec<&str> = reg
        .auto_select_order_at(AT + 6)
        .iter()
        .map(|a| a.profile_id.as_str())
        .collect();
    assert_eq!(order, ["Profile A", "Profile B", "Profile C"]);

    // A mark still on disk is kept through the same kind of update.
    let mut reg2 = read(&path);
    reg2.accounts[0].usage = Some(snapshot.clone());
    let mut fresh2 = reading(3_000, 4_000, 5, Vec::new());
    fresh2.fetched_at_ms = AT + 5;
    reg2.apply_usage_update(
        AccountUsageUpdate {
            profile_id: "Profile A".into(),
            usage: fresh2,
            health: None,
            started_at_ms: AT + 5,
            query_ok: true,
            mode_quota_ok: true,
        },
        AT + 5,
    );
    assert_eq!(
        reg2.resolve("Profile A").unwrap().usage.as_ref().unwrap().unresolved_limit_at_ms,
        Some(AT)
    );
}

// ── audit atq9pwf 중간 2: the mark stays visible after a refresh marks the account Ready ────

#[tokio::test]
async fn unresolved_mark_stays_visible_after_refresh_marks_account_ready() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    assert_eq!(
        auto_turn("multiPostSendFail429", &path).await,
        Err("rate_limited".into())
    );
    let fake = Fake::new("multiOk");
    within("refresh", web(&fake, &path).refresh_usage(Some("Profile A"), false))
        .await
        .unwrap();
    let reg = read(&path);
    let a = reg.resolve("Profile A").unwrap();
    assert_eq!(a.status, AccountHealth::Ready, "refresh still reports a healthy reading");
    let now = crate::config::now_ms();
    let summary = format_usage_summary_ko(a.usage.as_ref().unwrap(), now);
    for want in ["자동 선택에서 뒤로 밀림", "원인 미확인", "끄고 켜면 풀림"] {
        assert!(summary.contains(want), "{want}: {summary}");
    }
    let views = serde_json::to_value(reg.public_views()).unwrap();
    let note = views[0]["auto_select_note"].as_str().unwrap_or("");
    assert!(note.contains("자동 선택에서 뒤로 밀림"), "{views}");
    assert!(views[1].get("auto_select_note").is_none(), "{views}");

    AccountsRegistry::set_enabled_at(&path, "Profile A", false).unwrap();
    AccountsRegistry::set_enabled_at(&path, "Profile A", true).unwrap();
    let reg = read(&path);
    let summary = format_usage_summary_ko(reg.resolve("Profile A").unwrap().usage.as_ref().unwrap(), now);
    assert!(!summary.contains("자동 선택에서 뒤로 밀림"), "{summary}");
    let views = serde_json::to_value(reg.public_views()).unwrap();
    assert!(views[0].get("auto_select_note").is_none(), "{views}");
}
