//! What the app knows about the next 24 hours of each pool, what it tells the user about it, and
//! what is broken with the button that repairs it. The forecast itself is
//! `teamproxy_core::forecast`; the screens are `views/forecast.rs`.

use crate::backend::{self, pool_display_label, PoolOverview};
use crate::state::Message;
use chrono::{Local, TimeZone, Timelike};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use teamproxy_core::config::PoolKind;
use teamproxy_core::forecast::{self, Forecast, ForecastBook, Notice, Outlook, Score, STEP_MS};

/// Kept in the tray, the app still looks at the pools this often: a stop is announced then too.
pub const HIDDEN_REFRESH_MS: i64 = 60_000;

#[derive(Debug, Default)]
pub struct OutlookUi {
    book: ForecastBook,
    /// Where the book is kept; `None` (tests, before start) keeps it in memory only.
    path: Option<PathBuf>,
    saved_at: i64,
    pub forecasts: HashMap<PoolKind, Forecast>,
    /// How past forecasts turned out, over all pools.
    pub score: Score,
    pub before_stop: bool,
    pub on_resume: bool,
    untold: Vec<(String, String)>,
}

impl OutlookUi {
    pub fn start(prefs: &backend::GuiPreferences) -> Self {
        let path = forecast::default_book_path();
        Self {
            book: ForecastBook::load(&path),
            path: Some(path),
            before_stop: prefs.notify_before_stop,
            on_resume: prefs.notify_on_resume,
            ..Self::default()
        }
    }

    /// Takes in a pool's newest answer. A pool that did not answer has no forecast.
    pub fn observe(&mut self, ov: &PoolOverview) {
        let Some(look) = ov.reading.clone() else {
            self.forecasts.remove(&ov.pool);
            return;
        };
        let now = look.at;
        let (forecast, notice) = self.book.observe(ov.pool, look);
        self.forecasts.insert(ov.pool, forecast);
        let wanted = match notice {
            Some(Notice::Resumed) => self.on_resume,
            Some(_) => self.before_stop,
            None => false,
        };
        self.untold.extend(notice.filter(|_| wanted).map(|n| notice_text(ov.pool, n, now)));
    }

    /// The notices not shown yet, as (title, text).
    pub fn take_untold(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.untold)
    }

    /// The book to write now, once per step of history, or right away when something was told (a
    /// restart must not tell it again).
    pub fn due_save(&mut self, now: i64, told: bool) -> Option<(ForecastBook, PathBuf)> {
        let path = self.path.clone().filter(|_| told || now - self.saved_at >= STEP_MS)?;
        self.saved_at = now;
        Some((self.book.clone(), path))
    }
}

/// Writes the book and holds its past forecasts against what happened.
pub async fn save_and_score(book: ForecastBook, path: PathBuf) -> Score {
    let work = move || {
        if let Err(e) = book.save(&path) {
            tracing::warn!("사용 예측 기록을 저장하지 못했습니다: {e}");
        }
        PoolKind::ALL.iter().fold(Score::default(), |sum, &pool| {
            let s = forecast::score(pool, book.history(pool));
            Score {
                checked: sum.checked + s.checked,
                right: sum.right + s.right,
                stops: sum.stops + s.stops,
                stops_seen: sum.stops_seen + s.stops_seen,
            }
        })
    };
    tokio::task::spawn_blocking(work).await.unwrap_or_default()
}

pub async fn show_notices(notices: Vec<(String, String)>) {
    let work = move || {
        for (title, body) in notices {
            // The app shows the same text itself, so a desktop without notifications loses nothing.
            if let Err(e) = teamproxy_platform::show_notification(&title, &body) {
                tracing::warn!("운영체제 알림을 띄우지 못했습니다: {e}");
            }
        }
    };
    let _ = tokio::task::spawn_blocking(work).await;
}

// ── Words ───────────────────────────────────────────────────────────────────

/// 「오후 9시 40분」, with 「내일」 in front once the day changes.
pub fn clock(at: i64, now: i64) -> String {
    let local = |ms| Local.timestamp_millis_opt(ms).single();
    let (Some(t), Some(today)) = (local(at), local(now)) else { return "알 수 없는 때".to_string() };
    let day = if t.date_naive() > today.date_naive() { "내일 " } else { "" };
    let (pm, hour) = t.hour12();
    let half = if pm { "오후" } else { "오전" };
    match t.minute() {
        0 => format!("{day}{half} {hour}시"),
        m => format!("{day}{half} {hour}시 {m}분"),
    }
}

/// [`clock`] of a foreseen moment, which is no more exact than a step of the forecast.
pub fn about(at: i64, now: i64) -> String {
    clock((at + STEP_MS / 2).div_euclid(STEP_MS) * STEP_MS, now)
}

/// The pool's name as the subject of a sentence.
pub fn subject(pool: PoolKind) -> String {
    let name = pool_display_label(pool);
    if pool == PoolKind::Grok { format!("{name}이") } else { format!("{name}가") }
}

pub fn resumes(resumes_at: Option<i64>, now: i64) -> String {
    match resumes_at {
        Some(at) => format!("{}에 다시 풀립니다.", clock(at, now)),
        None => "24시간 안에는 풀리지 않습니다.".to_string(),
    }
}

fn notice_text(pool: PoolKind, notice: Notice, now: i64) -> (String, String) {
    match notice {
        Notice::StopsSoon { at, resumes_at } => (
            format!("{} 곧 멈춥니다", subject(pool)),
            format!("지금 속도면 {}쯤 한도에 닿습니다. {}", about(at, now), resumes(resumes_at, now)),
        ),
        Notice::Stopped { resumes_at } => (format!("{} 멈췄습니다", subject(pool)), resumes(resumes_at, now)),
        Notice::Resumed => (
            format!("{} 다시 풀렸습니다", subject(pool)),
            "지금부터 다시 쓸 수 있습니다.".to_string(),
        ),
    }
}

/// The pool that stops first (or already has), in the order of `pools`.
pub fn first_stop(ui: &OutlookUi) -> Option<(PoolKind, i64, Option<i64>)> {
    PoolKind::ALL
        .iter()
        .filter_map(|pool| ui.forecasts.get(pool)?.stop().map(|(at, end)| (*pool, at, end)))
        .min_by_key(|(_, at, _)| *at)
}

/// The tray's one line.
pub fn tray_line(ui: &OutlookUi, now: i64) -> String {
    match first_stop(ui) {
        Some((pool, at, Some(end))) if at <= now => {
            format!("{} 멈춤 · {}에 풀림", pool_display_label(pool), clock(end, now))
        }
        Some((pool, at, _)) if at <= now => format!("{} 멈춤", pool_display_label(pool)),
        Some((pool, at, _)) => format!("{} · {}쯤 멈출 듯", pool_display_label(pool), about(at, now)),
        // A pool whose accounts are all turned off has no spans and is no pool to speak of.
        None if ui.forecasts.values().all(|f| f.spans.is_empty())
            || ui.forecasts.values().any(|f| f.has(Outlook::Unknown)) =>
        {
            "앞으로 24시간: 보이는 멈춤 없음 · 모르는 풀 있음".to_string()
        }
        None => "앞으로 24시간: 보이는 멈춤 없음".to_string(),
    }
}

// ── What is broken ──────────────────────────────────────────────────────────

/// One thing to repair, in plain words. Never holds a token, a key or anything of a request but
/// the model's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trouble {
    pub title: String,
    pub why: String,
    pub button: &'static str,
    pub fix: Fix,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fix {
    Login(String),
    Remove(usize, String),
    TurnOff(usize, String),
    Recheck,
    /// Requests for the first model go to the second one from now on.
    RenameModel(String, String),
    CopyModel(String),
    /// The accounts live on another computer: only it can sign in again.
    OpenRemote,
}

impl Fix {
    /// The message that does it, once the pool it belongs to is the chosen one.
    pub fn message(self, pool: PoolKind) -> Message {
        match self {
            Self::Login(name) => Message::OpenReauthModal(name),
            Self::Remove(n, name) => Message::RequestRemoveAccount(n, name),
            Self::TurnOff(n, name) => Message::ToggleAccountEnabled(n, name, false),
            Self::Recheck => Message::ReloadPool,
            Self::RenameModel(from, to) => Message::RenameModel { pool, from, to },
            Self::CopyModel(model) => Message::CopyText(model, "모델 이름을".to_string()),
            Self::OpenRemote => Message::SelectNav(crate::state::NavTab::Remote),
        }
    }
}

/// An account that is out for `reason` (a server `errorReason` code). `covered`: another account
/// of the pool still serves.
pub fn account_trouble(
    pool: PoolKind,
    (n, name): (usize, &str),
    reason: &str,
    covered: bool,
    remote: bool,
) -> Trouble {
    let name = name.to_string();
    let title = format!("{} {name}", pool_display_label(pool));
    let (what, button, fix) = match reason.trim() {
        "auth-revoked" => ("로그인이 풀렸습니다.", "다시 로그인", Fix::Login(name)),
        "refresh-failed" => ("로그인을 이어 가지 못했습니다.", "다시 로그인", Fix::Login(name)),
        "usage-auth" => ("로그인을 확인해 주지 않습니다.", "다시 로그인", Fix::Login(name)),
        "subscription-ended" => ("구독이 끝났습니다.", "목록에서 빼기", Fix::Remove(n, name)),
        "subscription-disabled" => ("조직에서 이 구독을 막았습니다.", "이 계정 끄기", Fix::TurnOff(n, name)),
        _ => ("계정에 문제가 생겼습니다.", "다시 확인", Fix::Recheck),
    };
    let (button, fix) = match fix {
        Fix::Login(_) | Fix::Remove(..) if remote => ("원격 설정 열기", Fix::OpenRemote),
        fix => (button, fix),
    };
    let rest = if covered { "다른 계정이 대신 쓰입니다." } else { "대신 쓸 계정이 없습니다." };
    Trouble { title, why: format!("{what} {rest}"), button, fix }
}

fn model_trouble(pool: PoolKind, failure: &Value, now: i64, remote: bool) -> Option<Trouble> {
    let text = |k: &str| failure.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let model = text("model")?.to_string();
    // The server's `count` is left out: after the first refusal it answers most repeats itself.
    let at = text("lastAt")
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| format!("마지막은 {}, ", clock(t.timestamp_millis(), now)))
        .unwrap_or_default();
    let what = format!("{at}「{model}」 모델을 쓸 수 없습니다. 이름이 바뀌었거나 이 구독에 없는 모델입니다.");
    // Codex answers the first request of every account with the refusal itself, fallback or not:
    // there, and on another computer's pool, only the program that asks can take the new name.
    let here = pool != PoolKind::Codex && !remote;
    let (more, button, fix) = match text("suggested") {
        Some(new) if here => (
            format!(" 같은 계열에서 지금 되는 모델은 「{new}」입니다."),
            "새 이름으로 바꾸기",
            Fix::RenameModel(model, new.to_string()),
        ),
        Some(new) => (
            format!(" 쓰는 프로그램에서 지금 되는 「{new}」로 바꿔 주세요."),
            "새 이름 복사",
            Fix::CopyModel(new.to_string()),
        ),
        None => (" 쓰는 프로그램에서 모델을 다시 골라 주세요.".to_string(), "모델 이름 복사", Fix::CopyModel(model)),
    };
    Some(Trouble {
        title: format!("{} 요청 실패", pool_display_label(pool)),
        why: what + &more,
        button,
        fix,
    })
}

/// What a running server's `/teamproxy/status` says is broken.
pub fn troubles_from_status(pool: PoolKind, status: &Value, now: i64, remote: bool) -> Vec<Trouble> {
    let list = |k: &str| status.get(k).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let accounts = list("accounts");
    let covered = accounts.iter().any(|a| a.get("usable").and_then(Value::as_bool) == Some(true));
    let broken = accounts.iter().enumerate().filter_map(|(i, a)| {
        let text = |k: &str| a.get(k).and_then(Value::as_str);
        if a.get("enabled").and_then(Value::as_bool) == Some(false) || text("state") != Some("error") {
            return None;
        }
        let n = a.get("n").and_then(Value::as_u64).map_or(i + 1, |n| n as usize);
        let reason = text("errorReason").unwrap_or_default();
        Some(account_trouble(pool, (n, text("name")?), reason, covered, remote))
    });
    let failures = list("modelFailures").iter().filter_map(|f| model_trouble(pool, f, now, remote));
    broken.chain(failures).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(hour: u32, minute: u32) -> i64 {
        Local.with_ymd_and_hms(2026, 12, 25, hour, minute, 0).unwrap().timestamp_millis()
    }

    #[test]
    fn moments_are_told_in_plain_korean() {
        let now = at(16, 0);
        assert_eq!(clock(at(21, 40), now), "오후 9시 40분");
        assert_eq!(clock(at(23, 0), now), "오후 11시");
        assert_eq!(clock(now + 8 * 3_600_000, now), "내일 오전 12시");
        assert_eq!(about(at(21, 38) + 1, now), "오후 9시 40분", "no more exact than the forecast");
        let soon = notice_text(PoolKind::Codex, Notice::StopsSoon { at: at(16, 25), resumes_at: Some(at(18, 5)) }, now);
        assert_eq!(soon.0, "Codex가 곧 멈춥니다");
        assert_eq!(soon.1, "지금 속도면 오후 4시 25분쯤 한도에 닿습니다. 오후 6시 5분에 다시 풀립니다.");
        assert_eq!(notice_text(PoolKind::Grok, Notice::Resumed, now).0, "Grok이 다시 풀렸습니다");
    }

    #[test]
    fn every_cause_has_plain_words_and_a_button_that_can_work() {
        let of = |reason, remote| account_trouble(PoolKind::Codex, (4, "계정 4"), reason, true, remote);
        let revoked = of("auth-revoked", false);
        assert_eq!(revoked.why, "로그인이 풀렸습니다. 다른 계정이 대신 쓰입니다.");
        assert_eq!((revoked.button, revoked.fix), ("다시 로그인", Fix::Login("계정 4".into())));
        assert_eq!(of("subscription-ended", false).fix, Fix::Remove(4, "계정 4".into()));
        assert_eq!(of("subscription-disabled", true).fix, Fix::TurnOff(4, "계정 4".into()));
        assert_eq!(of("something-new", false).fix, Fix::Recheck);
        for reason in ["auth-revoked", "refresh-failed", "usage-auth", "subscription-ended"] {
            assert_eq!(of(reason, true).fix, Fix::OpenRemote, "{reason}: not from this computer");
            assert!(!of(reason, false).why.contains(reason), "no codes in the words");
        }
    }

    #[test]
    fn a_status_answer_lists_errors_and_renamed_models_only() {
        let now = at(16, 0);
        let last = chrono::DateTime::from_timestamp_millis(at(15, 12)).unwrap().to_rfc3339();
        let status = json!({
            "accounts": [
                { "n": 1, "name": "a", "state": "ready", "usable": true, "enabled": true },
                { "n": 2, "name": "b", "state": "error", "usable": false, "enabled": true, "errorReason": "auth-revoked" },
                { "n": 3, "name": "c", "state": "off", "usable": false, "enabled": false, "errorReason": "auth-revoked" },
                { "n": 4, "name": "d", "state": "limit", "usable": false, "enabled": true },
            ],
            "modelFailures": [
                { "model": "m-1", "count": 2, "lastAt": last, "suggested": "m-2" },
                { "model": "x-1", "count": 1, "lastAt": last, "suggested": null },
            ],
        });
        let found = troubles_from_status(PoolKind::Anthropic, &status, now, false);
        let [login, renamed, gone] = found.as_slice() else { panic!("{found:?}") };
        assert_eq!(login.fix, Fix::Login("b".into()));
        assert_eq!(renamed.title, "Claude 요청 실패");
        assert!(renamed.why.starts_with("마지막은 오후 3시 12분, 「m-1」"), "{}", renamed.why);
        assert_eq!(renamed.fix, Fix::RenameModel("m-1".into(), "m-2".into()));
        assert_eq!(gone.fix, Fix::CopyModel("x-1".into()), "no made-up new name");
        let remote = troubles_from_status(PoolKind::Anthropic, &status, now, true);
        assert_eq!(remote[1].fix, Fix::CopyModel("m-2".into()), "another computer's settings");
        // Codex refuses again whatever the settings say: no button that would only claim to help.
        let codex = troubles_from_status(PoolKind::Codex, &status, now, false);
        assert_eq!((codex[1].button, &codex[1].fix), ("새 이름 복사", &Fix::CopyModel("m-2".into())));
        assert!(troubles_from_status(PoolKind::Codex, &json!({}), now, false).is_empty(), "older server");
    }
}
