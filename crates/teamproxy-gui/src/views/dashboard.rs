//! 「한눈에」: how many pools run and how many accounts are usable, the six pools as a list, then
//! the chosen pool's accounts with quota gauges and its cumulative use. The three kinds of numbers
//! (in-flight, quota gauges, cumulative) are never mixed in one figure. The chosen pool's server
//! state and buttons are in the side panel (`sidebar.rs`).

use crate::backend::{
    pool_display_label, subscription_end_badge, AccountCardVm, GaugeVm, PoolDetailSnapshot,
    PoolOverview, PoolUsageSummary, UsageOrigin, UsageSource, UsageVm,
};
use crate::state::{
    pending_upgrade_notice, should_show_onboarding_banner, shows_inline_reauth,
    shows_remove_button, AppState, Message, NavTab, RenameAccountState,
};
use crate::theme::{self, AppThemeMode, UiRenderer};
use crate::views::ime_input::ime_input;
use crate::views::install::cli_install_controls;
use crate::views::sidebar::{
    account_count_text, chosen_condition, CHECKING_HINT, CHECKING_LABEL, CONFIG_ERROR_LABEL,
    REMOTE_OFFLINE_LABEL,
};
use crate::views::usage::{
    empty_accounts_message, fmt_compact, fmt_last_used, pool_row_state, source_label,
    tokens_unreported_total, PoolRowState,
};
use iced::widget::text::{IntoFragment, Wrapping};
use iced::widget::{
    button, column, container, progress_bar, row, rule, space, text, text_input, Container,
};
use iced::{Alignment, Color, Element, Length};
use teamproxy_core::cli_tools::external_cli_for_pool;
use teamproxy_core::config::PoolKind;

pub(crate) fn view_with_renderer<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let d = &state.detail;

    let mut head = headline(&state.overviews);
    // A foreseen stop comes first; what the pools are doing now moves into the note.
    let ahead = super::forecast::headline(&state.outlook, &state.overviews, teamproxy_core::config::now_ms());
    if let Some((title, note)) = ahead {
        head.note = format!("{note} {}", head.note).trim_end().to_string();
        head.title = title;
    }
    let header = row![
        column![
            super::page_title(mode, head.title),
            text(head.note).size(theme::BODY).color(p.text_muted).wrapping(Wrapping::WordOrGlyph),
        ]
        .spacing(4)
        .width(Length::Fill),
        column![
            super::page_title(mode, head.accounts),
            text("쓸 수 있는 계정").size(theme::SMALL).color(p.text_muted),
        ]
        .spacing(4)
        .align_x(Alignment::End),
    ]
    .spacing(16)
    .align_y(Alignment::End);

    let usage = state
        .overviews
        .iter()
        .find(|o| o.pool == state.selected_pool)
        .map(|o| o.usage.clone())
        .unwrap_or_default();

    let mut page = column![header, pool_list(state)].spacing(20).width(Length::Fill);
    page = page.extend(cli_onboarding_banner(state));
    page = page.push(accounts_section(state)).push(cumulative_card(mode, &usage));
    if state.selected_pool == PoolKind::Agy {
        page = page.push(crate::views::gemini_mcp::card(mode, &state.gemini_mcp));
    }

    // ── Paths (reference only, kept at the bottom) ───────────────────────
    let path = |s: String| {
        text(s).size(theme::SMALL).color(p.text_dim).wrapping(Wrapping::WordOrGlyph).width(Length::Fill)
    };
    page.push(
        column![
            path(format!("설정 파일  {}", d.config_path)),
            row![
                path(format!("서버 로그  {}", d.log_path)),
                button(text("로그 경로 복사").size(theme::SMALL))
                    .padding([4, 10])
                    .style(theme::btn_secondary(mode))
                    .on_press(Message::CopyText(d.log_path.clone(), "서버 로그 경로를".to_string())),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ]
        .spacing(6),
    )
    .into()
}

#[derive(Debug, PartialEq, Eq)]
struct Headline {
    title: String,
    note: String,
    /// 「usable / total」 over the pools whose account list is known; 「—」 while none is.
    accounts: String,
}

/// The page's first line, only from what the six pools really report.
fn headline(pools: &[PoolOverview]) -> Headline {
    let known = |o: &&PoolOverview| {
        !matches!(pool_row_state(o), PoolRowState::Loading | PoolRowState::Unknown) || o.total > 0
    };
    let total: usize = pools.iter().map(|o| o.total).sum();
    let usable: usize = pools.iter().map(|o| o.usable).sum();
    let unknown = pools.iter().filter(|o| !known(o)).count();
    let named = |condition: PoolCondition| -> Vec<&str> {
        pools
            .iter()
            .filter(|o| pool_condition(o) == condition)
            .map(|o| pool_display_label(o.pool))
            .collect()
    };
    let running = named(PoolCondition::Running).len();
    let stopped = named(PoolCondition::Stopped);

    let title = if running == pools.len() {
        format!("풀 {running}개가 모두 실행 중입니다")
    } else if running > 0 {
        format!("풀 {}개 중 {running}개가 실행 중입니다", pools.len())
    } else if named(PoolCondition::Checking).len() == pools.len() {
        "풀 상태를 확인하고 있습니다".to_string()
    } else {
        "실행 중인 풀이 없습니다".to_string()
    };

    let mut notes = Vec::new();
    if running == pools.len() {
        notes.push("자동 선택은 초기화가 가까운 계정부터 씁니다.".to_string());
    } else if running == 0 && !stopped.is_empty() {
        notes.push("아래에서 풀을 고르고 서버를 시작하세요.".to_string());
    } else if !stopped.is_empty() {
        notes.push(format!("멈춘 풀: {}.", stopped.join(", ")));
    }
    for (condition, label) in [
        (PoolCondition::ConfigError, CONFIG_ERROR_LABEL),
        (PoolCondition::RemoteOffline, REMOTE_OFFLINE_LABEL),
    ] {
        let pools = named(condition);
        if !pools.is_empty() {
            notes.push(format!("{label}: {}.", pools.join(", ")));
        }
    }
    if unknown > 0 && unknown < pools.len() {
        notes.push(format!("계정 수를 모르는 풀 {unknown}개는 합계에서 뺐습니다."));
    }
    Headline {
        title,
        note: notes.join(" "),
        accounts: if unknown == pools.len() { "—".to_string() } else { format!("{usable} / {total}") },
    }
}

/// What a pool is doing: the one rule for the page's first line, the pool rows and the side panel.
/// Only a pool known to be off is `Stopped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolCondition {
    Running,
    Stopped,
    ConfigError,
    /// Its accounts live on another computer that does not answer.
    RemoteOffline,
    /// Not asked yet (app start).
    Checking,
}

pub(crate) fn pool_condition(ov: &PoolOverview) -> PoolCondition {
    if ov.running {
        PoolCondition::Running
    } else if ov.config_error.is_some() {
        PoolCondition::ConfigError
    } else {
        match ov.usage.source {
            UsageSource::RemoteOffline => PoolCondition::RemoteOffline,
            UsageSource::Pending => PoolCondition::Checking,
            _ => PoolCondition::Stopped,
        }
    }
}

/// The six pools, one line each; choosing one shows its accounts below and its server beside.
fn pool_list<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let cols = [Length::FillPortion(5), Length::FillPortion(3), Length::FillPortion(8)];
    let label = |s, w| text(s).size(theme::SMALL).color(p.text_muted).width(w);
    let mut list = column![row![
        label("풀", cols[0]),
        label("쓰는 계정", cols[1]),
        container(super::forecast::hours(mode)).width(cols[2]),
    ]
    .spacing(16)
    .padding(iced::Padding { left: 10.0, right: 10.0, bottom: 6.0, top: 0.0 })];
    for ov in &state.overviews {
        let account = match (&ov.manual_account, &ov.active_account) {
            _ if !ov.running => "—".to_string(),
            (Some(m), _) => format!("{m} · 고정"),
            (None, Some(a)) => a.clone(),
            (None, None) => "—".to_string(),
        };
        let (status, color) = match pool_condition(ov) {
            PoolCondition::Running => ("실행 중".to_string(), p.success),
            PoolCondition::ConfigError => (CONFIG_ERROR_LABEL.to_string(), p.warning),
            PoolCondition::RemoteOffline => (REMOTE_OFFLINE_LABEL.to_string(), p.text_muted),
            PoolCondition::Checking => (CHECKING_LABEL.to_string(), p.text_muted),
            PoolCondition::Stopped => (format!("중지됨 · 포트 {}", ov.port), p.text_muted),
        };
        let dot = container(space()).width(7).height(7).style(theme::dot_style(color));
        let accounts = text(account_count_text(ov))
            .size(theme::SMALL)
            .color(if ov.total > 0 && ov.usable == 0 { p.warning } else { p.text_muted });
        let mut name_col = column![
            text(pool_display_label(ov.pool)).size(theme::HEADING).font(theme::strong()).color(p.text),
            row![
                row![dot, text(status).size(theme::SMALL).color(color)].spacing(7).align_y(Alignment::Center),
                accounts,
            ]
            .spacing(10)
            .wrap(),
        ];
        if let Some(notice) = pending_upgrade_notice(ov.running, ov.pending_upgrade.as_deref()) {
            name_col = name_col.push(
                text(notice).size(theme::SMALL).color(p.warning).wrapping(Wrapping::WordOrGlyph),
            );
        }
        let line = row![
            name_col.width(cols[0]),
            text(account)
                .size(theme::BODY)
                .color(p.text)
                .wrapping(Wrapping::WordOrGlyph)
                .width(cols[1]),
            container(super::forecast::pool_day(state, ov)).width(cols[2]),
        ]
        .spacing(16)
        .align_y(Alignment::Center);
        list = list.push(rule::horizontal(1).style(theme::divider_style(mode))).push(
            button(line)
                .width(Length::Fill)
                .padding([7, 10])
                .style(theme::btn_row(mode, ov.pool == state.selected_pool))
                .on_press(Message::SelectPool(ov.pool)),
        );
    }
    list.push(container(super::forecast::legend(state)).padding(iced::Padding::new(10.0).bottom(0.0)))
        .into()
}

/// The chosen pool's accounts: usable ones first, then the rest with what holds them back.
fn accounts_section<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let d = &state.detail;
    let remote = state.is_remote_client();
    let notice = |title: &'a str, body: &'a str| {
        column![
            text(title).size(theme::HEADING).font(theme::strong()).color(p.text),
            text(body).size(theme::BODY).color(p.text_muted).wrapping(Wrapping::WordOrGlyph),
        ]
        .spacing(8)
    };
    let boxed = |content| {
        container::<Message, iced::Theme, R>(content)
            .width(Length::Fill)
            .padding(18)
            .style(theme::card_style(mode))
    };
    if d.accounts.is_empty() && d.config_error.is_some() {
        return boxed(notice(
            empty_accounts_message(Some(UsageSource::ConfigUnreadable)),
            "설정 파일을 고치면 이 화면이 저절로 다시 읽습니다. 파일은 건드리지 않았습니다.",
        ))
        .into();
    }
    if d.accounts.is_empty() && chosen_condition(state) == PoolCondition::Checking {
        return boxed(notice(empty_accounts_message(Some(UsageSource::Pending)), CHECKING_HINT)).into();
    }
    if d.accounts.is_empty() {
        let (hint, label, action) = empty_pool_action(d.pool, remote);
        let title = match (remote, d.running) {
            (true, false) => empty_accounts_message(Some(UsageSource::RemoteOffline)),
            (true, true) => "원격 풀에 등록된 계정이 없습니다.",
            (false, _) => "첫 계정을 연결하세요",
        };
        return boxed(
            notice(title, hint).push(
                button(text(label).size(theme::BODY))
                    .padding([7, 14])
                    .style(theme::btn_secondary(mode))
                    .on_press(action),
            ),
        )
        .into();
    }

    let busy = state.busy_action.is_some();
    // Untyped parameter: one concrete borrow lifetime, so the card may borrow `state`.
    let card = |acct| {
        account_card(
            mode,
            d,
            acct,
            state.rename_edit.as_ref(),
            state.rename_focus_key.as_deref(),
            busy,
            remote,
        )
    };
    let (usable, held): (Vec<&AccountCardVm>, Vec<&AccountCardVm>) =
        d.accounts.iter().partition(|a| a.usable);
    let mut list = column![section_header(
        mode,
        format!("{} · 쓸 수 있는 계정 {}개", pool_display_label(d.pool), usable.len()),
        "초기화가 가까운 순",
    )]
    .spacing(12);
    if usable.is_empty() {
        list = list.push(
            text("지금 바로 쓸 수 있는 계정이 없습니다. 아래 계정이 초기화되기를 기다리거나 새 계정을 추가하세요.")
                .size(theme::BODY)
                .color(p.text_muted),
        );
    }
    list = list.extend(usable.into_iter().map(card));
    if !held.is_empty() {
        list = list.push(section_header(
            mode,
            format!("지금 쓸 수 없는 계정 {}개", held.len()),
            "한도·오류·꺼짐 · 초기화가 빠른 순",
        ));
        list = list.extend(held.into_iter().map(card));
    }
    list.into()
}

pub(super) fn empty_pool_action(pool: PoolKind, remote: bool) -> (&'static str, &'static str, Message) {
    if remote {
        ("연결 상태를 확인하고 계정은 호스트에서 관리하세요.", "원격 설정 열기", Message::SelectNav(NavTab::Remote))
    } else if pool == PoolKind::Gateway {
        ("게이트웨이를 선택하고 API 키를 입력하세요.", "게이트웨이 키 추가", Message::OpenAddAccountModal)
    } else {
        ("브라우저로 로그인하거나 기존 CLI 계정을 가져오세요.", "계정 추가 / 로그인", Message::OpenAddAccountModal)
    }
}

/// Small pill label (badge) on the raised surface.
fn chip<'a, R>(
    mode: AppThemeMode,
    label: impl IntoFragment<'a>,
    fg: Color,
) -> Container<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    container(text(label).size(theme::SMALL).color(fg))
        .padding([3, 8])
        .style(theme::badge_style(mode, fg))
}

fn section_header<'a, R>(
    mode: AppThemeMode,
    title: String,
    hint: &'a str,
) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let p = theme::palette(mode);
    row![
        text(title).size(theme::HEADING).font(theme::strong()).color(p.text),
        text(hint).size(theme::SMALL).color(p.text_dim),
    ]
    .spacing(10)
    .align_y(Alignment::Center)
    .wrap()
    .into()
}

/// Display strings of the dashboard's "누적 사용" card. Unknown numbers are "—", never 0.
#[derive(Debug, PartialEq, Eq)]
struct CumulativeFigures {
    requests: String,
    total_tokens: String,
    input_tokens: String,
    output_tokens: String,
    last_used: String,
    notes: Vec<String>,
}

fn cumulative_figures(u: &PoolUsageSummary) -> CumulativeFigures {
    const UNKNOWN: &str = "—";
    if !u.has_data() {
        // Only a source that knows the account list may say "none" (shared rule with the tab).
        let notes = if u.accounts_total == 0 {
            vec![empty_accounts_message(Some(u.source)).to_string()]
        } else {
            Vec::new()
        };
        return CumulativeFigures {
            requests: UNKNOWN.to_string(),
            total_tokens: UNKNOWN.to_string(),
            input_tokens: UNKNOWN.to_string(),
            output_tokens: UNKNOWN.to_string(),
            last_used: UNKNOWN.to_string(),
            notes,
        };
    }
    let total = u.total_tokens();
    // Requests served but no token known anywhere: the provider did not report, not "0".
    let tokens_missing = tokens_unreported_total(u.requests, total);
    let tok = |n: u64| {
        if tokens_missing {
            "미보고".to_string()
        } else {
            fmt_compact(n)
        }
    };
    let mut notes = Vec::new();
    if u.is_partial() {
        notes.push(format!(
            "계정 {}개 중 {}개만 집계",
            u.accounts_total, u.accounts_reported
        ));
    }
    if tokens_missing {
        notes.push("공급자가 토큰 수를 보내지 않아 요청 수만 셉니다".to_string());
    } else if u.accounts_tokens_unreported > 0 {
        notes.push(format!(
            "토큰 미보고 계정 {}개는 토큰 합계에서 빠짐",
            u.accounts_tokens_unreported
        ));
    }
    CumulativeFigures {
        requests: fmt_compact(u.requests),
        total_tokens: tok(total),
        input_tokens: tok(u.input_tokens),
        output_tokens: tok(u.output_tokens),
        last_used: fmt_last_used(u.last_used.as_deref()),
        notes,
    }
}

/// Colour of the usage source badge: live green, saved/partial amber, unknown neutral.
fn usage_source_color(mode: AppThemeMode, u: &PoolUsageSummary) -> Color {
    let p = theme::palette(mode);
    match u.source {
        // No counted account (empty pool or all usage missing): neutral, never "live" green.
        _ if !u.has_data() => p.text_muted,
        UsageSource::Live if !u.is_partial() => p.success,
        UsageSource::Live | UsageSource::Saved => p.warning,
        _ => p.text_muted,
    }
}

fn cumulative_card<'a, R>(
    mode: AppThemeMode,
    u: &PoolUsageSummary,
) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let p = theme::palette(mode);
    let f = cumulative_figures(u);
    let known = u.has_data();

    // `portion` keeps "MM-DD HH:mm" on one line at the 920px minimum window.
    let stat = |label: &'static str, value: String, unit: &'static str, portion: u16| {
        let mut v = row![text(value)
            .size(theme::HEADING)
            .font(theme::strong())
            .color(if known { p.text } else { p.text_dim })
            .wrapping(Wrapping::WordOrGlyph)]
        .spacing(3)
        .align_y(Alignment::End);
        if known && !unit.is_empty() {
            v = v.push(text(unit).size(theme::SMALL).color(p.text_muted));
        }
        column![text(label).size(theme::SMALL).color(p.text_muted), v]
            .spacing(4)
            .width(Length::FillPortion(portion))
    };

    let mut col = column![
        row![
            text("누적 사용").size(theme::HEADING).font(theme::strong()).color(p.text),
            chip(mode, source_label(u), usage_source_color(mode, u)),
            space::horizontal(),
            button(text("사용량 자세히").size(theme::SMALL))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press(Message::SelectNav(NavTab::Usage)),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        row![
            stat("요청", f.requests, "건", 2),
            stat("총 토큰", f.total_tokens, "", 2),
            stat("입력", f.input_tokens, "", 2),
            stat("출력", f.output_tokens, "", 2),
            stat("마지막 사용", f.last_used, "", 3),
        ]
        .spacing(16)
        .align_y(Alignment::End),
    ]
    .spacing(12);
    for note in f.notes {
        col = col.push(text(note).size(theme::SMALL).color(p.warning));
    }
    col = col.push(
        text("프록시가 기록한 누적 값입니다. 진행 중 요청·한도 게이지와 별개이며, 토큰은 공급자가 보고한 값입니다.")
            .size(theme::SMALL)
            .color(p.text_dim),
    );

    container(col)
        .width(Length::Fill)
        .padding(16)
        .style(theme::card_style(mode))
        .into()
}

/// One small line of an account's cumulative usage. `None` = 미확인 (never "사용 없음").
fn account_usage_line(u: Option<&UsageVm>) -> String {
    let Some(u) = u else {
        return "누적 미확인".to_string();
    };
    let body = if u.requests == 0 && u.total_tokens() == 0 {
        "누적 사용 없음".to_string()
    } else {
        let tokens = if u.tokens_unreported() {
            "토큰 미보고".to_string()
        } else {
            format!("토큰 {}", fmt_compact(u.total_tokens()))
        };
        format!(
            "누적 요청 {}건 · {tokens} · 마지막 {}",
            fmt_compact(u.requests),
            fmt_last_used(u.last_used.as_deref())
        )
    };
    if u.origin == UsageOrigin::Saved {
        format!("{body} · 저장본")
    } else {
        body
    }
}

/// "<CLI>가 아직 설치되어 있지 않습니다" card above the summary cards; `None` (nothing rendered)
/// for Gateway, an installed CLI, or before the first detection.
fn cli_onboarding_banner<'a, R>(
    state: &'a AppState,
) -> Option<Element<'a, Message, iced::Theme, R>>
where
    R: UiRenderer + 'a,
{
    let pool = state.selected_pool;
    let vm = state.external_clis.get(&pool);
    let progress = state.cli_progress(pool);
    if !should_show_onboarding_banner(pool, vm, progress) {
        return None;
    }
    let spec = external_cli_for_pool(pool)?;
    let vm = vm?;
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let subtitle = if vm.required_for_login {
        "로그인과 터미널 실행을 위해 먼저 설치가 필요합니다."
    } else {
        "로그인 후 터미널에서 바로 실행하려면 설치를 권장합니다."
    };
    let card = container(
        column![
            text(format!("{}가 아직 설치되어 있지 않습니다", vm.display_name))
                .size(theme::HEADING)
                .color(p.text),
            text(subtitle).size(theme::SMALL).color(p.text_muted),
            text(format!("공식 출처: {}", vm.installer_url))
                .size(theme::SMALL)
                .color(p.text_dim),
            cli_install_controls(mode, spec, progress, "원클릭 설치"),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(18)
    .style(theme::alert_box_style(mode, p.warning));
    Some(card.into())
}

/// Inline rename editor of an account card: name input · 저장 · 취소. Generic over the renderer
/// so tests can drive the real row headlessly.
pub(crate) fn rename_editor<'a, R>(
    mode: AppThemeMode,
    edit: &'a RenameAccountState,
    busy: bool,
) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    row![
        // Keeps a Hangul syllable still composing when 저장 is clicked or Enter pressed.
        ime_input(
            text_input("계정 이름", &edit.draft)
                .id(edit.input_id.clone())
                .size(theme::BODY)
                .padding([4, 8])
                .width(Length::Fixed(220.0))
                .style(theme::input_style(mode))
                .on_input(Message::RenameAccountDraftChanged)
                .on_submit(Message::CommitRenameAccount)
        ),
        button(text("저장").size(theme::SMALL))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!busy).then_some(Message::CommitRenameAccount)),
        button(text("취소").size(theme::SMALL))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!busy).then_some(Message::CancelRenameAccount)),
    ]
    .spacing(6)
    .align_y(Alignment::Center)
    .width(Length::Fill)
    .into()
}

fn account_card<'a, R>(
    mode: AppThemeMode,
    d: &'a PoolDetailSnapshot,
    acct: &'a AccountCardVm,
    rename_edit: Option<&'a RenameAccountState>,
    rename_focus_key: Option<&'a str>,
    busy: bool,
    is_remote_client: bool,
) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let p = theme::palette(mode);
    let server_running = d.running;
    let now = d.last_updated_ms;
    let active_rename = rename_edit.filter(|e| !is_remote_client && e.matches_card(d.pool, acct));

    // ── Line 1: name (or inline rename editor) · in-flight · status ──────
    let mut title_row = row![].spacing(8).align_y(Alignment::Center);
    if let Some(edit) = active_rename {
        title_row = title_row.push(rename_editor(mode, edit, busy));
    } else {
        // `Fill` so a long name wraps inside the card instead of pushing the badges out.
        title_row = title_row.push(
            text(&acct.name)
                .size(theme::HEADING)
                .font(theme::strong())
                .color(p.text)
                .wrapping(Wrapping::WordOrGlyph)
                .width(Length::Fill),
        );
        if !is_remote_client {
            let card_key = if !acct.id.is_empty() {
                acct.id.as_str()
            } else {
                acct.name.as_str()
            };
            let is_kb_focused = rename_focus_key == Some(card_key);
            title_row = title_row.push(
                button(text("✎").size(theme::SMALL))
                    .padding([2, 6])
                    .style(theme::btn_choice(mode, is_kb_focused))
                    .on_press_maybe((!busy).then(|| Message::StartRenameAccount {
                        account_id: acct.id.clone(),
                        current_name: acct.name.clone(),
                    })),
            );
        }
    }
    if acct.active_requests > 0 {
        title_row = title_row.push(chip(mode, format!("진행 중 {}건", acct.active_requests), p.text));
    }
    let status = status_color(mode, &acct.status_code, acct.is_active, acct.is_manual);
    title_row = title_row.push(chip(mode, acct.status_label.as_str(), status));

    // ── Line 2: order, plan, model, email and notices (wraps) ────────────
    let rank_chip = match acct.priority {
        Some(pr) => chip(mode, format!("#{pr} 고정"), p.text),
        None => chip(
            mode,
            match acct.order {
                Some(ord) => format!("자동 {ord}순"),
                None => "자동".to_string(),
            },
            p.text_muted,
        ),
    };
    let mut meta_row = row![rank_chip].spacing(6).align_y(Alignment::Center);
    if let Some(ref gp) = acct.gateway_preset {
        let label = match gp.as_str() {
            "openrouter" => "OpenRouter",
            "opengateway" => "OpenGateway.ai",
            _ => "Custom",
        };
        meta_row = meta_row.push(chip(mode, label, p.text_muted));
    } else if !acct.plan.is_empty() {
        meta_row = meta_row.push(chip(mode, acct.plan.to_uppercase(), p.text_muted));
    }
    if let Some(ref dm) = acct.default_model {
        meta_row = meta_row.push(chip(mode, dm.as_str(), p.text_muted));
    }
    if !acct.email_masked.is_empty() {
        meta_row = meta_row.push(text(&acct.email_masked).size(theme::SMALL).color(p.text_muted));
    } else if let Some(ref url) = acct.base_url {
        meta_row = meta_row.push(
            text(url)
                .size(theme::SMALL)
                .color(p.text_muted)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }
    if let Some(ref end) = acct.subscription_end {
        meta_row = meta_row.push(chip(mode, subscription_end_badge(end, now), p.warning));
    }
    if acct.quota_stale {
        meta_row = meta_row.push(chip(mode, "사용량 오래됨", p.text_muted));
    }
    if let Some(credits) = acct.reset_credits {
        meta_row = meta_row.push(chip(mode, format!("리셋 크레딧 {credits}"), p.text));
    }

    // Keep `header` as a stable `Column` whether or not a validation error is shown so toggling
    // the error line never changes the widget tree shape and never drops `text_input` focus.
    let mut header = column![title_row].spacing(4);
    if let Some(err) = active_rename.and_then(|e| e.error.as_deref()) {
        header = header.push(text(err).size(theme::SMALL).color(p.danger));
    }
    header = header.push(meta_row.wrap().vertical_spacing(6));

    // ── Quota gauges ─────────────────────────────────────────────────────
    let mut gauges_row = row![].spacing(20);
    for g in &acct.gauges {
        gauges_row = gauges_row.push(gauge_widget(mode, g));
    }

    // ── Actions: use/toggle · priority · (right) reauth/remove ───────────
    let use_btn: Element<'a, Message, iced::Theme, R> = if acct.is_manual {
        button(text("자동으로").size(theme::SMALL))
            .padding([5, 12])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!busy && server_running).then_some(Message::UseAuto))
            .into()
    } else {
        button(text("바로 쓰기").size(theme::SMALL))
            .padding([5, 12])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(
                (!busy && server_running && acct.enabled && acct.usable)
                    .then(|| Message::UseAccount(acct.n, acct.name.clone())),
            )
            .into()
    };

    let toggle_btn = button(text(if acct.enabled { "끄기" } else { "켜기" }).size(theme::SMALL))
        .padding([5, 10])
        .style(theme::btn_secondary(mode))
        .on_press_maybe(
            (!busy).then(|| Message::ToggleAccountEnabled(acct.n, acct.name.clone(), !acct.enabled)),
        );

    let up_btn = button(text("▲").size(theme::SMALL))
        .padding([5, 9])
        .style(theme::btn_secondary(mode))
        .on_press_maybe((!busy).then(|| Message::MovePriorityUp(acct.n, acct.name.clone())));

    let down_btn = button(text("▼").size(theme::SMALL))
        .padding([5, 9])
        .style(theme::btn_secondary(mode))
        .on_press_maybe((!busy).then(|| Message::MovePriorityDown(acct.n, acct.name.clone())));

    let mut priority_group = row![up_btn, down_btn].spacing(4).align_y(Alignment::Center);
    if acct.priority.is_some() {
        priority_group = priority_group.push(
            button(text("순위 해제").size(theme::SMALL))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then(|| Message::ClearPriority(acct.n, acct.name.clone()))),
        );
    }

    let mut actions = row![
        row![use_btn, toggle_btn].spacing(6).align_y(Alignment::Center),
        priority_group,
        space::horizontal(),
    ]
    .spacing(14)
    .align_y(Alignment::Center);

    let mut danger_group = row![].spacing(6).align_y(Alignment::Center);
    // Re-authentication writes the local config, so it is unavailable for remote-pool accounts.
    if acct.can_reauth && !is_remote_client {
        danger_group = danger_group.push(
            button(text("재인증").size(theme::SMALL))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then(|| Message::OpenReauthModal(acct.name.clone()))),
        );
    }
    // A remote-client pool's accounts live in the remote config: removing one here would only
    // touch the local file (the server would reject or ignore it).
    if shows_remove_button(is_remote_client) {
        danger_group = danger_group.push(
            button(text("제거").size(theme::SMALL))
                .padding([5, 10])
                .style(theme::btn_danger(mode))
                .on_press_maybe(
                    (!busy).then(|| Message::RequestRemoveAccount(acct.n, acct.name.clone())),
                ),
        );
    }
    actions = actions.push(danger_group);

    let mut body = column![header].spacing(14);
    if !acct.gauges.is_empty() {
        body = body.push(gauges_row);
    }
    body = body.push(
        text(account_usage_line(acct.usage.as_ref()))
            .size(theme::SMALL)
            .color(p.text_dim),
    );
    if let Some(ref err) = acct.error_message {
        let mut banner = row![text(format!("오류: {err}"))
            .size(theme::SMALL)
            .color(p.danger)
            .width(Length::Fill)]
        .spacing(10)
        .align_y(Alignment::Center);
        if shows_inline_reauth(is_remote_client, acct) {
            banner = banner.push(
                button(text("지금 재인증").size(theme::SMALL))
                    .padding([5, 12])
                    .style(theme::btn_danger(mode))
                    .on_press_maybe((!busy).then(|| Message::OpenReauthModal(acct.name.clone()))),
            );
        }
        body = body.push(
            container(banner)
                .width(Length::Fill)
                .padding([8, 12])
                .style(theme::alert_box_style(mode, p.danger)),
        );
    }
    body = body.push(actions);

    container(body)
        .width(Length::Fill)
        .padding(18)
        .style(theme::account_card_style(mode, acct.is_active || acct.is_manual))
        .into()
}

fn status_color(
    mode: AppThemeMode,
    status_code: &str,
    is_active: bool,
    is_manual: bool,
) -> Color {
    let p = theme::palette(mode);
    if is_manual {
        p.warning
    } else if is_active {
        p.success
    } else {
        match status_code {
            "active" | "busy" | "back" => p.success,
            "ready" | "ok" => p.text_muted,
            "limit" | "limited" | "throttled" | "rate_limited" | "wait" | "cool" | "cooldown" => {
                p.warning
            }
            "err" | "error" | "auth" | "auth-revoked" | "reauth" | "expired" => {
                p.danger
            }
            _ => p.text_dim,
        }
    }
}

pub(crate) fn format_gauge_pct(pct: f32) -> String {
    let clamped = if pct.is_finite() {
        pct.clamp(0.0, 100.0)
    } else {
        0.0
    };
    if (95.0..100.0).contains(&clamped) {
        let floored = ((clamped * 10.0).floor() / 10.0).min(99.9);
        format!("{floored:.1}%")
    } else {
        format!("{clamped:.0}%")
    }
}

pub(crate) fn gauge_widget<'a, R>(
    mode: AppThemeMode,
    g: &GaugeVm,
) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let p = theme::palette(mode);
    match g.percent {
        Some(pct) => {
            let color = theme::gauge_color(mode, pct);
            let bar = progress_bar(0.0..=100.0, pct)
                .length(Length::Fill)
                .girth(8)
                .style(theme::gauge_bar_style(mode, pct));

            let mut col = column![
                row![
                    text(g.label.clone()).size(theme::SMALL).color(p.text_muted),
                    space::horizontal(),
                    text(format_gauge_pct(pct)).size(theme::SMALL).color(color),
                ]
                .align_y(Alignment::Center),
                bar,
            ]
            .spacing(5)
            .width(Length::Fill);

            if !g.reset_text.is_empty() {
                col = col.push(text(g.reset_text.clone()).size(theme::SMALL).color(p.text_dim));
            }
            col.into()
        }
        None => {
            let note = g.note.as_deref().unwrap_or("데이터 없음");
            column![
                row![
                    text(g.label.clone()).size(theme::SMALL).color(p.text_muted),
                    space::horizontal(),
                    text(note.to_string()).size(theme::SMALL).color(p.text_dim),
                ]
                .align_y(Alignment::Center),
                progress_bar(0.0..=100.0, 0.0)
                    .length(Length::Fill)
                    .girth(6)
                    .style(theme::gauge_bar_style(mode, 0.0)),
            ]
            .spacing(5)
            .width(Length::Fill)
            .into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headline_counts_only_what_the_pools_report() {
        let mut pools = AppState::initial().overviews;
        let first = headline(&pools);
        assert_eq!((first.title.as_str(), first.accounts.as_str()), ("풀 상태를 확인하고 있습니다", "—"));

        for ov in &mut pools {
            (ov.running, ov.usable, ov.total) = (true, 2, 3);
            ov.usage.source = UsageSource::Live;
        }
        let all = headline(&pools);
        assert_eq!((all.title.as_str(), all.accounts.as_str()), ("풀 6개가 모두 실행 중입니다", "12 / 18"));

        // Only a stopped pool is called stopped: an unreadable config and a remote that does not
        // answer say what they are, and accounts nobody can see are left out of the sum.
        pools[3].running = false;
        let unseen = |ov: &mut PoolOverview, source| {
            (ov.running, ov.usable, ov.total) = (false, 0, 0);
            ov.usage.source = source;
        };
        unseen(&mut pools[1], UsageSource::ConfigUnreadable);
        pools[1].config_error = Some("line 3".to_string());
        unseen(&mut pools[4], UsageSource::RemoteOffline);
        let some = headline(&pools);
        assert_eq!(some.title, "풀 6개 중 3개가 실행 중입니다");
        assert_eq!(some.accounts, "8 / 12");
        assert_eq!(
            some.note,
            "멈춘 풀: Grok. 설정 파일 오류: Codex. 원격 연결 끊김: Cursor / Build. \
             계정 수를 모르는 풀 2개는 합계에서 뺐습니다."
        );

        // Nothing runs: starting a server helps the stopped ones only.
        for ov in &mut pools {
            ov.running = false;
        }
        let none = headline(&pools);
        assert_eq!(none.title, "실행 중인 풀이 없습니다");
        assert!(none.note.starts_with("아래에서 풀을 고르고 서버를 시작하세요. 설정 파일 오류: Codex."), "{}", none.note);

        // Every config unreadable is an answer, not a check still under way.
        for ov in &mut pools {
            unseen(ov, UsageSource::ConfigUnreadable);
            ov.config_error = Some("line 3".to_string());
        }
        let broken = headline(&pools);
        assert_eq!((broken.title.as_str(), broken.accounts.as_str()), ("실행 중인 풀이 없습니다", "—"));
        assert!(!broken.note.contains("서버를 시작"), "{}", broken.note);
    }

    #[test]
    fn empty_pools_offer_only_supported_actions() {
        let (hint, _, action) = empty_pool_action(PoolKind::Gateway, false);
        assert!(hint.contains("API 키") && matches!(action, Message::OpenAddAccountModal));
        assert!(matches!(empty_pool_action(PoolKind::Codex, true).2, Message::SelectNav(NavTab::Remote)));
        assert!(matches!(empty_pool_action(PoolKind::Codex, false).2, Message::OpenAddAccountModal));
    }

    #[test]
    fn format_gauge_pct_preserves_boundary_tenths_with_floor() {
        assert_eq!(format_gauge_pct(98.82), "98.8%");
        assert_eq!(format_gauge_pct(99.03), "99.0%");
        assert_eq!(format_gauge_pct(99.99), "99.9%");
        assert_eq!(format_gauge_pct(95.0), "95.0%");
        assert_eq!(format_gauge_pct(50.4), "50%");
        assert_eq!(format_gauge_pct(0.0), "0%");
        assert_eq!(format_gauge_pct(100.0), "100%");
        assert_eq!(format_gauge_pct(105.0), "100%");
    }

    #[test]
    fn status_badge_colors_cover_active_and_limit_states() {
        let p = theme::palette(AppThemeMode::Dark);
        assert_eq!(
            status_color(AppThemeMode::Dark, "ready", true, false),
            p.success
        );
        assert_eq!(
            status_color(AppThemeMode::Dark, "ready", true, true),
            p.warning
        );
        assert_eq!(
            status_color(AppThemeMode::Dark, "ready", false, false),
            p.text_muted
        );
        for code in ["limit", "wait", "cool", "limited", "cooldown"] {
            assert_eq!(
                status_color(AppThemeMode::Dark, code, false, false),
                p.warning
            );
        }
        assert_eq!(
            status_color(AppThemeMode::Dark, "error", false, false),
            p.danger
        );
        assert_eq!(
            status_color(AppThemeMode::Dark, "disabled", false, false),
            p.text_dim
        );
    }

    fn summary(source: UsageSource, total: usize, reported: usize) -> PoolUsageSummary {
        PoolUsageSummary {
            source,
            accounts_total: total,
            accounts_reported: reported,
            ..Default::default()
        }
    }

    #[test]
    fn cumulative_figures_show_unknown_as_dash_never_zero() {
        for source in [
            UsageSource::OldServer,
            UsageSource::NoSaved,
            UsageSource::RemoteOffline,
            UsageSource::Pending,
        ] {
            let f = cumulative_figures(&summary(source, 3, 0));
            assert_eq!(f.requests, "—", "{source:?}");
            assert_eq!(f.total_tokens, "—", "{source:?}");
            assert_eq!(f.last_used, "—", "{source:?}");
            assert!(f.notes.is_empty(), "{source:?}");
        }
        let empty = cumulative_figures(&summary(UsageSource::Live, 0, 0));
        assert_eq!(empty.requests, "—");
        assert_eq!(empty.notes, vec!["등록된 계정이 없습니다".to_string()]);
    }

    #[test]
    fn cumulative_figures_use_compact_numbers_and_flag_partial_and_unreported() {
        let mut u = summary(UsageSource::Live, 3, 3);
        u.requests = 12_345;
        u.input_tokens = 300_000_000;
        u.output_tokens = 45_000_000;
        u.last_used = None;
        let f = cumulative_figures(&u);
        assert_eq!(f.requests, "1.2만");
        assert_eq!(f.total_tokens, "3.4억");
        assert_eq!(f.input_tokens, "3억");
        assert_eq!(f.output_tokens, "4,500만");
        assert_eq!(f.last_used, "기록 없음");
        assert!(f.notes.is_empty());

        u.accounts_reported = 2;
        u.accounts_tokens_unreported = 1;
        let f = cumulative_figures(&u);
        assert_eq!(
            f.notes,
            vec![
                "계정 3개 중 2개만 집계".to_string(),
                "토큰 미보고 계정 1개는 토큰 합계에서 빠짐".to_string(),
            ]
        );

        // Requests served, no tokens reported at all: "미보고", not "0".
        let mut only_requests = summary(UsageSource::Saved, 1, 1);
        only_requests.requests = 7;
        only_requests.accounts_tokens_unreported = 1;
        let f = cumulative_figures(&only_requests);
        assert_eq!(f.requests, "7");
        assert_eq!(f.total_tokens, "미보고");
        assert_eq!(f.input_tokens, "미보고");
        assert_eq!(f.notes, vec!["공급자가 토큰 수를 보내지 않아 요청 수만 셉니다".to_string()]);

        // Requests > 0 with zero known tokens is "미보고" even without a per-account flag.
        let mut no_flag = summary(UsageSource::Live, 2, 2);
        no_flag.requests = 3;
        let f = cumulative_figures(&no_flag);
        assert_eq!(f.requests, "3");
        assert_eq!(f.total_tokens, "미보고");
        assert_eq!(f.output_tokens, "미보고");

        // Recorded but unused: a real 0.
        let unused = cumulative_figures(&summary(UsageSource::Live, 2, 2));
        assert_eq!((unused.requests.as_str(), unused.total_tokens.as_str()), ("0", "0"));
    }

    #[test]
    fn cumulative_figures_never_claim_no_accounts_while_unknown() {
        for source in [UsageSource::RemoteOffline, UsageSource::Pending] {
            let f = cumulative_figures(&summary(source, 0, 0));
            assert_eq!(f.requests, "—", "{source:?}");
            assert_eq!(f.total_tokens, "—", "{source:?}");
            assert!(
                f.notes.iter().all(|n| !n.contains("없습니다") && !n.contains("사용 없음")),
                "{source:?}: {:?}",
                f.notes
            );
        }
    }

    #[test]
    fn usage_source_colors_separate_live_saved_and_unknown() {
        let mode = AppThemeMode::Dark;
        let p = theme::palette(mode);
        assert_eq!(
            usage_source_color(mode,&summary(UsageSource::Live, 2, 2)),
            p.success
        );
        assert_eq!(
            usage_source_color(mode,&summary(UsageSource::Live, 2, 1)),
            p.warning
        );
        assert_eq!(
            usage_source_color(mode,&summary(UsageSource::Saved, 2, 2)),
            p.warning
        );
        assert_eq!(
            usage_source_color(mode,&summary(UsageSource::OldServer, 2, 0)),
            p.text_muted
        );
        // Live/saved with no counted account (all usage null/invalid, or no accounts) is not green.
        for s in [
            summary(UsageSource::Live, 2, 0),
            summary(UsageSource::Live, 0, 0),
            summary(UsageSource::Saved, 1, 0),
        ] {
            assert_eq!(usage_source_color(mode,&s), p.text_muted);
        }
    }

    #[test]
    fn account_usage_line_distinguishes_unknown_unused_and_unreported() {
        assert_eq!(account_usage_line(None), "누적 미확인");
        assert_eq!(
            account_usage_line(Some(&UsageVm::default())),
            "누적 사용 없음"
        );
        let unreported = UsageVm {
            requests: 4,
            ..Default::default()
        };
        assert_eq!(
            account_usage_line(Some(&unreported)),
            "누적 요청 4건 · 토큰 미보고 · 마지막 기록 없음"
        );
        let saved = UsageVm {
            requests: 25_000,
            input_tokens: 9_000,
            output_tokens: 1_000,
            origin: UsageOrigin::Saved,
            ..Default::default()
        };
        assert_eq!(
            account_usage_line(Some(&saved)),
            "누적 요청 2.5만건 · 토큰 1만 · 마지막 기록 없음 · 저장본"
        );
    }
}
