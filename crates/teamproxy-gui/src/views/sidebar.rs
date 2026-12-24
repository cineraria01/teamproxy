//! Window head (name, five tabs, theme, quit), the side panel on the right (the chosen pool with
//! its server buttons, then the app's own switches and 「계정 추가」), and the pool chooser of the
//! tabs that show one pool without listing the six.

use crate::backend::{pool_display_label, PoolOverview, APP_VERSION};
use crate::state::{pending_upgrade_notice, AppState, Message, NavTab};
use crate::theme::{self, UiRenderer};
use crate::views::dashboard::{pool_condition, PoolCondition};
use crate::views::usage::{pool_row_state, truncate_chars, PoolRowState};
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, rule, scrollable, space, stack, text, toggler};
use iced::{Alignment, Color, Element, Length};
use teamproxy_core::config::PoolKind;
use teamproxy_core::updater::UpdateStage;

/// Stable identifier for targeting the side panel's `Scrollable` in tests and `operation::scrollable`
/// calls (iced 0.14 `Tree::diff` matches state by tree position + `Tag`, not by `Id`).
pub const SIDEBAR_SCROLL_ID: iced::widget::Id = iced::widget::Id::new("teamproxy-sidebar-scroll");

/// State of a pool whose config file cannot be read and whose server does not answer.
pub(crate) const CONFIG_ERROR_LABEL: &str = "설정 파일 오류";
/// State of a pool used from another computer that does not answer.
pub(crate) const REMOTE_OFFLINE_LABEL: &str = "원격 연결 끊김";
/// State, and account count, of a pool not asked yet.
pub(crate) const CHECKING_LABEL: &str = "확인 중";
pub(crate) const CHECKING_HINT: &str = "서버가 실행 중인지 확인하고 있습니다";
/// The panel's update line keeps to two lines, so a long failure cannot push the chosen pool out
/// of view; the install tab shows the whole text.
const UPDATE_LINE_CHARS: usize = 40;

const TABS: [(NavTab, &str); 5] = [
    (NavTab::Dashboard, "한눈에"),
    (NavTab::Usage, "사용량"),
    (NavTab::Byok, "BYOK"),
    (NavTab::Remote, "원격 연결"),
    (NavTab::Install, "설치"),
];

pub(crate) fn window_head<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let brand = row![
        text("TeamProxy").size(theme::BODY).font(theme::strong()).color(p.text),
        text(format!("v{APP_VERSION}")).size(theme::SMALL).color(p.text_dim),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let mut tabs = row![];
    for (tab, label) in TABS {
        let current = state.nav_tab == tab;
        let name = text(label).size(theme::BODY);
        let name = container(if current { name.font(theme::strong()) } else { name })
            .padding([0, 14])
            .center_y(theme::APPBAR_HEIGHT);
        // The current tab's line sits on the head's lower edge, as wide as the tab.
        let line = container(space())
            .width(Length::Fill)
            .height(2)
            .style(theme::dot_style(if current { p.accent } else { Color::TRANSPARENT }));
        tabs = tabs.push(
            button(stack![name, container(line).height(Length::Fill).align_y(Alignment::End)])
                .padding(0)
                .style(theme::btn_ghost(mode, current))
                .on_press(Message::SelectNav(tab)),
        );
    }

    let ghost = |label: &'static str| {
        button(text(label).size(theme::SMALL)).padding([8, 10]).style(theme::btn_ghost(mode, false))
    };
    let actions = row![
        ghost(mode.label()).on_press(Message::ToggleTheme),
        // Quitting waits for a running action, so it is offered once that has ended.
        ghost("완전 종료").on_press_maybe(state.busy_action.is_none().then_some(Message::QuitApp)),
    ]
    .spacing(4);

    let head = row![
        container(brand).width(Length::FillPortion(1)),
        tabs,
        container(actions).width(Length::FillPortion(1)).align_x(Alignment::End),
    ]
    .height(theme::APPBAR_HEIGHT)
    .align_y(Alignment::Center);
    column![
        container(head).padding([0, 16]).style(theme::panel_style(mode)),
        rule::horizontal(1).style(theme::divider_style(mode)),
    ]
    .into()
}

/// The chosen pool as the pool list has it: its row and this panel never disagree about what the
/// pool is doing.
fn chosen_overview(state: &AppState) -> Option<&PoolOverview> {
    state.overviews.iter().find(|o| o.pool == state.selected_pool)
}

pub(crate) fn chosen_condition(state: &AppState) -> PoolCondition {
    chosen_overview(state).map_or(PoolCondition::Checking, pool_condition)
}

/// The chosen pool's server state in words, and the colour that goes with it.
fn server_state(state: &AppState) -> (&'static str, Color) {
    let p = theme::palette(state.theme_mode);
    match chosen_condition(state) {
        PoolCondition::Running if state.is_remote_client() => ("원격 연결됨", p.success),
        PoolCondition::Running => ("실행 중", p.success),
        PoolCondition::ConfigError => (CONFIG_ERROR_LABEL, p.warning),
        PoolCondition::RemoteOffline => (REMOTE_OFFLINE_LABEL, p.text_muted),
        PoolCondition::Checking => (CHECKING_LABEL, p.text_muted),
        PoolCondition::Stopped => ("중지됨", p.text_muted),
    }
}

pub(crate) fn side_panel<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode = state.theme_mode;
    // Two fixed slots: something breaking or being repaired never resets the panel below it.
    let sections = column![super::forecast::troubles(state), pool_section(state)];
    let body = scrollable(container(sections).padding(20).width(Length::Fill))
        .id(SIDEBAR_SCROLL_ID)
        .direction(scrollable::Direction::Vertical(
            scrollable::Scrollbar::new().width(4).scroller_width(4).margin(1),
        ))
        .style(theme::scrollable_style(mode))
        .width(Length::Fill)
        .height(Length::Fill);
    let foot = container(column![
        rule::horizontal(1).style(theme::divider_style(mode)),
        container(app_section(state)).padding(iced::Padding::ZERO.top(16).bottom(20)),
    ])
    .padding([0, 20]);
    row![
        rule::vertical(1).style(theme::divider_style(mode)),
        container(column![body, foot]).height(Length::Fill).style(theme::panel_style(mode)),
    ]
    .width(theme::PANEL_WIDTH)
    .height(Length::Fill)
    .into()
}

/// The chosen pool: server state and buttons, the account in use, and the numbers of right now.
fn pool_section<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let d = &state.detail;
    let remote = state.is_remote_client();
    let condition = chosen_condition(state);
    let running = condition == PoolCondition::Running;
    let idle = state.busy_action.is_none();
    let small = |s: String, color| {
        text(s).size(theme::SMALL).color(color).wrapping(Wrapping::WordOrGlyph)
    };
    let action = |label: &'static str, message: Message| {
        button(text(label).size(theme::BODY))
            .padding([7, 12])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(idle.then_some(message))
    };
    let stop = |label: &'static str| action(label, Message::StopServer).style(theme::btn_danger(mode));

    let (label, color) = server_state(state);
    let mut head = column![
        row![
            text(pool_display_label(d.pool)).size(theme::HEADING).font(theme::strong()).color(p.text),
            space::horizontal(),
            container(text(label).size(theme::SMALL).color(color))
                .padding([3, 8])
                .style(theme::badge_style(mode, color)),
        ]
        .align_y(Alignment::Center),
        small(pool_service_caption(d.pool).to_string(), p.text_muted),
    ]
    .spacing(4);
    let place = match (remote, d.pid.filter(|_| running)) {
        (true, _) => None,
        (false, Some(pid)) => Some(format!("포트 {} · PID {pid}", d.port)),
        (false, None) => Some(format!("포트 {}", d.port)),
    };
    if let Some(place) = place {
        head = head.push(small(place, p.text_dim));
    }
    if let Some(url) = &d.remote.client_url {
        head = head.push(small(format!("원격 서버 {url}"), p.text_muted));
        if d.local_running {
            head = head.push(small(format!("이 컴퓨터의 서버도 포트 {}에서 실행 중", d.port), p.text_dim));
        }
    }
    if let Some(notice) = pending_upgrade_notice(running, d.pending_upgrade.as_deref()) {
        head = head.push(small(notice, p.warning));
    }

    // A pool used from another computer still has its own server here to start and stop.
    let servers = match (remote, running, d.local_running) {
        (true, _, true) => row![action("로컬 재시작", Message::RestartServer), stop("로컬 중지")],
        (true, _, false) => row![action("로컬 서버 시작", Message::StartServer)],
        (false, true, _) => row![action("재시작", Message::RestartServer), stop("중지")],
        (false, false, _) => row![action("서버 시작", Message::StartServer)],
    }
    .spacing(8);

    // An account list not read yet, or that cannot be read, is not an empty one.
    let unseen = match chosen_overview(state).map_or(PoolRowState::Loading, pool_row_state) {
        PoolRowState::Loading if d.total == 0 => Some(CHECKING_LABEL),
        PoolRowState::Unknown if d.total == 0 => Some("알 수 없음"),
        _ => None,
    };
    let manual = d.manual_account.is_some();
    let in_use = d.manual_account.as_deref().or(d.active_account.as_deref());
    // Saved accounts are known before the server is asked; the one in use is not.
    let unasked = unseen.is_some() || condition == PoolCondition::Checking;
    let mut current = column![
        small("쓰는 계정".to_string(), p.text_muted),
        text(in_use.unwrap_or(if unasked { "—" } else { "아직 없음" }))
            .size(theme::HEADING)
            .font(theme::strong())
            .color(p.text)
            .wrapping(Wrapping::WordOrGlyph),
        small(
            match condition {
                _ if manual => "직접 골라 고정했습니다",
                PoolCondition::Running => "자동으로 골라 씁니다",
                PoolCondition::ConfigError => "설정 파일을 고치면 저절로 다시 읽습니다",
                PoolCondition::RemoteOffline => "원격 서버가 답하면 다시 보입니다",
                PoolCondition::Checking => CHECKING_HINT,
                PoolCondition::Stopped => "서버를 시작하면 계정을 자동으로 고릅니다",
            }
            .to_string(),
            p.text_dim,
        ),
    ]
    .spacing(3);
    if manual {
        current = current.push(action("자동으로 복귀", Message::UseAuto));
    }

    let fact = |name: &'static str, value: String| {
        row![small(name.to_string(), p.text_muted), space::horizontal(), small(value, p.text)].spacing(12)
    };
    let usable = unseen.map_or_else(|| format!("{} / {}개", d.usable, d.total), str::to_string);
    let mut facts = column![
        fact("쓸 수 있는 계정", usable),
        fact("처리 중인 요청", format!("{}건", d.total_active_requests)),
        fact("CPU", d.host.cpu_percent.map_or("—".to_string(), |c| format!("{c:.0}%"))),
        fact(
            "메모리",
            match d.host.mem_used_pct {
                Some(pct) => format!("{pct:.0}% · {}", d.host.mem_text),
                None => d.host.mem_text.clone(),
            },
        ),
    ]
    .spacing(4);
    if running {
        facts = facts.push(fact("터미널에서 쓰기", format!("{} run", d.pool.cli_name())));
    }
    if let Some(at) = chrono::DateTime::from_timestamp_millis(d.last_updated_ms) {
        let at = at.with_timezone(&chrono::Local).format("%H:%M:%S").to_string();
        facts = facts.push(fact("마지막 확인", at));
    }

    column![
        head,
        servers,
        action("사용량 새로고침", Message::ReloadPool),
        rule::horizontal(1).style(theme::divider_style(mode)),
        current,
        facts,
    ]
    .spacing(14)
    .into()
}

/// What the app itself does: start at login, update itself, add an account.
fn app_section<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let su = &state.self_update;
    let name = |s: &'static str| text(s).size(theme::BODY).color(p.text);
    let switch = |on: bool, message: Option<Message>| {
        toggler(on)
            .size(20)
            .style(theme::switch_style(mode))
            .on_toggle_maybe(message.map(|m| move |_| m.clone()))
    };

    let idle = state.busy_action.is_none();
    let always_on = column![
        row![
            name("로그인 자동 시작"),
            space::horizontal(),
            switch(state.always_on, idle.then_some(Message::ToggleAlwaysOn(!state.always_on))),
        ]
        .align_y(Alignment::Center),
        text("창을 닫아도 트레이에 남아 있습니다").size(theme::SMALL).color(p.text_dim),
    ]
    .spacing(2);

    // A check or install the user started spins next to its (real) status line; the scheduled
    // background one only updates the line.
    let line = truncate_chars(&su.status_line(), UPDATE_LINE_CHARS);
    let status: Element<'a, Message, iced::Theme, R> = if su.pending_auto_update.is_some() {
        text("설정을 저장하는 중…").size(theme::SMALL).color(p.text_dim).into()
    } else if super::busy::user_update_running(su) {
        super::busy::inline(mode, line, theme::SMALL)
    } else if su.auto_update_error.is_some() {
        let now = if su.auto_update { "켜짐" } else { "꺼짐" };
        text(format!("저장 실패 · 현재 {now}")).size(theme::SMALL).color(p.danger).into()
    } else {
        let color = match su.stage {
            UpdateStage::Failed { .. } => p.danger,
            UpdateStage::Ready { .. } => p.success,
            _ => p.text_dim,
        };
        text(line).size(theme::SMALL).color(color).wrapping(Wrapping::WordOrGlyph).into()
    };
    let update = column![
        row![
            name("자동 업데이트"),
            space::horizontal(),
            button(text("확인").size(theme::SMALL))
                .padding([4, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!su.is_busy() && !su.restarting).then_some(Message::CheckForUpdate)),
            switch(su.auto_update, super::install::auto_update_message(state)),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        status,
    ]
    .spacing(2);

    let mut col = column![super::forecast::notice_switches(state), always_on, update].spacing(14);
    if let Some((label, message)) = main_action(state) {
        let label = text(label).size(theme::BODY).font(theme::strong());
        let btn = button(container(label).center_x(Length::Fill).center_y(Length::Fill))
            .width(Length::Fill)
            .height(theme::BUTTON_LARGE)
            .on_press(message);
        // The other tabs have a main button of their own.
        col = col.push(if matches!(state.nav_tab, NavTab::Dashboard | NavTab::Usage) {
            btn.style(theme::btn_primary(mode))
        } else {
            btn.style(theme::btn_secondary(mode))
        });
    }
    col.into()
}

/// The panel's large button: accounts are added here, except to a pool whose accounts live on
/// another computer or whose config file cannot be read.
fn main_action(state: &AppState) -> Option<(&'static str, Message)> {
    let d = &state.detail;
    if state.is_remote_client() {
        (state.nav_tab != NavTab::Remote).then_some(("원격 설정", Message::SelectNav(NavTab::Remote)))
    } else if d.config_error.is_some() && d.accounts.is_empty() {
        None
    } else if d.pool == PoolKind::Gateway {
        Some(("+ 게이트웨이 키 추가", Message::OpenAddAccountModal))
    } else {
        Some(("+ 계정 추가", Message::OpenAddAccountModal))
    }
}

/// The six pools as one line of choices, for the tabs that show one pool's settings.
pub(crate) fn pool_chooser<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let mut pools = row![].spacing(6);
    for ov in &state.overviews {
        let dot = container(space())
            .width(7)
            .height(7)
            .style(theme::dot_style(if ov.running { p.success } else { p.text_dim }));
        pools = pools.push(
            button(
                row![dot, text(pool_display_label(ov.pool)).size(theme::SMALL)]
                    .spacing(7)
                    .align_y(Alignment::Center),
            )
            .padding([6, 10])
            .style(theme::btn_choice(mode, ov.pool == state.selected_pool))
            .on_press(Message::SelectPool(ov.pool)),
        );
    }
    pools.wrap().vertical_spacing(6).into()
}

/// How many of a pool's accounts can be used. A pool still loading, or whose remote is offline,
/// has an unknown account list: never 「계정 없음」.
pub(crate) fn account_count_text(ov: &PoolOverview) -> String {
    match (ov.total, pool_row_state(ov)) {
        (0, PoolRowState::Loading) => CHECKING_LABEL.to_string(),
        (0, PoolRowState::Unknown) => "계정 수를 알 수 없음".to_string(),
        (0, _) => "계정 없음".to_string(),
        (total, _) if ov.usable == total => format!("계정 {total}개"),
        (total, _) => format!("계정 {total}개 중 {}개", ov.usable),
    }
}

/// Korean service line under the pool's name (which provider/CLI this pool serves).
fn pool_service_caption(pool: PoolKind) -> &'static str {
    match pool {
        PoolKind::Anthropic => "클로드 · Claude Code 계정 풀",
        PoolKind::Codex => "코덱스 · ChatGPT Codex 계정 풀",
        PoolKind::Agy => "안티그래비티 · Google 계정 풀",
        PoolKind::Grok => "그록 · xAI 계정 풀",
        PoolKind::Cursor => "커서 · Cursor 에이전트 계정 풀",
        PoolKind::Gateway => "게이트웨이 · OpenRouter 등 API 키 풀",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::UsageSource;

    #[test]
    fn the_main_button_adds_accounts_only_where_this_computer_keeps_them() {
        let mut st = AppState::initial();
        assert!(matches!(main_action(&st), Some((_, Message::OpenAddAccountModal))));
        st.detail.config_error = Some("line 3".to_string());
        assert!(main_action(&st).is_none(), "an unreadable config is not an empty pool");
        st.detail.config_error = None;
        st.detail.remote.client_url = Some("https://host.example".to_string());
        assert!(matches!(main_action(&st), Some((_, Message::SelectNav(NavTab::Remote)))));
        st.nav_tab = NavTab::Remote;
        assert!(main_action(&st).is_none(), "already there");
    }

    #[test]
    fn an_unknown_account_list_is_not_called_empty() {
        let mut st = AppState::initial();
        let ov = &mut st.overviews[0];
        assert_eq!(account_count_text(ov), "확인 중");
        ov.usage.source = UsageSource::RemoteOffline;
        assert_eq!(account_count_text(ov), "계정 수를 알 수 없음");
        ov.usage.source = UsageSource::Live;
        assert_eq!(account_count_text(ov), "계정 없음");
        (ov.usable, ov.total) = (3, 4);
        assert_eq!(account_count_text(ov), "계정 4개 중 3개");
        ov.usable = 4;
        assert_eq!(account_count_text(ov), "계정 4개");
    }
}
