//! "AI 사용량" screen: cumulative proxy usage across the six pools and per account.

use crate::backend::{
    pool_display_label, AccountCardVm, PoolOverview, PoolUsageSummary, UsageOrigin, UsageSource,
    UsageVm,
};
use crate::state::{all_pool_usage, AllPoolUsage, AppState, Message};
use crate::theme::{self, AppThemeMode, PaletteColors};
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, rule, space, text};
use iced::{Alignment, Color, Element, Length};

const SCOPE_NOTE: &str = "현재 등록된 계정의 프록시 기록 · 토큰은 공급자가 보고한 값";
const CUMULATIVE_NOTE: &str =
    "누적 기록입니다. 지금 진행 중인 요청과 한도(%)는 대시보드에서 따로 봅니다.";
/// Account names longer than this are cut with "…" (the name column is the narrowest at 920px).
const NAME_MAX_CHARS: usize = 22;

pub fn view(state: &AppState) -> Element<'_, Message> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let all = all_pool_usage(&state.overviews);

    let header = column![
        text("AI 사용량").size(22).color(p.text),
        text(SCOPE_NOTE)
            .size(12)
            .color(p.text_muted)
            .wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(4);

    let known = all.pools_reported > 0;
    let unreported = tokens_unreported_total(all.requests, all.total_tokens());
    let tiles = row![
        stat_tile(mode, "요청 건수", tile_text(all.requests, known, false, "건")),
        stat_tile(mode, "입력 토큰", tile_text(all.input_tokens, known, unreported, "토큰")),
        stat_tile(mode, "출력 토큰", tile_text(all.output_tokens, known, unreported, "토큰")),
        stat_tile(mode, "총 토큰", tile_text(all.total_tokens(), known, unreported, "토큰")),
    ]
    .spacing(10);
    let coverage = text(coverage_note(&all))
        .size(11)
        .color(p.text_dim)
        .wrapping(Wrapping::WordOrGlyph);

    column![
        header,
        column![tiles, coverage].spacing(6),
        pools_card(state, &all),
        accounts_card(state),
    ]
    .spacing(18)
    .width(Length::Fill)
    .into()
}

fn stat_tile(mode: AppThemeMode, label: &str, (big, exact): (String, String)) -> Element<'_, Message> {
    let p = theme::palette(mode);
    container(
        column![
            text(label).size(11).color(p.text_muted),
            text(big)
                .size(22)
                .color(p.text)
                .wrapping(Wrapping::WordOrGlyph),
            text(exact)
                .size(11)
                .color(p.text_dim)
                .wrapping(Wrapping::WordOrGlyph),
        ]
        .spacing(4),
    )
    .width(Length::FillPortion(1))
    .padding([12, 14])
    .style(theme::card_style(mode))
    .into()
}

fn pools_card<'a>(state: &'a AppState, all: &AllPoolUsage) -> Element<'a, Message> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let mut rows = column![
        row![
            text("풀별 비교").size(15).color(p.text),
            space::horizontal(),
            text("막대: 6개 풀 합계 대비 비중")
                .size(11)
                .color(p.text_dim),
        ]
        .align_y(Alignment::Center),
    ]
    .spacing(6);
    for ov in pool_display_order(&state.overviews) {
        rows = rows.push(pool_row(
            mode,
            ov,
            ov.pool == state.selected_pool,
            all.total_tokens(),
            all.requests,
        ));
    }
    container(rows)
        .width(Length::Fill)
        .padding(14)
        .style(theme::card_style(mode))
        .into()
}

fn pool_row<'a>(
    mode: AppThemeMode,
    ov: &'a PoolOverview,
    selected: bool,
    all_tokens: u64,
    all_requests: u64,
) -> Element<'a, Message> {
    let p = theme::palette(mode);
    let u = &ov.usage;
    let state = pool_row_state(ov);
    let headline = match state {
        PoolRowState::Bars if u.total_tokens() > 0 => format!("총 {}", fmt_compact(u.total_tokens())),
        PoolRowState::Bars => format!("요청 {}건", fmt_compact(u.requests)),
        _ => String::new(),
    };
    let title = row![
        text(pool_display_label(ov.pool)).size(13).color(p.text),
        text(source_label(u)).size(10).color(p.text_dim),
        space::horizontal(),
        text(headline).size(13).color(p.text),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let body: Element<'a, Message> = match state {
        PoolRowState::Loading => muted_line(p, "불러오는 중…"),
        PoolRowState::NoAccounts => muted_line(p, "등록된 계정 없음"),
        PoolRowState::Unknown => muted_line(p, "미확인 · 이 풀의 숫자는 합계에 들어가지 않습니다"),
        PoolRowState::NoUse => muted_line(p, "사용 없음"),
        PoolRowState::Bars => {
            let token_line: Element<'a, Message> =
                if tokens_unreported_total(u.requests, u.total_tokens()) {
                    muted_line(p, "토큰 미보고 · 요청 수만 기록됨")
                } else {
                    share_line(p, "토큰", u.total_tokens(), all_tokens, p.accent, 8.0)
                };
            let detail = pool_row_detail(u);
            column![
                token_line,
                share_line(p, "요청", u.requests, all_requests, p.text_muted, 4.0),
                text(detail)
                    .size(11)
                    .color(p.text_muted)
                    .wrapping(Wrapping::WordOrGlyph),
            ]
            .spacing(4)
            .into()
        }
    };

    button(column![title, body].spacing(6))
        .width(Length::Fill)
        .padding([8, 12])
        .style(theme::btn_sidebar_item(mode, selected))
        .on_press(Message::SelectPool(ov.pool))
        .into()
}

/// The small summary line under a pool's bars; unreported tokens never print as `0`.
fn pool_row_detail(u: &PoolUsageSummary) -> String {
    let tokens = if tokens_unreported_total(u.requests, u.total_tokens()) {
        "토큰 미보고".to_string()
    } else {
        format!("입력 {} · 출력 {}", fmt_compact(u.input_tokens), fmt_compact(u.output_tokens))
    };
    let mut detail = format!(
        "요청 {}건 · {tokens} · 최근 {}",
        fmt_count(u.requests),
        fmt_last_used(u.last_used.as_deref()),
    );
    if u.accounts_tokens_unreported > 0 {
        detail.push_str(&format!(" · 토큰 미보고 계정 {}개", u.accounts_tokens_unreported));
    }
    detail
}

fn muted_line<'a>(p: PaletteColors, s: &'a str) -> Element<'a, Message> {
    text(s)
        .size(11)
        .color(p.text_dim)
        .wrapping(Wrapping::WordOrGlyph)
        .into()
}

/// `label  [=====-----]  12.3%` — a bar of `part / total` drawn with FillPortion, no fixed widths
/// except the short label and percentage columns.
fn share_line<'a>(
    p: PaletteColors,
    label: &'a str,
    part: u64,
    total: u64,
    fill: Color,
    height: f32,
) -> Element<'a, Message> {
    let permille = share_permille(part, total);
    let mut bar = row![];
    if permille > 0 {
        bar = bar.push(
            container(space())
                .width(Length::FillPortion(permille))
                .height(height)
                .style(theme::dot_style(fill)),
        );
    }
    if permille < 1000 {
        bar = bar.push(space().width(Length::FillPortion(1000 - permille)));
    }
    row![
        text(label).size(10).color(p.text_dim).width(28),
        container(bar)
            .width(Length::Fill)
            .height(height)
            .style(theme::dot_style(p.track_bg)),
        text(fmt_share(part, total))
            .size(11)
            .color(p.text_muted)
            .width(52)
            .align_x(Alignment::End),
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}

fn accounts_card(state: &AppState) -> Element<'_, Message> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let d = &state.detail;
    let title = text(format!(
        "{} · 계정별 사용량",
        pool_display_label(state.selected_pool)
    ))
    .size(15)
    .color(p.text);
    let note = text(CUMULATIVE_NOTE)
        .size(11)
        .color(p.text_dim)
        .wrapping(Wrapping::WordOrGlyph);

    let body: Element<'_, Message> = if d.pool != state.selected_pool {
        muted_line(p, "불러오는 중…")
    } else if d.accounts.is_empty() {
        let source = state
            .overviews
            .iter()
            .find(|ov| ov.pool == state.selected_pool)
            .map(|ov| ov.usage.source);
        let empty = muted_line(p, empty_accounts_message(source));
        if matches!(source, None | Some(UsageSource::Pending | UsageSource::ConfigUnreadable)) {
            empty
        } else {
            let remote = state.is_remote_client() || source == Some(UsageSource::RemoteOffline);
            let (_, label, action) = super::dashboard::empty_pool_action(d.pool, remote);
            column![empty, button(text(label).size(13))
                .padding([7, 12])
                .style(theme::btn_secondary(mode))
                .on_press(action)]
                .spacing(8).into()
        }
    } else {
        let mut table = column![table_row(
            p.text_dim,
            text("계정").size(11).color(p.text_dim).into(),
            ["요청", "입력", "출력", "최근 사용"].map(String::from),
            11,
        )]
        .spacing(8);
        for acct in &d.accounts {
            table = table
                .push(rule::horizontal(1).style(theme::divider_style(mode)))
                .push(account_row(mode, acct));
        }
        table.into()
    };

    container(column![title, note, body].spacing(8))
        .width(Length::Fill)
        .padding(14)
        .style(theme::card_style(mode))
        .into()
}

fn account_row(mode: AppThemeMode, acct: &AccountCardVm) -> Element<'_, Message> {
    let p = theme::palette(mode);
    let mut tags = row![].spacing(4);
    for tag in account_usage_tags(acct.usage.as_ref()) {
        let (bg, fg) = match tag {
            UsageTag::TokensUnreported => (p.warning_soft, p.warning),
            UsageTag::Saved | UsageTag::LegacyStatus => (p.accent_soft, p.accent),
            UsageTag::Unknown | UsageTag::NoUse => (p.card_elevated, p.text_muted),
        };
        tags = tags.push(
            container(text(tag.label()).size(10).color(fg))
                .padding([1, 6])
                .style(theme::badge_style(bg, fg)),
        );
    }
    let name = column![
        text(truncate_chars(&acct.name, NAME_MAX_CHARS))
            .size(13)
            .color(p.text)
            .wrapping(Wrapping::WordOrGlyph),
        tags.wrap().vertical_spacing(4),
    ]
    .spacing(3)
    .into();
    table_row(p.text, name, account_cells(acct.usage.as_ref()), 12)
}

/// One table line: the name column takes the slack, numbers sit right-aligned in equal columns.
fn table_row<'a>(
    color: Color,
    name: Element<'a, Message>,
    cells: [String; 4],
    size: u32,
) -> Element<'a, Message> {
    let [requests, input, output, last] = cells;
    let num = |s: String, portion: u16| {
        text(s)
            .size(size)
            .color(color)
            .width(Length::FillPortion(portion))
            .align_x(Alignment::End)
            .wrapping(Wrapping::WordOrGlyph)
    };
    row![
        container(name).width(Length::FillPortion(4)),
        num(requests, 2),
        num(input, 2),
        num(output, 2),
        num(last, 3),
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}

// ── Pure helpers (unit-tested) ──────────────────────────────────────────────

/// Pools with numbers first, then by total tokens and requests (descending); ties and pools
/// without numbers keep their configured order.
pub fn pool_display_order(overviews: &[PoolOverview]) -> Vec<&PoolOverview> {
    let mut out: Vec<&PoolOverview> = overviews.iter().collect();
    out.sort_by(|a, b| {
        let (a, b) = (&a.usage, &b.usage);
        b.has_data()
            .cmp(&a.has_data())
            .then(b.total_tokens().cmp(&a.total_tokens()))
            .then(b.requests.cmp(&a.requests))
    });
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolRowState {
    /// Not fetched yet — the account count is not known either.
    Loading,
    NoAccounts,
    /// Accounts exist but the source gave no numbers — never drawn as 0.
    Unknown,
    NoUse,
    Bars,
}

pub fn pool_row_state(ov: &PoolOverview) -> PoolRowState {
    let u = &ov.usage;
    // Pending / RemoteOffline / ConfigUnreadable also mean the account list itself is unknown: never "no accounts".
    if !u.has_data() && u.source == UsageSource::Pending {
        PoolRowState::Loading
    } else if !u.has_data()
        && matches!(u.source, UsageSource::RemoteOffline | UsageSource::ConfigUnreadable)
    {
        PoolRowState::Unknown
    } else if ov.total == 0 && u.accounts_total == 0 {
        PoolRowState::NoAccounts
    } else if !u.has_data() {
        PoolRowState::Unknown
    } else if u.requests == 0 && u.total_tokens() == 0 {
        PoolRowState::NoUse
    } else {
        PoolRowState::Bars
    }
}

/// Requests were served but no token count is known at all — show 「미보고」, never `0`.
/// One rule for the six-pool tiles and each pool row.
pub fn tokens_unreported_total(requests: u64, total_tokens: u64) -> bool {
    requests > 0 && total_tokens == 0
}

/// Headline tile text: (big compact number, exact line).
pub fn tile_text(value: u64, known: bool, tokens_unreported: bool, unit: &str) -> (String, String) {
    if !known {
        ("—".to_string(), "집계된 값 없음".to_string())
    } else if tokens_unreported {
        ("미보고".to_string(), "공급자가 토큰을 보고하지 않음".to_string())
    } else {
        (fmt_compact(value), format!("{} {unit}", fmt_count(value)))
    }
}

/// Selected pool with no account rows: only a source that knows the account list may say "none".
pub fn empty_accounts_message(source: Option<UsageSource>) -> &'static str {
    match source {
        Some(UsageSource::RemoteOffline) => "원격 연결 안 됨 — 원격 계정 목록을 알 수 없음",
        Some(UsageSource::ConfigUnreadable) => "설정 파일을 읽지 못해 계정 목록을 알 수 없음",
        None | Some(UsageSource::Pending) => "불러오는 중…",
        Some(_) => "등록된 계정이 없습니다",
    }
}

/// `part / total` in 0..=1000, computed in u128 so no input overflows; a non-zero part never
/// rounds down to an invisible 0.
pub fn share_permille(part: u64, total: u64) -> u16 {
    if total == 0 || part == 0 {
        return 0;
    }
    let part = part.min(total) as u128;
    let total = total as u128;
    let pm = ((part * 1000 + total / 2) / total) as u16;
    pm.max(1)
}

/// `12.3%`, `<0.1%` for tiny non-zero shares, `—` when there is no total to compare against.
pub fn fmt_share(part: u64, total: u64) -> String {
    if total == 0 {
        return "—".to_string();
    }
    if part == 0 {
        return "0%".to_string();
    }
    let part = part.min(total) as u128;
    let tenths = (part * 1000 + total as u128 / 2) / total as u128;
    if tenths == 0 {
        "<0.1%".to_string()
    } else {
        format!("{}.{}%", tenths / 10, tenths % 10)
    }
}

/// Small honest line under the six-pool totals: what is counted, what is not.
pub fn coverage_note(all: &AllPoolUsage) -> String {
    if all.pools_reported == 0 && all.pools_unknown == 0 {
        return "아직 집계된 사용량이 없습니다".to_string();
    }
    let mut parts = vec![format!("집계 {}개 풀", all.pools_reported)];
    if all.pools_partial > 0 {
        parts.push(format!("일부 계정만 {}개 풀", all.pools_partial));
    }
    if all.pools_saved > 0 {
        parts.push(format!("저장본 {}개 풀", all.pools_saved));
    }
    if all.pools_unknown > 0 {
        parts.push(format!("미확인 {}개 풀(합계 제외)", all.pools_unknown));
    }
    if all.accounts_tokens_unreported > 0 {
        parts.push(format!("토큰 미보고 계정 {}개", all.accounts_tokens_unreported));
    }
    parts.join(" · ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageTag {
    Unknown,
    NoUse,
    TokensUnreported,
    Saved,
    LegacyStatus,
}

impl UsageTag {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "미확인",
            Self::NoUse => "사용 없음",
            Self::TokensUnreported => "토큰 미보고",
            Self::Saved => "저장본",
            Self::LegacyStatus => "구 서버 상태",
        }
    }
}

/// Badges for one account row: `None` is 미확인 only; otherwise where the numbers came from,
/// then 사용 없음 / 토큰 미보고.
pub fn account_usage_tags(usage: Option<&UsageVm>) -> Vec<UsageTag> {
    let Some(u) = usage else {
        return vec![UsageTag::Unknown];
    };
    let mut tags = Vec::new();
    match u.origin {
        UsageOrigin::Live => {}
        UsageOrigin::Saved => tags.push(UsageTag::Saved),
        UsageOrigin::LegacyStatus => tags.push(UsageTag::LegacyStatus),
    }
    if u.tokens_unreported() {
        tags.push(UsageTag::TokensUnreported);
    } else if u.requests == 0 && u.total_tokens() == 0 {
        tags.push(UsageTag::NoUse);
    }
    tags
}

/// Requests / input / output / last-used cells; unknown values are `—`, never `0`.
pub fn account_cells(usage: Option<&UsageVm>) -> [String; 4] {
    let dash = || "—".to_string();
    match usage {
        None => [dash(), dash(), dash(), dash()],
        Some(u) if u.tokens_unreported() => [
            fmt_count(u.requests),
            dash(),
            dash(),
            fmt_last_used(u.last_used.as_deref()),
        ],
        Some(u) => [
            fmt_count(u.requests),
            fmt_compact(u.input_tokens),
            fmt_compact(u.output_tokens),
            fmt_last_used(u.last_used.as_deref()),
        ],
    }
}

/// Cuts to `max` characters (not bytes) with a trailing `…`.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let head: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    } else {
        s.to_string()
    }
}

// ── Shared formatting (also used by the dashboard) ─────────────────────────

/// `1234567` → `1,234,567`.
pub fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Short Korean units for headline numbers: `9,999` / `1.2만` / `3.4억` / `5.6조`.
pub fn fmt_compact(n: u64) -> String {
    const UNITS: [(u64, &str); 3] = [
        (1_000_000_000_000, "조"),
        (100_000_000, "억"),
        (10_000, "만"),
    ];
    for (base, unit) in UNITS {
        if n >= base {
            let whole = n / base;
            let tenth = (n % base) / (base / 10);
            return if whole >= 100 || tenth == 0 {
                format!("{}{unit}", fmt_count(whole))
            } else {
                format!("{whole}.{tenth}{unit}")
            };
        }
    }
    fmt_count(n)
}

/// Server ISO-8601 → local `MM-DD HH:mm`; unparsable text is shown as-is.
pub fn fmt_last_used(iso: Option<&str>) -> String {
    match iso {
        None => "기록 없음".to_string(),
        Some(s) => chrono::DateTime::parse_from_rfc3339(s)
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|_| s.to_string()),
    }
}

/// One-line Korean label of where a pool's numbers came from (or why there are none).
pub fn source_label(u: &PoolUsageSummary) -> &'static str {
    match u.source {
        // The account list is known and empty (the sources below do not know it).
        UsageSource::Live | UsageSource::Saved | UsageSource::NoSaved | UsageSource::OldServer
            if u.accounts_total == 0 =>
        {
            "계정 없음"
        }
        // Accounts exist but none carried valid usage (null / `{}` / invalid counters).
        UsageSource::Live | UsageSource::Saved if !u.has_data() => "미확인 · 사용량 값 없음",
        UsageSource::Live if u.is_partial() => "실시간 · 일부 계정만",
        UsageSource::Live => "실시간",
        UsageSource::Saved if u.is_partial() => "저장본(서버 꺼짐) · 일부 계정만",
        UsageSource::Saved => "저장본(서버 꺼짐)",
        UsageSource::OldServer => "미확인 · 서버가 사용량을 보내지 않음",
        UsageSource::NoSaved => "미확인 · 저장본 없음",
        UsageSource::RemoteOffline => "미확인 · 원격 연결 안 됨",
        UsageSource::ConfigUnreadable => "미확인 · 설정 파일 오류",
        UsageSource::Pending => "불러오는 중",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::NavTab;
    use crate::theme::AppThemeMode;
    use teamproxy_core::config::PoolKind;

    #[test]
    fn source_label_says_no_accounts_only_when_the_account_list_is_known() {
        let s = |source, accounts_total| PoolUsageSummary {
            source,
            accounts_total,
            ..Default::default()
        };
        assert_eq!(source_label(&s(UsageSource::NoSaved, 0)), "계정 없음");
        assert_eq!(source_label(&s(UsageSource::Live, 0)), "계정 없음");
        assert_eq!(source_label(&s(UsageSource::NoSaved, 2)), "미확인 · 저장본 없음");
        assert_eq!(source_label(&s(UsageSource::RemoteOffline, 0)), "미확인 · 원격 연결 안 됨");
        assert_eq!(source_label(&s(UsageSource::Pending, 0)), "불러오는 중");
        // Accounts exist but none carried valid usage: never "실시간"/"저장본".
        assert_eq!(source_label(&s(UsageSource::Live, 2)), "미확인 · 사용량 값 없음");
        assert_eq!(source_label(&s(UsageSource::Saved, 2)), "미확인 · 사용량 값 없음");
    }

    #[test]
    fn pool_row_detail_never_prints_zero_tokens_for_unreported_pools() {
        let u = PoolUsageSummary {
            source: UsageSource::Saved,
            accounts_total: 1,
            accounts_reported: 1,
            accounts_tokens_unreported: 1,
            requests: 30,
            ..Default::default()
        };
        let d = pool_row_detail(&u);
        assert!(d.contains("요청 30건") && d.contains("토큰 미보고"), "{d}");
        assert!(!d.contains("입력 0") && !d.contains("출력 0"), "{d}");
        let known = PoolUsageSummary {
            requests: 2,
            input_tokens: 12_345,
            output_tokens: 7,
            ..u.clone()
        };
        let d = pool_row_detail(&known);
        assert!(d.contains("입력 1.2만 · 출력 7"), "{d}");
    }

    fn usage(requests: u64, input: u64, output: u64, origin: UsageOrigin) -> UsageVm {
        UsageVm {
            requests,
            input_tokens: input,
            output_tokens: output,
            last_used: Some("2026-12-13T01:02:03Z".to_string()),
            origin,
        }
    }

    fn summary(source: UsageSource, total: usize, reported: usize, req: u64, tok: u64) -> PoolUsageSummary {
        PoolUsageSummary {
            source,
            accounts_total: total,
            accounts_reported: reported,
            accounts_tokens_unreported: 0,
            requests: req,
            input_tokens: tok,
            output_tokens: 0,
            last_used: None,
        }
    }

    fn overview(pool: PoolKind, total: usize, usage: PoolUsageSummary) -> PoolOverview {
        PoolOverview {
            pool,
            port: pool.default_port(),
            running: true,
            usable: total,
            total,
            active_account: None,
            manual_account: None,
            pending_upgrade: None,
            config_error: None,
            usage,
        }
    }

    fn account(n: usize, name: &str, usage: Option<UsageVm>) -> AccountCardVm {
        AccountCardVm {
            n,
            id: format!("acc_{n}"),
            name: name.to_string(),
            plan: "max".to_string(),
            email_masked: "u***@example.com".to_string(),
            status_code: "active".to_string(),
            status_label: "활성".to_string(),
            order: Some(n),
            priority: None,
            enabled: true,
            usable: true,
            is_active: n == 1,
            is_manual: false,
            active_requests: 2,
            error_message: None,
            needs_reauth: false,
            quota_stale: false,
            subscription_end: None,
            gauges: vec![],
            weekly_reset_ms: None,
            session_reset_ms: None,
            reset_credits: None,
            gateway_preset: None,
            base_url: None,
            default_model: None,
            can_reauth: true,
            usage,
        }
    }

    #[test]
    fn share_permille_and_percent_never_overflow_and_keep_tiny_shares_visible() {
        assert_eq!(share_permille(0, 0), 0);
        assert_eq!(share_permille(5, 0), 0);
        assert_eq!(share_permille(0, 10), 0);
        assert_eq!(share_permille(1, 4), 250);
        assert_eq!(share_permille(10, 10), 1000);
        assert_eq!(share_permille(u64::MAX, u64::MAX), 1000);
        assert_eq!(share_permille(u64::MAX / 2, u64::MAX), 500);
        assert_eq!(share_permille(1, u64::MAX), 1, "non-zero share stays visible");
        assert_eq!(share_permille(20, 10), 1000, "part above total is clamped");
        assert_eq!(fmt_share(1, 8), "12.5%");
        assert_eq!(fmt_share(0, 8), "0%");
        assert_eq!(fmt_share(3, 0), "—");
        assert_eq!(fmt_share(1, 1_000_000), "<0.1%");
        assert_eq!(fmt_share(u64::MAX, u64::MAX), "100.0%");
    }

    #[test]
    fn pool_order_puts_reported_pools_first_by_tokens_and_keeps_ties_in_place() {
        let ovs = vec![
            overview(PoolKind::Anthropic, 2, summary(UsageSource::OldServer, 2, 0, 0, 0)),
            overview(PoolKind::Codex, 1, summary(UsageSource::Live, 1, 1, 5, 100)),
            overview(PoolKind::Agy, 0, PoolUsageSummary::default()),
            overview(PoolKind::Grok, 1, summary(UsageSource::Live, 1, 1, 9, 900)),
            overview(PoolKind::Cursor, 1, summary(UsageSource::Live, 1, 1, 30, 0)),
            overview(PoolKind::Gateway, 1, summary(UsageSource::Saved, 1, 1, 0, 0)),
        ];
        let order: Vec<PoolKind> = pool_display_order(&ovs).iter().map(|o| o.pool).collect();
        assert_eq!(
            order,
            vec![
                PoolKind::Grok,
                PoolKind::Codex,
                PoolKind::Cursor,
                PoolKind::Gateway,
                PoolKind::Anthropic,
                PoolKind::Agy,
            ]
        );
        let states: Vec<PoolRowState> = ovs.iter().map(pool_row_state).collect();
        assert_eq!(
            states,
            vec![
                PoolRowState::Unknown,
                PoolRowState::Bars,
                PoolRowState::Loading, // default summary = Pending: account list not known yet
                PoolRowState::Bars,
                PoolRowState::Bars,
                PoolRowState::NoUse,
            ]
        );
    }

    #[test]
    fn offline_or_pending_pools_with_zero_known_accounts_are_not_called_empty() {
        let offline = overview(PoolKind::Codex, 0, summary(UsageSource::RemoteOffline, 0, 0, 0, 0));
        let pending = overview(PoolKind::Agy, 0, summary(UsageSource::Pending, 0, 0, 0, 0));
        let stopped_empty = overview(PoolKind::Grok, 0, summary(UsageSource::NoSaved, 0, 0, 0, 0));
        assert_eq!(pool_row_state(&offline), PoolRowState::Unknown);
        assert_eq!(pool_row_state(&pending), PoolRowState::Loading);
        assert_eq!(pool_row_state(&stopped_empty), PoolRowState::NoAccounts);

        assert_eq!(
            empty_accounts_message(Some(UsageSource::RemoteOffline)),
            "원격 연결 안 됨 — 원격 계정 목록을 알 수 없음"
        );
        assert_eq!(empty_accounts_message(Some(UsageSource::Pending)), "불러오는 중…");
        assert_eq!(empty_accounts_message(None), "불러오는 중…");
        assert_eq!(empty_accounts_message(Some(UsageSource::NoSaved)), "등록된 계정이 없습니다");
    }

    #[test]
    fn token_tiles_say_unreported_instead_of_zero_when_only_requests_are_known() {
        assert!(tokens_unreported_total(5, 0));
        assert!(!tokens_unreported_total(0, 0));
        assert!(!tokens_unreported_total(5, 1));
        assert_eq!(
            tile_text(0, true, true, "토큰"),
            ("미보고".to_string(), "공급자가 토큰을 보고하지 않음".to_string())
        );
        assert_eq!(
            tile_text(12_345, true, false, "건"),
            ("1.2만".to_string(), "12,345 건".to_string())
        );
        assert_eq!(tile_text(0, true, false, "토큰"), ("0".to_string(), "0 토큰".to_string()));
        assert_eq!(
            tile_text(0, false, true, "토큰"),
            ("—".to_string(), "집계된 값 없음".to_string()),
            "nothing reported at all wins over 미보고"
        );
    }

    #[test]
    fn account_tags_and_cells_say_unknown_saved_legacy_unreported_and_unused_honestly() {
        assert_eq!(account_usage_tags(None), vec![UsageTag::Unknown]);
        assert_eq!(account_cells(None), ["—", "—", "—", "—"].map(String::from));

        let unused = usage(0, 0, 0, UsageOrigin::Live);
        assert_eq!(account_usage_tags(Some(&unused)), vec![UsageTag::NoUse]);
        assert_eq!(account_cells(Some(&unused))[..3], ["0", "0", "0"].map(String::from));

        let unreported = usage(7, 0, 0, UsageOrigin::Saved);
        assert_eq!(
            account_usage_tags(Some(&unreported)),
            vec![UsageTag::Saved, UsageTag::TokensUnreported]
        );
        let cells = account_cells(Some(&unreported));
        assert_eq!(cells[..3], ["7", "—", "—"].map(String::from), "requests kept");
        assert_ne!(cells[3], "—");

        let legacy = usage(1_234, 12_345, 6, UsageOrigin::LegacyStatus);
        assert_eq!(account_usage_tags(Some(&legacy)), vec![UsageTag::LegacyStatus]);
        assert_eq!(account_cells(Some(&legacy))[..3], ["1,234", "1.2만", "6"].map(String::from));

        assert_eq!(account_usage_tags(Some(&usage(3, 1, 1, UsageOrigin::Live))), vec![]);
        let labels: Vec<&str> = [
            UsageTag::Unknown,
            UsageTag::NoUse,
            UsageTag::TokensUnreported,
            UsageTag::Saved,
            UsageTag::LegacyStatus,
        ]
        .map(UsageTag::label)
        .to_vec();
        assert_eq!(labels, vec!["미확인", "사용 없음", "토큰 미보고", "저장본", "구 서버 상태"]);
    }

    #[test]
    fn coverage_note_lists_only_what_applies_and_truncate_counts_chars() {
        assert_eq!(coverage_note(&AllPoolUsage::default()), "아직 집계된 사용량이 없습니다");
        let all = AllPoolUsage {
            pools_reported: 3,
            pools_partial: 1,
            pools_saved: 1,
            pools_unknown: 2,
            accounts_tokens_unreported: 4,
            ..Default::default()
        };
        assert_eq!(
            coverage_note(&all),
            "집계 3개 풀 · 일부 계정만 1개 풀 · 저장본 1개 풀 · 미확인 2개 풀(합계 제외) · 토큰 미보고 계정 4개"
        );
        let only = AllPoolUsage { pools_reported: 6, ..Default::default() };
        assert_eq!(coverage_note(&only), "집계 6개 풀");
        assert_eq!(truncate_chars("가나다라마", 5), "가나다라마");
        assert_eq!(truncate_chars("가나다라마바", 5), "가나다라…");
    }

    #[test]
    fn usage_view_builds_for_empty_loading_and_populated_states_in_both_themes() {
        let mut st = AppState::initial();
        st.nav_tab = NavTab::Usage;
        // App start: nothing fetched yet.
        let _ = view(&st);
        let _ = crate::views::view(&st);

        st.overviews = vec![
            overview(PoolKind::Anthropic, 3, summary(UsageSource::Live, 3, 2, 40, u64::MAX)),
            overview(PoolKind::Codex, 1, summary(UsageSource::Saved, 1, 1, 0, 0)),
            overview(PoolKind::Agy, 2, summary(UsageSource::RemoteOffline, 2, 0, 0, 0)),
            overview(PoolKind::Grok, 0, PoolUsageSummary::default()),
            overview(PoolKind::Cursor, 1, summary(UsageSource::Live, 1, 1, 12, 0)),
            overview(PoolKind::Gateway, 1, summary(UsageSource::OldServer, 1, 0, 0, 0)),
        ];
        st.detail.accounts = vec![
            account(1, &"아주-긴-계정-이름".repeat(8), Some(usage(40, u64::MAX, u64::MAX, UsageOrigin::Live))),
            account(2, "saved", Some(usage(0, 0, 0, UsageOrigin::Saved))),
            account(3, "unknown", None),
        ];
        for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
            st.theme_mode = mode;
            let _ = view(&st);
            let _ = crate::views::view(&st);
        }
        // Pool switch in flight: the detail still belongs to the previous pool.
        st.selected_pool = PoolKind::Codex;
        let _ = view(&st);
        // Remote pool offline: no rows, and the list itself is unknown.
        st.selected_pool = PoolKind::Agy;
        st.detail.pool = PoolKind::Agy;
        st.detail.accounts.clear();
        let _ = view(&st);
        let _ = crate::views::sidebar::view(&st);
    }

    #[test]
    fn formats_counts_compact_units_and_extremes() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1_000), "1,000");
        assert_eq!(fmt_count(u64::MAX), "18,446,744,073,709,551,615");
        assert_eq!(fmt_compact(9_999), "9,999");
        assert_eq!(fmt_compact(12_345), "1.2만");
        assert_eq!(fmt_compact(10_000), "1만");
        assert_eq!(fmt_compact(345_000_000), "3.4억");
        assert_eq!(fmt_compact(u64::MAX), "18,446,744조");
        assert_eq!(fmt_last_used(None), "기록 없음");
        assert_eq!(fmt_last_used(Some("nope")), "nope");
    }
}
