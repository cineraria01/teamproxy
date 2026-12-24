//! 「앞으로 24시간」: the page's first line when a stop is foreseen, each pool's bar with the words
//! under it, and the side panel's 「손볼 곳」 and notice switches. The four outlooks differ in shape
//! as well as in colour: full, half as high, an empty frame, a thin line.

use crate::backend::{pool_display_label, PoolOverview};
use crate::outlook::{self, about, clock, OutlookUi, Trouble};
use crate::state::{AppState, Message};
use crate::theme::{self, AppThemeMode, UiRenderer};
use crate::views::{heading, Ui};
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, rule, space, text, toggler};
use iced::{Alignment, Length};
use teamproxy_core::config::{now_ms, PoolKind};
use teamproxy_core::forecast::{Forecast, Outlook, Span, HORIZON_MS};

const BAR_HEIGHT: f32 = 22.0;

/// First line and note about the day ahead; `None` while nothing about it is known.
pub fn headline(ui: &OutlookUi, pools: &[PoolOverview], now: i64) -> Option<(String, String)> {
    let running: Vec<(PoolKind, &Forecast)> = pools
        .iter()
        .filter(|o| o.running && o.total > 0)
        .filter_map(|o| Some((o.pool, ui.forecasts.get(&o.pool).filter(|f| !f.spans.is_empty())?)))
        .collect();
    if let Some((pool, at, end)) = outlook::first_stop(ui) {
        let title = if at <= now {
            format!("{} 멈췄습니다", outlook::subject(pool))
        } else {
            format!("{} {}쯤 멈춥니다", outlook::subject(pool), about(at, now))
        };
        let pace = if at <= now { "" } else { "지금 속도로 쓸 때입니다. " };
        let others: Vec<&str> = running
            .iter()
            .filter(|(p, f)| *p != pool && f.stop().is_some())
            .map(|(p, _)| pool_display_label(*p))
            .collect();
        let also = match others.is_empty() {
            true => String::new(),
            false => format!(" 24시간 안에 멈추는 다른 풀: {}.", others.join(", ")),
        };
        return Some((title, format!("{pace}{}{also}", outlook::resumes(end, now))));
    }
    if running.is_empty() || running.iter().any(|(_, f)| f.has(Outlook::Unknown)) {
        return None;
    }
    let tight: Vec<&str> = running
        .iter()
        .filter(|(_, f)| f.has(Outlook::Tight))
        .map(|(p, _)| pool_display_label(*p))
        .collect();
    Some(if tight.is_empty() {
        ("앞으로 24시간은 넉넉합니다".to_string(), "지금 속도로 쓸 때입니다.".to_string())
    } else {
        let note = format!("바쁠 때 속도로 계속 쓰면 멈출 수 있는 풀: {}.", tight.join(", "));
        ("앞으로 24시간에 빠듯한 때가 있습니다".to_string(), note)
    })
}

/// The words under a pool's bar, and whether they call for attention.
fn caption(ov: &PoolOverview, forecast: Option<&Forecast>, now: i64) -> (String, bool) {
    let calm = |s: &str| (s.to_string(), false);
    let Some(f) = forecast.filter(|_| ov.running) else {
        return calm("서버가 답할 때만 예측합니다");
    };
    if ov.total == 0 {
        return calm("계정을 추가하면 예측합니다");
    }
    if f.spans.is_empty() {
        return calm("켜진 계정이 없습니다");
    }
    if let Some((at, end)) = f.stop() {
        let end = match end {
            Some(end) => format!("{}에 풀림", clock(end, now)),
            None => "24시간 안에는 풀리지 않음".to_string(),
        };
        let what = if at <= now { "지금 멈춤".to_string() } else { format!("{}쯤 한도", about(at, now)) };
        return (format!("{what}, {end}"), true);
    }
    let first = |o: Outlook| f.spans.iter().find(|s| s.outlook == o).map(|s| s.from);
    match (first(Outlook::Unknown), first(Outlook::Tight)) {
        (Some(_), _) if ov.pool == PoolKind::Gateway => calm("쓴 만큼 내는 방식이라 한도 시각이 없음"),
        (Some(_), _) if ov.pool == PoolKind::Grok => calm("공급자가 한도 시각을 알려 주지 않음"),
        (Some(_), _) if f.learning => calm("모름 · 사용 속도를 재는 중"),
        (Some(from), _) if ov.pool == PoolKind::Cursor && from <= now => calm("모름 · 포함된 사용량을 다 썼거나 기록이 없음"),
        (Some(from), _) if ov.pool == PoolKind::Cursor => {
            (format!("{}쯤 포함된 사용량을 다 씀 · 그 뒤는 모름", about(from, now)), false)
        }
        (Some(from), _) if from <= now => calm("모름 · 한도 기록이 없거나 오래됨"),
        (Some(from), _) => (format!("{}부터는 모름 · 한도를 모르는 계정이 있음", about(from, now)), false),
        (None, Some(from)) if from <= now => calm("바쁘게 쓰면 빠듯함"),
        (None, Some(from)) => (format!("바쁘게 쓰면 {}부터 빠듯함", about(from, now)), false),
        (None, None) => calm("넉넉함"),
    }
}

fn piece<'a, R: UiRenderer + 'a>(mode: AppThemeMode, outlook: Outlook, width: Length, full: f32) -> Ui<'a, R> {
    let height = match outlook {
        Outlook::Available | Outlook::Stopped => full,
        Outlook::Tight => full / 2.0,
        Outlook::Unknown => 2.0,
    };
    let drawn = container(space()).width(Length::Fill).height(height).style(theme::outlook_style(mode, outlook));
    container(drawn).width(width).height(full).align_y(Alignment::Center).into()
}

fn bar<'a, R: UiRenderer + 'a>(mode: AppThemeMode, forecast: Option<&Forecast>) -> Ui<'a, R> {
    let nothing = [Span { outlook: Outlook::Unknown, from: 0, to: HORIZON_MS }];
    let spans = forecast.map(|f| f.spans.as_slice()).filter(|s| !s.is_empty()).unwrap_or(&nothing);
    let minutes = |s: &Span| u16::try_from((s.to - s.from) / 60_000).unwrap_or(1).max(1);
    row(spans.iter().map(|s| piece(mode, s.outlook, Length::FillPortion(minutes(s)), BAR_HEIGHT)))
        .spacing(2)
        .into()
}

/// A pool's day: the bar and what it says.
pub fn pool_day<'a, R: UiRenderer + 'a>(state: &AppState, ov: &PoolOverview) -> Ui<'a, R> {
    let p = theme::palette(state.theme_mode);
    let forecast = state.outlook.forecasts.get(&ov.pool).filter(|_| ov.running);
    let (words, attention) = caption(ov, forecast, now_ms());
    let color = if attention { p.text } else { p.text_dim };
    column![
        bar(state.theme_mode, forecast),
        text(words).size(theme::SMALL).color(color).wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(5)
    .into()
}

/// The clock above the bars, every six hours from now.
pub fn hours<'a, R: UiRenderer + 'a>(mode: AppThemeMode) -> Ui<'a, R> {
    let p = theme::palette(mode);
    let now = now_ms();
    let label = |s: String| text(s).size(theme::SMALL).color(p.text_muted).wrapping(Wrapping::None);
    let mut line = row![label("지금".to_string())];
    for quarter in 1..=4 {
        let hour = 3_600_000;
        // The nearest full hour: the label marks a place on the bar, not a moment.
        let at = (now + quarter * HORIZON_MS / 4 + hour / 2).div_euclid(hour) * hour;
        let name = clock(at, now);
        line = line.push(space::horizontal()).push(label(name.trim_start_matches("내일 ").to_string()));
    }
    line.into()
}

/// What the shapes mean, and how right the past forecasts were.
pub fn legend<'a, R: UiRenderer + 'a>(state: &AppState) -> Ui<'a, R> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let mut line = row![].spacing(20).align_y(Alignment::Center);
    for (outlook, name) in [
        (Outlook::Available, "쓸 수 있음"),
        (Outlook::Tight, "빠듯함"),
        (Outlook::Stopped, "멈춤"),
        (Outlook::Unknown, "모름"),
    ] {
        let mark = piece(mode, outlook, Length::Fixed(24.0), 12.0);
        let name = text(name).size(theme::SMALL).color(p.text_muted);
        line = line.push(row![mark, name].spacing(8).align_y(Alignment::Center));
    }
    column![
        line.wrap().vertical_spacing(6),
        text(score_text(state)).size(theme::SMALL).color(p.text_dim).wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(6)
    .into()
}

fn score_text(state: &AppState) -> String {
    let s = state.outlook.score;
    if s.checked == 0 {
        return "예측이 얼마나 맞았는지는 기록이 쌓이면 보여 드립니다.".to_string();
    }
    let share = s.right * 100 / s.checked;
    let stops = match s.stops {
        0 => "그동안 멈춘 때는 없었습니다.".to_string(),
        n => format!("멈춰 있을 때 확인한 {n}번 중 {}번은 미리 표시한 때였습니다.", s.stops_seen),
    };
    format!("지난 7일 예측을 {}번 확인해 {share}%가 맞았습니다. {stops}", s.checked)
}

/// 「손볼 곳」 of all pools, each with the button that repairs it. Nothing broken: nothing drawn.
pub fn troubles<'a, R: UiRenderer + 'a>(state: &'a AppState) -> Ui<'a, R> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let found: Vec<(PoolKind, &Trouble)> =
        state.overviews.iter().flat_map(|o| o.troubles.iter().map(move |t| (o.pool, t))).collect();
    if found.is_empty() {
        return column![].into();
    }
    let mut list = column![row![
        heading(mode, "손볼 곳"),
        space::horizontal(),
        text(format!("{}개", found.len())).size(theme::SMALL).color(p.text_muted),
    ]
    .align_y(Alignment::Center)]
    .spacing(12);
    for (pool, t) in found {
        let fix = Message::FixTrouble(pool, t.fix.clone());
        list = list.push(rule::horizontal(1).style(theme::divider_style(mode))).push(
            column![
                text(&t.title).size(theme::BODY).font(theme::strong()).color(p.text).wrapping(Wrapping::WordOrGlyph),
                text(&t.why).size(theme::SMALL).color(p.text_muted).wrapping(Wrapping::WordOrGlyph),
                container(
                    button(text(t.button).size(theme::BODY))
                        .padding([7, 12])
                        .style(theme::btn_secondary(mode))
                        .on_press_maybe(state.busy_action.is_none().then_some(fix)),
                )
                .padding(iced::Padding::ZERO.top(6)),
            ]
            .spacing(2),
        );
    }
    list.push(rule::horizontal(1).style(theme::divider_style(mode)))
        .push(space().height(8))
        .into()
}

/// The two notice switches of the side panel's foot.
pub fn notice_switches<'a, R: UiRenderer + 'a>(state: &AppState) -> Ui<'a, R> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let line = |name: &'static str, on: bool, message: fn(bool) -> Message| {
        row![
            text(name).size(theme::BODY).color(p.text),
            space::horizontal(),
            toggler(on).size(20).style(theme::switch_style(mode)).on_toggle(message),
        ]
        .align_y(Alignment::Center)
    };
    column![
        line("멈추기 30분 전에 알리기", state.outlook.before_stop, Message::SetNotifyBeforeStop),
        line("다시 풀리면 알리기", state.outlook.on_resume, Message::SetNotifyOnResume),
    ]
    .spacing(10)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use teamproxy_core::forecast::NOTICE_LEAD_MS;

    const HOUR: i64 = 3_600_000;
    const NOW: i64 = 1_800_000_000_000;

    fn day(cuts: &[(Outlook, i64)]) -> Forecast {
        let mut from = NOW;
        let spans = cuts.iter().map(|&(outlook, hours)| {
            let span = Span { outlook, from, to: from + hours * HOUR };
            from = span.to;
            span
        });
        Forecast { spans: spans.collect(), learning: false }
    }

    fn state(days: &[(PoolKind, Forecast)]) -> AppState {
        let mut st = AppState::initial();
        for (pool, f) in days {
            let ov = st.overviews.iter_mut().find(|o| o.pool == *pool).unwrap();
            (ov.running, ov.total, ov.usable) = (true, 2, 1);
            st.outlook.forecasts.insert(*pool, f.clone());
        }
        st
    }

    #[test]
    fn the_first_line_names_the_first_stop_and_never_calls_the_unknown_plenty() {
        use Outlook::{Available, Stopped, Tight, Unknown};
        let said = |days: &[(PoolKind, Forecast)]| {
            let st = state(days);
            headline(&st.outlook, &st.overviews, NOW)
        };
        let codex = day(&[(Available, 5), (Stopped, 2), (Available, 17)]);
        let grok = day(&[(Stopped, 24)]);
        let (title, note) = said(&[(PoolKind::Codex, codex.clone())]).unwrap();
        assert_eq!(title, format!("Codex가 {}쯤 멈춥니다", about(NOW + 5 * HOUR, NOW)));
        assert!(note.contains(&format!("{}에 다시 풀립니다.", clock(NOW + 7 * HOUR, NOW))), "{note}");
        let (title, note) = said(&[(PoolKind::Codex, codex), (PoolKind::Cursor, grok)]).unwrap();
        assert_eq!(title, "Cursor / Build가 멈췄습니다");
        assert!(note.contains("24시간 안에는 풀리지 않습니다.") && note.contains("다른 풀: Codex."), "{note}");

        let plenty = day(&[(Available, 24)]);
        assert_eq!(said(&[(PoolKind::Codex, plenty.clone())]).unwrap().0, "앞으로 24시간은 넉넉합니다");
        let tight = day(&[(Available, 6), (Tight, 18)]);
        assert!(said(&[(PoolKind::Codex, tight)]).unwrap().0.contains("빠듯한"));
        let half_known = [(PoolKind::Codex, plenty), (PoolKind::Agy, day(&[(Unknown, 24)]))];
        assert_eq!(said(&half_known), None);
        assert_eq!(said(&[]), None);
    }

    /// A pool whose accounts are all turned off, fed the way the app feeds it, beside a real stop.
    #[test]
    fn a_pool_turned_off_never_hides_a_real_stop() {
        use teamproxy_core::forecast::PoolReading;
        let mut st = state(&[(PoolKind::Anthropic, Forecast::default()), (PoolKind::Codex, Forecast::default())]);
        for (i, state, usable, reset) in [(0, "off", false, 48), (1, "limit", false, 2)] {
            let reset = chrono::DateTime::from_timestamp_millis(NOW + reset * HOUR).unwrap().to_rfc3339();
            let status = serde_json::json!({ "accounts": [{ "id": "a", "state": state, "usable": usable,
                "enabled": state != "off", "weekly": { "pct": 99, "resetsAt": reset } }] });
            st.overviews[i].reading = Some(PoolReading::from_status(st.overviews[i].pool, &status, 0.99, NOW));
            st.outlook.observe(&st.overviews[i]);
        }
        let end = clock(NOW + 2 * HOUR, NOW);
        assert_eq!(outlook::tray_line(&st.outlook, NOW), format!("Codex 멈춤 · {end}에 풀림"));
        let (title, note) = headline(&st.outlook, &st.overviews, NOW).unwrap();
        assert_eq!((title.as_str(), note), ("Codex가 멈췄습니다", format!("{end}에 다시 풀립니다.")));
        let off = caption(&st.overviews[0], st.outlook.forecasts.get(&PoolKind::Anthropic), NOW);
        assert_eq!(off.0, "켜진 계정이 없습니다");
    }

    #[test]
    fn the_words_under_a_bar_say_why_something_is_unknown() {
        let words = |pool, f: Option<Forecast>| {
            let st = state(&[(pool, f.clone().unwrap_or_default())]);
            let ov = st.overviews.iter().find(|o| o.pool == pool).unwrap();
            caption(ov, f.as_ref(), NOW).0
        };
        let unknown = day(&[(Outlook::Unknown, 24)]);
        assert!(words(PoolKind::Gateway, Some(unknown.clone())).contains("쓴 만큼"));
        assert!(words(PoolKind::Codex, Some(Forecast { learning: true, ..unknown.clone() })).contains("재는 중"));
        assert!(words(PoolKind::Codex, Some(unknown)).contains("오래됨"));
        assert_eq!(words(PoolKind::Codex, Some(day(&[(Outlook::Available, 24)]))), "넉넉함");
        assert!(words(PoolKind::Codex, None).contains("서버가 답할 때만"));
    }

    #[test]
    fn the_switch_names_the_real_lead() {
        assert_eq!(NOTICE_LEAD_MS, 30 * 60_000);
    }
}
