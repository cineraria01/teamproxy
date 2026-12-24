//! The 24-hour forecast: what it may claim, what it must leave unknown, and telling once.

use serde_json::{json, Value};
use teamproxy_core::config::PoolKind;
use teamproxy_core::forecast::{
    forecast, score, AccountReading, Forecast, ForecastBook, Notice, Outlook, PoolReading, Standing,
    Window, STEP_MS,
};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
/// Any day will do; nothing here reads the clock.
const T0: i64 = 1_800_000_000_000;

fn window(used: f64, resets_at: i64) -> Option<Window> {
    Some(Window { used, resets_at: Some(resets_at) })
}

fn account(key: &str, standing: Standing, windows: [Option<Window>; 2]) -> AccountReading {
    AccountReading { key: key.to_string(), priority: None, standing, windows }
}

fn look(at: i64, accounts: Vec<AccountReading>) -> PoolReading {
    PoolReading { at, threshold: 0.99, accounts }
}

/// One account whose 5h window fills by `per_hour` from `start`, looked at every 5 minutes until
/// `now`; it starts over at `reset`.
fn climbing(start: f64, per_hour: f64, hours: i64, reset: i64) -> Vec<PoolReading> {
    (0..=hours * 12)
        .map(|i| {
            let used = start + per_hour * i as f64 / 12.0;
            let at = T0 - hours * HOUR + i * STEP_MS;
            look(at, vec![account("a", Standing::Ready, [window(used, reset), window(0.1, T0 + 5 * DAY)])])
        })
        .collect()
}

fn outlooks(f: &Forecast) -> Vec<Outlook> {
    f.spans.iter().map(|s| s.outlook).collect()
}

fn covers_the_day(f: &Forecast) {
    assert_eq!((f.spans[0].from, f.spans.last().unwrap().to), (T0, T0 + DAY));
    assert!(f.spans.windows(2).all(|p| p[0].to == p[1].from && p[0].outlook != p[1].outlook), "{f:?}");
}

#[test]
fn a_steady_climb_stops_when_the_window_fills_and_ends_with_the_reported_reset() {
    // 20% an hour, 60% used now: full in about 1h57m; the window starts over in 2h30m.
    let reset = T0 + 150 * 60_000 + 1_234;
    let f = forecast(PoolKind::Codex, &climbing(0.2, 0.2, 2, reset));
    covers_the_day(&f);
    let (at, end) = f.stop().expect("a stop is foreseen");
    assert!((at - (T0 + 117 * 60_000)).abs() <= STEP_MS, "{}", (at - T0) / 60_000);
    assert_eq!(end, Some(reset), "exactly the provider's reset, not a rounded step");
    assert!(!f.learning);
}

#[test]
fn an_unused_pool_lasts_the_day_and_a_second_account_takes_over() {
    let idle = forecast(PoolKind::Codex, &climbing(0.3, 0.0, 3, T0 + HOUR));
    assert_eq!(outlooks(&idle), [Outlook::Available]);

    let mut history = climbing(0.2, 0.2, 2, T0 + 150 * 60_000);
    for l in &mut history {
        l.accounts.push(account("b", Standing::Ready, [
            Some(Window { used: 0.0, resets_at: None }),
            window(0.0, T0 + 6 * DAY),
        ]));
    }
    let f = forecast(PoolKind::Codex, &history);
    assert!(!f.has(Outlook::Stopped), "the fresh account carries the pool over the reset: {f:?}");
}

#[test]
fn too_little_or_old_data_is_unknown_never_plenty() {
    let half_an_hour = &climbing(0.2, 0.2, 1, T0 + 2 * HOUR)[6..];
    let f = forecast(PoolKind::Codex, half_an_hour);
    assert_eq!((outlooks(&f), f.learning), (vec![Outlook::Unknown], true));
    assert_eq!(forecast(PoolKind::Codex, &[]).now(), Outlook::Unknown);
    assert_eq!(forecast(PoolKind::Codex, &[look(T0, vec![])]).now(), Outlook::Unknown);

    // The measured account fills up; whether the one with the old reading can take over is unknown.
    let mut history = climbing(0.2, 0.2, 2, T0 + 150 * 60_000);
    for l in &mut history {
        l.accounts.push(account("old", Standing::Unmeasured, [window(0.1, T0 + HOUR), None]));
    }
    let f = forecast(PoolKind::Codex, &history);
    assert!(f.has(Outlook::Unknown) && !f.has(Outlook::Stopped), "{f:?}");

    // Looks a day apart say nothing about the pace between them.
    let far = [climbing(0.2, 0.2, 1, T0)[0].clone(), climbing(0.3, 0.0, 0, T0 + HOUR)[0].clone()];
    let far = [PoolReading { at: T0 - DAY, ..far[0].clone() }, far[1].clone()];
    assert!(forecast(PoolKind::Codex, &far).learning);
}

#[test]
fn a_stopped_pool_stays_stopped_until_its_first_reset_even_without_a_pace() {
    let full = |k: &str, reset| account(k, Standing::Full, [None, window(1.0, reset)]);
    let f = forecast(PoolKind::Anthropic, &[look(T0, vec![full("a", T0 + 9 * HOUR), full("b", T0 + 4 * HOUR)])]);
    assert_eq!(outlooks(&f), [Outlook::Stopped, Outlook::Unknown]);
    assert_eq!(f.stop(), Some((T0, Some(T0 + 4 * HOUR))));

    // Signed out, or a credit that is used up: nothing says when it ends.
    let out = forecast(PoolKind::Codex, &[look(T0, vec![account("a", Standing::Error, [None, None])])]);
    assert_eq!(out.stop(), Some((T0, None)));
}

#[test]
fn a_busy_hour_makes_the_day_tight_where_the_usual_pace_lasts() {
    // Six busy hours yesterday, then five calm ones: the calm pace lasts, the busy one does not.
    let mut history = Vec::new();
    let mut weekly = 0.30;
    for i in 0..=(11 * 12) {
        weekly += if i <= 6 * 12 { 0.06 / 12.0 } else { 0.001 / 12.0 };
        let at = T0 - 11 * HOUR + i * STEP_MS;
        history.push(look(at, vec![account("a", Standing::Ready, [None, window(weekly, T0 + 3 * DAY)])]));
    }
    let f = forecast(PoolKind::Anthropic, &history);
    covers_the_day(&f);
    assert_eq!(outlooks(&f), [Outlook::Available, Outlook::Tight], "{f:?}");
}

#[test]
fn status_json_is_read_without_guessing() {
    let gauge = |pct: i64, at: &str| json!({ "pct": pct, "resetsAt": at });
    let day = "2027-01-20T00:00:00.000Z";
    let read = |pool, account: Value| {
        PoolReading::from_status(pool, &json!({ "accounts": [account] }), 0.99, T0).accounts.remove(0)
    };
    let of = |pool, account| read(pool, account).standing;
    let claude = json!({ "id": "acc_1", "name": "x@example.com", "state": "ready", "usable": true,
        "stale": false, "priority": 2, "fiveHourWindow": false, "session": gauge(7, day), "weekly": gauge(32, day) });
    let a = read(PoolKind::Anthropic, claude.clone());
    assert_eq!((a.key.as_str(), a.priority, a.standing), ("acc_1", Some(2), Standing::Ready));
    assert!(a.windows[0].is_none(), "a login without a 5h window has none here either");
    assert_eq!(a.windows[1].unwrap().used, 0.32);

    let with = |changes: Value| {
        let mut a = claude.clone();
        a.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
        a
    };
    assert_eq!(of(PoolKind::Anthropic, with(json!({ "stale": true }))), Standing::Unmeasured);
    assert_eq!(of(PoolKind::Anthropic, with(json!({ "weekly": null }))), Standing::Unmeasured);
    assert_eq!(of(PoolKind::Anthropic, with(json!({ "usable": false, "state": "cool" }))), Standing::Held);
    // A used-up account is not measured again until its reset: its old reading still counts.
    let used_up = json!({ "usable": false, "state": "limit", "stale": true, "weekly": gauge(99, day) });
    assert_eq!(of(PoolKind::Anthropic, with(used_up)), Standing::Full);
    assert_eq!(of(PoolKind::Anthropic, with(json!({ "usable": false, "state": "error" }))), Standing::Error);
    assert_eq!(of(PoolKind::Anthropic, with(json!({ "usable": false, "state": "off" }))), Standing::Off);
    // Grok names no reset, a gateway key without a limit names no end.
    let grok = json!({ "id": "g", "state": "ready", "usable": true, "session": { "pct": 40, "resetsAt": null } });
    assert_eq!(of(PoolKind::Grok, grok), Standing::Unmeasured);
    let key = |credit: Value| json!({ "id": "k", "state": "ready", "usable": true, "gatewayCredit": credit });
    assert_eq!(of(PoolKind::Gateway, key(json!({ "limit": null, "usage": 3.0 }))), Standing::Unmeasured);
    let limited = read(PoolKind::Gateway, key(json!({ "limit": 10.0, "limitRemaining": 4.0 })));
    assert_eq!((limited.standing, limited.windows[0].unwrap().used), (Standing::Ready, 0.6));

    // Without an id the name — maybe an e-mail address — is never kept.
    let nameless = read(PoolKind::Anthropic, with(json!({ "id": "" })));
    assert!(!nameless.key.contains("example") && nameless.key.len() == 16, "{}", nameless.key);
    let own = json!({ "accounts": [], "switchThreshold": 0.9 });
    assert_eq!(PoolReading::from_status(PoolKind::Codex, &own, 0.99, T0).threshold, 0.9);
}

/// The history goes through the book the way the app feeds it; answers what was told and when.
fn told(book: &mut ForecastBook, looks: impl IntoIterator<Item = PoolReading>) -> Vec<(i64, Notice)> {
    looks
        .into_iter()
        .filter_map(|l| {
            let at = l.at;
            book.observe(PoolKind::Codex, l).1.map(|n| (at, n))
        })
        .collect()
}

#[test]
fn a_stop_and_its_end_are_told_once_each_even_across_a_restart() {
    let reset = T0 + 3 * HOUR;
    let mut looks = Vec::new();
    // Every two minutes: climbs 25% an hour from 50%, full after two hours, back at the reset.
    for i in -60..150 {
        let at = T0 + i * 120_000;
        let used = 0.25 + 0.25 * (at - (T0 - 2 * HOUR)) as f64 / HOUR as f64;
        let (standing, w) = match at {
            _ if at >= reset => (Standing::Ready, Window { used: 0.0, resets_at: None }),
            _ if used >= 0.99 => (Standing::Full, Window { used: 0.99, resets_at: Some(reset) }),
            _ => (Standing::Ready, Window { used, resets_at: Some(reset) }),
        };
        looks.push(look(at, vec![account("a", standing, [Some(w), window(0.1, T0 + 5 * DAY)])]));
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("book.json");
    let mut book = ForecastBook::default();
    let mut all = Vec::new();
    for part in looks.chunks(37) {
        all.extend(told(&mut book, part.iter().cloned()));
        book.save(&path).unwrap();
        book = ForecastBook::load(&path);
    }
    let [(warned, Notice::StopsSoon { at, resumes_at }), (back, Notice::Resumed)] = all[..] else {
        panic!("one warning and one all-clear: {all:?}");
    };
    assert!(at - warned <= 30 * 60_000 && at - warned >= 20 * 60_000, "{} min", (at - warned) / 60_000);
    assert_eq!((resumes_at, back), (Some(reset), reset));
}

#[test]
fn a_warning_that_wavers_is_not_repeated_and_old_news_is_not_told() {
    let reset = T0 + 2 * HOUR;
    let mut book = ForecastBook::default();
    let first = told(&mut book, climbing(0.45, 0.2, 2, reset));
    assert!(first.is_empty(), "42 minutes of room left: {first:?}");
    // The pace drops and picks up again: the forecast stop moves out of the half hour and back in.
    let wavering = [0.90, 0.93, 0.931, 0.931, 0.931, 0.95, 0.96, 0.965, 0.97, 0.975, 0.98];
    let more = wavering.iter().enumerate().map(|(i, used)| {
        look(T0 + (i as i64 + 1) * STEP_MS, vec![account("a", Standing::Ready, [window(*used, reset), None])])
    });
    let warned = told(&mut book, more);
    assert_eq!(warned.len(), 1, "{warned:?}");

    // Stopped when last seen, usable again days later: no "it is back" for that.
    let full = look(T0 + HOUR, vec![account("a", Standing::Full, [window(0.99, reset), None])]);
    assert!(told(&mut book, [full]).is_empty(), "the warning already said it");
    let later = look(T0 + 2 * DAY, vec![account("a", Standing::Ready, [window(0.1, T0 + 2 * DAY + HOUR), None])]);
    assert!(told(&mut book, [later]).is_empty());
}

#[test]
fn the_book_stays_small_and_survives_a_broken_file() {
    let mut book = ForecastBook::default();
    // Ten days of looks every ten minutes, never changing.
    for i in 0..1_440 {
        let at = T0 + i * 600_000;
        book.observe(PoolKind::Codex, look(at, vec![account("a", Standing::Ready, [None, window(0.1, T0 + 90 * DAY)])]));
    }
    let kept = book.history(PoolKind::Codex);
    assert!(kept.len() <= 7 * 24 + 2, "{} looks", kept.len());
    assert!(kept.last().unwrap().at - kept[0].at <= 7 * DAY);
    assert!(kept.windows(2).all(|p| p[1].at - p[0].at <= HOUR), "no hole that would read as unwatched");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("book.json");
    std::fs::write(&path, "{not json").unwrap();
    assert!(ForecastBook::load(&path).history(PoolKind::Codex).is_empty());
    book.save(&path).unwrap();
    assert_eq!(ForecastBook::load(&path).history(PoolKind::Codex).len(), book.history(PoolKind::Codex).len());
}

/// `TEAMPROXY_FORECAST_BOOK=<file>` prints how right the forecasts of a kept book were.
#[test]
fn a_kept_book_is_scored_when_asked() {
    let Some(path) = std::env::var_os("TEAMPROXY_FORECAST_BOOK") else { return };
    let book = ForecastBook::load(std::path::Path::new(&path));
    for pool in PoolKind::ALL {
        let history = book.history(pool);
        println!("{}: {} looks, {:?}", pool.pool_key(), history.len(), score(pool, history));
        // The same looks once more, the way they came in: what would have been told.
        let mut again = ForecastBook::default();
        let told: Vec<Notice> = history.iter().filter_map(|l| again.observe(pool, l.clone()).1).collect();
        let count = |of: fn(&Notice) -> bool| told.iter().filter(|n| of(n)).count();
        println!(
            "{}: warned {}, stopped without a warning {}, back {}",
            pool.pool_key(),
            count(|n| matches!(n, Notice::StopsSoon { .. })),
            count(|n| matches!(n, Notice::Stopped { .. })),
            count(|n| matches!(n, Notice::Resumed)),
        );
    }
}

#[test]
fn past_forecasts_are_scored_against_what_happened() {
    // Two days of the same rhythm: 30% an hour until full, then waiting for the 5h reset.
    let mut looks = Vec::new();
    let (mut used, mut reset) = (0.0, T0 + 5 * HOUR);
    for i in 0..(48 * 12) {
        let at = T0 + i * STEP_MS;
        if at >= reset {
            (used, reset) = (0.0, reset + 5 * HOUR);
        }
        let full = used >= 0.99;
        looks.push(look(at, vec![account(
            "a",
            if full { Standing::Full } else { Standing::Ready },
            [window(used, reset), window(0.1, T0 + 9 * DAY)],
        )]));
        used += if full { 0.0 } else { 0.3 / 12.0 };
    }
    let s = score(PoolKind::Codex, &looks);
    assert!(s.checked > 500 && s.stops > 100, "{s:?}");
    assert!(s.right * 100 >= s.checked * 90, "a steady rhythm is foreseen: {s:?}");
    assert!(s.stops_seen * 100 >= s.stops * 85, "{s:?}");
    assert_eq!(score(PoolKind::Codex, &looks[..6]).checked, 0, "half an hour proves nothing");
}
