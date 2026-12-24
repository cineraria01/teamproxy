//! What each pool can do over the next 24 hours, from two things only: how fast its accounts were
//! really used lately, and the reset times the provider reported. Nothing here chooses an account —
//! the order below only imitates the account manager's.
//!
//! [`PoolReading`] is one look at a pool (`/teamproxy/status`), [`ForecastBook`] keeps the looks of
//! the last week (account ids and percentages only: no name, e-mail, token or request), and
//! [`forecast`] plays them forward twice — at the usual pace and at the pace of a busy hour. Where
//! both keep an account free the pool is available, where only the usual one does it is tight, and
//! where a missing or old reading decides, the answer is "unknown", never "plenty".

use crate::account_manager::{CODEX_SESSION_WINDOW_MINUTES, CODEX_WEEKLY_WINDOW_MINUTES};
use crate::config::PoolKind;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
/// Resolution of the forecast and of the kept history.
pub const STEP_MS: i64 = 5 * MINUTE;
pub const HORIZON_MS: i64 = 24 * HOUR;
/// "Lately": one 5h window of the providers. Two looks further apart than this say nothing about
/// what happened between them.
const PACE_SPAN_MS: i64 = CODEX_SESSION_WINDOW_MINUTES * MINUTE;
const WEEK_MS: i64 = CODEX_WEEKLY_WINDOW_MINUTES * MINUTE;
/// How long before a stop it is announced.
pub const NOTICE_LEAD_MS: i64 = 30 * MINUTE;

/// One quota window of an account: the used share (0..=1) and when it starts over.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Window {
    #[serde(rename = "u")]
    pub used: f64,
    #[serde(rename = "r", default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

/// What an account can do now, as far as its reading tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Standing {
    /// Usable, and its windows are known.
    Ready,
    /// Usable, but its reading is old or missing.
    Unmeasured,
    /// Not usable for a reason that names no end (cooling down, a block without a window).
    Held,
    /// A window is used up.
    Full,
    /// Signed out or without a subscription.
    Error,
    /// Turned off by the user.
    Off,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountReading {
    #[serde(rename = "k")]
    pub key: String,
    #[serde(rename = "p", default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    #[serde(rename = "s")]
    pub standing: Standing,
    /// The 5h (or included-use, or credit) window, then the weekly one.
    #[serde(rename = "w")]
    pub windows: [Option<Window>; 2],
}

/// One look at a pool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolReading {
    pub at: i64,
    /// Used share at which the account manager leaves an account.
    #[serde(rename = "t")]
    pub threshold: f64,
    #[serde(rename = "a")]
    pub accounts: Vec<AccountReading>,
}

/// Length of a window that starts over with its first use, where the provider has a fixed one.
fn window_length(pool: PoolKind, index: usize) -> Option<i64> {
    match (pool, index) {
        (PoolKind::Anthropic | PoolKind::Codex | PoolKind::Agy, 0) => Some(PACE_SPAN_MS),
        (PoolKind::Anthropic | PoolKind::Codex | PoolKind::Agy, _) => Some(WEEK_MS),
        _ => None,
    }
}

/// Whether a used-up window takes an account out. Cursor and Grok accounts are used on past it
/// (`AccountManager::is_usable_view`): how long the provider lets them, nobody says.
fn stops_when_full(pool: PoolKind) -> bool {
    !matches!(pool, PoolKind::Cursor | PoolKind::Grok)
}

fn status_window(gauge: Option<&Value>) -> Option<Window> {
    let gauge = gauge?;
    let used = gauge.get("pct").and_then(Value::as_f64).filter(|p| p.is_finite())? / 100.0;
    let resets_at = gauge
        .get("resetsAt")
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.timestamp_millis());
    Some(Window { used, resets_at })
}

/// A gateway key's credit limit as a window that never starts over by itself.
fn credit_window(credit: Option<&Value>) -> Option<Window> {
    let credit = credit?;
    let num = |k: &str| credit.get(k).and_then(Value::as_f64).filter(|v| v.is_finite());
    let limit = num("limit").filter(|l| *l > 0.0)?;
    let left = num("limitRemaining").or_else(|| Some(limit - num("usage")?))?;
    Some(Window { used: (1.0 - left / limit).clamp(0.0, 1.0), resets_at: None })
}

impl PoolReading {
    /// Reads a `/teamproxy/status` body. `threshold` is used when the (older) server does not
    /// report its own `switchThreshold`.
    pub fn from_status(pool: PoolKind, status: &Value, threshold: f64, at: i64) -> Self {
        let threshold = status
            .get("switchThreshold")
            .and_then(Value::as_f64)
            .filter(|t| *t > 0.0 && *t <= 1.0)
            .unwrap_or(threshold);
        let accounts = status.get("accounts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let accounts = accounts.iter().map(|a| read_account(pool, a, threshold)).collect();
        Self { at, threshold, accounts }
    }

    /// Whether the pool serves right now; `None` when the reading cannot tell.
    pub fn serving(&self) -> Option<bool> {
        let any = |of: &[Standing]| self.accounts.iter().any(|a| of.contains(&a.standing));
        if any(&[Standing::Ready, Standing::Unmeasured]) {
            Some(true)
        } else if any(&[Standing::Held]) || !any(&[Standing::Full, Standing::Error]) {
            None
        } else {
            Some(false)
        }
    }

    /// What is left in the emptiest known account (0..=1). Use only lowers it; a window that starts
    /// over or another account raises it.
    fn room(&self) -> f64 {
        let known = self.accounts.iter().filter(|a| matches!(a.standing, Standing::Ready | Standing::Full));
        let fullest = known.map(|a| a.windows.iter().flatten().map(|w| w.used).fold(0.0, f64::max));
        fullest.map(|used| 1.0 - used).fold(0.0, f64::max)
    }

    /// The first reset later than the forecast reaches: where a stop ends that no reset within the
    /// day does.
    fn reset_after_the_day(&self) -> Option<i64> {
        let resets = self.accounts.iter().flat_map(|a| a.windows.iter().flatten()).filter_map(|w| w.resets_at);
        resets.filter(|r| *r > self.at + HORIZON_MS).min()
    }

    /// When the first used-up account is free again, however far off that is.
    fn frees_at(&self) -> Option<i64> {
        let full = self.accounts.iter().filter(|a| a.standing == Standing::Full);
        full.filter_map(|a| {
            let used_up = a.windows.iter().flatten().filter(|w| w.used >= self.threshold);
            used_up.map(|w| w.resets_at).collect::<Option<Vec<i64>>>()?.into_iter().max()
        })
        .min()
    }
}

fn read_account(pool: PoolKind, a: &Value, threshold: f64) -> AccountReading {
    let text = |k: &str| a.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let flag = |k: &str| a.get(k).and_then(Value::as_bool);
    let session = a.get("session").filter(|_| flag("fiveHourWindow") != Some(false));
    let found = match pool {
        PoolKind::Gateway => [credit_window(a.get("gatewayCredit")), None],
        _ => [status_window(session), status_window(a.get("weekly"))],
    };
    // A used window that names no reset cannot be played forward (a credit limit can: it only
    // ever fills up).
    let known = |i: usize, w: &Window| {
        w.resets_at.is_some()
            || pool == PoolKind::Gateway
            || (w.used == 0.0 && window_length(pool, i).is_some())
    };
    let windows = [0, 1].map(|i| found[i].filter(|w| known(i, w)));
    let complete = windows == found && windows.iter().any(Option::is_some);
    let full = windows.iter().flatten().any(|w| w.used >= threshold);
    let standing = match text("state") {
        Some("off") => Standing::Off,
        Some("error") => Standing::Error,
        _ if flag("usable") == Some(false) && full && stops_when_full(pool) => Standing::Full,
        _ if flag("usable") == Some(false) => Standing::Held,
        // Usable although a window reads full: the server knows better than the reading.
        _ if complete && !full && flag("stale") != Some(true) => Standing::Ready,
        _ => Standing::Unmeasured,
    };
    // Servers without stable ids are told apart by name, which may be an e-mail address.
    let key = text("id").map(str::to_string).unwrap_or_else(|| {
        hex::encode(&Sha256::digest(text("name").unwrap_or_default().as_bytes())[..8])
    });
    AccountReading { key, priority: a.get("priority").and_then(Value::as_i64), standing, windows }
}

// ── Windows a look does not mention ─────────────────────────────────────────

/// What earlier looks tell about one window of an account.
#[derive(Default, Clone, Copy)]
struct Seen {
    last: Option<Window>,
    /// Since when current readings have come without this window.
    absent_since: Option<i64>,
}

/// The history with every missing window settled. The server drops a window at its reset until the
/// provider reports the next one, so "not mentioned" is three things: a window that started over
/// (unused so far), a login that has none (readings kept coming without it for an hour; they are
/// renewed or marked stale within that), or simply not known. Also answers which accounts of the
/// last look have a window that is not known.
fn settle(pool: PoolKind, history: &[PoolReading]) -> (Vec<PoolReading>, HashSet<String>) {
    let mut seen: HashMap<&str, [Seen; 2]> = HashMap::new();
    let mut unknown = HashSet::new();
    let settled = history.iter().map(|look| {
        unknown.clear();
        let mut out = look.clone();
        for (raw, a) in look.accounts.iter().zip(&mut out.accounts) {
            let seen = seen.entry(raw.key.as_str()).or_default();
            for (i, seen) in seen.iter_mut().enumerate() {
                if raw.windows[i].is_some() {
                    *seen = Seen { last: raw.windows[i], absent_since: None };
                    continue;
                }
                // An old reading says nothing new, neither for nor against a missing window.
                let current = matches!(raw.standing, Standing::Ready | Standing::Full);
                if window_length(pool, i).is_none() || !current {
                    continue;
                }
                let since = *seen.absent_since.get_or_insert(look.at);
                if raw.standing == Standing::Ready && look.at - since >= HOUR {
                    seen.last = None;
                } else if seen.last.and_then(|w| w.resets_at).is_some_and(|r| r <= look.at) {
                    a.windows[i] = Some(Window { used: 0.0, resets_at: None });
                } else {
                    unknown.insert(raw.key.clone());
                }
            }
        }
        out
    });
    (settled.collect(), unknown)
}

// ── The pace of use ─────────────────────────────────────────────────────────

/// Used share per millisecond, for each of the two windows.
type Pace = [f64; 2];

struct Used {
    from: i64,
    to: i64,
    share: Pace,
}

/// What a history shows was used, and the stretches of time it covers.
struct Record {
    used: Vec<Used>,
    watched: Vec<(i64, i64)>,
}

fn overlap(a: (i64, i64), b: (i64, i64)) -> i64 {
    (a.1.min(b.1) - a.0.max(b.0)).max(0)
}

impl Record {
    fn of(history: &[PoolReading]) -> Self {
        let mut used = Vec::new();
        let mut last: HashMap<&str, (i64, &AccountReading)> = HashMap::new();
        for look in history {
            for a in &look.accounts {
                if matches!(a.standing, Standing::Unmeasured | Standing::Held) {
                    continue;
                }
                let before = last.insert(a.key.as_str(), (look.at, a));
                let Some((from, b)) = before.filter(|(from, _)| look.at - from <= PACE_SPAN_MS) else {
                    continue;
                };
                let share = [0, 1].map(|i| match (b.windows[i], a.windows[i]) {
                    // Started over in between: all of the new window was used since.
                    (Some(b), Some(a)) if b.resets_at.is_some_and(|r| r <= look.at) => a.used,
                    (Some(b), Some(a)) => (a.used - b.used).max(0.0),
                    _ => 0.0,
                });
                if share != [0.0; 2] {
                    used.push(Used { from, to: look.at, share });
                }
            }
        }
        // While a pool is stopped nobody can use it: that says nothing about the pace.
        let watched = history
            .windows(2)
            .filter(|p| p[1].at - p[0].at <= PACE_SPAN_MS && p[0].serving() != Some(false))
            .map(|p| (p[0].at, p[1].at))
            .collect();
        Self { used, watched }
    }

    /// Average pace over `span`, when at least `enough` of it was watched.
    fn pace(&self, span: (i64, i64), enough: i64) -> Option<Pace> {
        let watched: i64 = self.watched.iter().map(|w| overlap(*w, span)).sum();
        (watched >= enough.max(1)).then(|| {
            let mut sum = [0.0; 2];
            for u in &self.used {
                let part = overlap((u.from, u.to), span) as f64 / (u.to - u.from).max(1) as f64;
                for (sum, share) in sum.iter_mut().zip(u.share) {
                    *sum += share * part;
                }
            }
            sum.map(|s| s / watched as f64)
        })
    }

    /// The usual pace (the last 5 hours) and that of a busy hour (the 80th percentile of the last
    /// day's hours, never below the usual one). `None` until an hour has been watched.
    fn paces(&self, now: i64) -> Option<(Pace, Pace)> {
        let usual = self.pace((now - PACE_SPAN_MS, now), HOUR)?;
        let hours: Vec<Pace> = (0..HORIZON_MS / HOUR)
            .filter_map(|h| self.pace((now - (h + 1) * HOUR, now - h * HOUR), HOUR / 2))
            .collect();
        let busy = [0, 1].map(|i| {
            let mut of: Vec<f64> = hours.iter().map(|p| p[i]).collect();
            of.sort_by(f64::total_cmp);
            let p80 = (!of.is_empty()).then(|| of[(of.len() * 4).div_ceil(5) - 1]);
            p80.unwrap_or(0.0).max(usual[i])
        });
        Some((usual, busy))
    }
}

// ── Playing it forward ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outlook {
    Available,
    /// Lasts at the usual pace, not at that of a busy hour.
    Tight,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub outlook: Outlook,
    pub from: i64,
    pub to: i64,
}

/// The next 24 hours of one pool, without gaps, neighbours always different.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Forecast {
    pub spans: Vec<Span>,
    /// Too little was watched so far to know a pace.
    pub learning: bool,
}

impl Forecast {
    pub fn now(&self) -> Outlook {
        self.spans.first().map_or(Outlook::Unknown, |s| s.outlook)
    }

    /// The first stop: when it begins and, if a reset within the day ends it, when it ends.
    pub fn stop(&self) -> Option<(i64, Option<i64>)> {
        let i = self.spans.iter().position(|s| s.outlook == Outlook::Stopped)?;
        Some((self.spans[i].from, self.spans.get(i + 1).map(|next| next.from)))
    }

    pub fn has(&self, outlook: Outlook) -> bool {
        self.spans.iter().any(|s| s.outlook == outlook)
    }

    fn at(&self, t: i64) -> Outlook {
        self.spans.iter().find(|s| s.from <= t && t < s.to).map_or(Outlook::Unknown, |s| s.outlook)
    }
}

const STEPS: usize = (HORIZON_MS / STEP_MS) as usize;

/// What one step of the day finds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Found {
    Free,
    /// No account is known to be free, but one may be.
    Unsure,
    Stuck,
}

/// What each step of the day finds when the pool goes on at `pace`. `unknown`: accounts with a
/// window nobody knows ([`settle`]). `resets` collects the reset times passed on the way.
fn play(
    pool: PoolKind,
    look: &PoolReading,
    unknown: &HashSet<String>,
    pace: Pace,
    resets: &mut Vec<i64>,
) -> Vec<Found> {
    let unmeasured = look.accounts.iter().any(|a| matches!(a.standing, Standing::Unmeasured | Standing::Held));
    let open = |a: &AccountReading| a.windows.iter().flatten().all(|w| w.used < look.threshold);
    let mut accounts: Vec<AccountReading> = look
        .accounts
        .iter()
        .filter(|a| matches!(a.standing, Standing::Ready | Standing::Full))
        .cloned()
        .collect();
    let mut found = Vec::with_capacity(STEPS);
    for step in 0..STEPS {
        let t = look.at + step as i64 * STEP_MS;
        for w in accounts.iter_mut().flat_map(|a| a.windows.iter_mut().flatten()) {
            if let Some(r) = w.resets_at.filter(|r| *r <= t) {
                *w = Window { used: 0.0, resets_at: None };
                resets.push(r);
            }
        }
        // The account manager's order: priority, soonest weekly reset, soonest 5h reset, least used.
        let order = |a: &AccountReading| {
            let reset = |i: usize| a.windows[i].and_then(|w| w.resets_at).unwrap_or(i64::MAX);
            (a.priority.unwrap_or(i64::MAX), reset(1), reset(0))
        };
        let maybe = accounts.iter().any(|a| if open(a) { unknown.contains(&a.key) } else { !stops_when_full(pool) });
        let next = accounts
            .iter_mut()
            .filter(|a| open(a) && !unknown.contains(&a.key))
            .min_by(|a, b| {
                let used = |a: &AccountReading| a.windows[0].map_or(0.0, |w| w.used);
                order(a).cmp(&order(b)).then(used(a).total_cmp(&used(b)))
            });
        found.push(match next {
            Some(_) => Found::Free,
            None if unmeasured || maybe => Found::Unsure,
            None => Found::Stuck,
        });
        for (i, w) in next.into_iter().flat_map(|a| a.windows.iter_mut().enumerate()) {
            if let Some(w) = w.as_mut().filter(|_| pace[i] > 0.0) {
                w.used += pace[i] * STEP_MS as f64;
                w.resets_at = w.resets_at.or_else(|| Some(t + window_length(pool, i)?));
            }
        }
    }
    found
}

/// `history` ends with the look to forecast from. A pool without an account that is turned on has
/// no forecast (no spans).
pub fn forecast(pool: PoolKind, history: &[PoolReading]) -> Forecast {
    let Some(at) = history.last().filter(|l| l.accounts.iter().any(|a| a.standing != Standing::Off)) else {
        return Forecast::default();
    };
    let recent = history.partition_point(|l| l.at < at.at - HORIZON_MS - PACE_SPAN_MS);
    let (history, unknown) = settle(pool, &history[recent..]);
    let look = &history[history.len() - 1];
    let paces = Record::of(&history).paces(look.at);
    let (usual, busy) = paces.unwrap_or_default();
    let mut resets = Vec::new();
    let usual = play(pool, look, &unknown, usual, &mut resets);
    let busy = play(pool, look, &unknown, busy, &mut Vec::new());
    let mut spans: Vec<Span> = Vec::new();
    for step in 0..STEPS {
        let outlook = match (usual[step], busy[step]) {
            (Found::Free, _) if paces.is_none() => Outlook::Unknown,
            (Found::Free, Found::Free) => Outlook::Available,
            (Found::Free, _) => Outlook::Tight,
            (Found::Unsure, _) => Outlook::Unknown,
            (Found::Stuck, _) => Outlook::Stopped,
        };
        let mut from = look.at + step as i64 * STEP_MS;
        match spans.last_mut() {
            Some(last) if last.outlook == outlook => last.to = from + STEP_MS,
            last => {
                // A stop ends with the reset itself, not with the step that noticed it.
                if let Some(last) = last.filter(|l| l.outlook == Outlook::Stopped) {
                    let reset = resets.iter().filter(|r| (from - STEP_MS + 1..=from).contains(*r)).min();
                    from = reset.copied().unwrap_or(from).max(last.from);
                    last.to = from;
                }
                spans.push(Span { outlook, from, to: look.at + (step as i64 + 1) * STEP_MS });
            }
        }
    }
    Forecast { spans, learning: paces.is_none() }
}

// ── How right it was ────────────────────────────────────────────────────────

/// Past forecasts held against what then happened: one per hour of history, each looked up at
/// every full hour after it. Moments either side does not know are left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Score {
    pub checked: usize,
    pub right: usize,
    /// Checked moments at which the pool was really stopped, and those of them that had been
    /// forecast as stopped or tight.
    pub stops: usize,
    pub stops_seen: usize,
}

pub fn score(pool: PoolKind, history: &[PoolReading]) -> Score {
    let mut score = Score::default();
    let mut next = i64::MIN;
    for (i, look) in history.iter().enumerate() {
        if look.at < next {
            continue;
        }
        next = look.at + HOUR;
        let said = forecast(pool, &history[..=i]);
        for hours in 1..HORIZON_MS / HOUR {
            let t = look.at + hours * HOUR;
            let after = history.partition_point(|l| l.at <= t);
            let Some(then) = history.get(after).map(|_| &history[after - 1]) else { break };
            let told = said.at(t);
            let known = t - then.at <= HOUR && told != Outlook::Unknown;
            let Some(serving) = then.serving().filter(|_| known) else { continue };
            score.checked += 1;
            score.right += usize::from(serving == (told != Outlook::Stopped));
            score.stops += usize::from(!serving);
            score.stops_seen += usize::from(!serving && told != Outlook::Available);
        }
    }
    score
}

// ── Telling once ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// The pool stops within [`NOTICE_LEAD_MS`].
    StopsSoon { at: i64, resumes_at: Option<i64> },
    /// It stopped without the warning above (too little was known).
    Stopped { resumes_at: Option<i64> },
    Resumed,
}

/// Where the user stands with a pool: what was told last and is still true.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "is")]
enum Told {
    #[default]
    Nothing,
    /// It stops `at`; the stop would end at `ends`. The pool had `room` left when this was told.
    Warned { at: i64, ends: i64, room: f64 },
    /// It is stopped until then (told as such, or warned of before).
    Stopped { until: i64 },
}

/// Remembers what was told about a pool, so the same stop is announced once — also across
/// restarts — and the next one again.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Teller {
    told: Told,
    seen_at: i64,
}

/// Readings come in whole percents: less than that is no new room.
const ROOM_NOISE: f64 = 0.015;

impl Teller {
    fn next(&mut self, look: &PoolReading, forecast: &Forecast) -> Option<Notice> {
        let now = look.at;
        let serving = look.serving()?;
        let long_ago = now - std::mem::replace(&mut self.seen_at, now) > PACE_SPAN_MS;
        let stop = forecast.stop();
        // Signed out or out of credit names no end: it lasts until the pool serves again.
        let stopped = Told::Stopped { until: look.frees_at().unwrap_or(i64::MAX) };
        let (told, notice) = match self.told {
            // Still the stop that was announced, unless its end passed while nobody watched.
            Told::Stopped { until } if !serving && (!long_ago || until > now) => (stopped, None),
            Told::Warned { ends, .. } if !serving && ends > now => (stopped, None),
            _ if !serving => (stopped, Some(Notice::Stopped { resumes_at: stop.and_then(|(_, end)| end) })),
            Told::Stopped { .. } => (Told::Nothing, (!long_ago).then_some(Notice::Resumed)),
            // The warning stands while its stop may still come: not once the pool has served for
            // a whole span past it, nor after a window started over or an account was added.
            Told::Warned { at, room, .. } if now < at + PACE_SPAN_MS && look.room() < room + ROOM_NOISE => {
                (self.told, None)
            }
            _ => match stop.filter(|(at, _)| at - now <= NOTICE_LEAD_MS) {
                Some((at, resumes_at)) => {
                    let ends = resumes_at.or(look.reset_after_the_day()).unwrap_or(i64::MAX);
                    (Told::Warned { at, ends, room: look.room() }, Some(Notice::StopsSoon { at, resumes_at }))
                }
                None => (Told::Nothing, None),
            },
        };
        self.told = told;
        notice
    }
}

// ── The kept history ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PoolBook {
    looks: Vec<PoolReading>,
    teller: Teller,
}

/// The looks of the last week at every pool, and what was told about them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ForecastBook {
    pools: BTreeMap<String, PoolBook>,
}

pub fn default_book_path() -> PathBuf {
    teamproxy_platform::default_config_dir().join("teamproxy-forecast.json")
}

impl ForecastBook {
    /// The book at `path`; a missing or broken file is an empty one (it fills up again by itself).
    pub fn load(path: &Path) -> Self {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        teamproxy_platform::write_atomic_file(path, &serde_json::to_vec(self)?, true)
    }

    pub fn history(&self, pool: PoolKind) -> &[PoolReading] {
        self.pools.get(pool.pool_key()).map_or(&[], |b| b.looks.as_slice())
    }

    /// Adds a look and answers with the new forecast and what is to be told about it.
    pub fn observe(&mut self, pool: PoolKind, look: PoolReading) -> (Forecast, Option<Notice>) {
        let book = self.pools.entry(pool.pool_key().to_string()).or_default();
        // A clock set back would leave looks from the future behind.
        book.looks.retain(|l| l.at < look.at && look.at - l.at <= WEEK_MS);
        if let [.., before, last] = book.looks.as_slice() {
            // Keep one look per step, and one per hour while nothing changes; the newest stays.
            let same = before.accounts == last.accounts && last.accounts == look.accounts;
            if last.at - before.at < STEP_MS || (same && look.at - before.at <= HOUR) {
                book.looks.pop();
            }
        }
        book.looks.push(look);
        let forecast = forecast(pool, &book.looks);
        let notice = book.teller.next(&book.looks[book.looks.len() - 1], &forecast);
        (forecast, notice)
    }
}
