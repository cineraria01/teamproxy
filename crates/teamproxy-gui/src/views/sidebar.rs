//! Left sidebar (244px): branding, theme toggle, navigation menu, six live pool cards, and the
//! always-on / self-update cards.

use crate::backend::{pool_display_label, APP_VERSION};
use crate::state::{pending_upgrade_notice, AppState, Message, NavTab};
use crate::theme;
use crate::views::dashboard::CONFIG_ERROR_LABEL;
use crate::views::usage::{pool_row_state, truncate_chars, PoolRowState};
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, rule, scrollable, space, text};
use iced::{Alignment, Element, Length};
use teamproxy_core::updater::UpdateStage;

/// Stable identifier for targeting the sidebar `Scrollable` in tests and `operation::scrollable`
/// calls (iced 0.14 `Tree::diff` matches state by tree position + `Tag`, not by `Id`).
pub const SIDEBAR_SCROLL_ID: iced::widget::Id = iced::widget::Id::new("teamproxy-sidebar-scroll");

pub fn view(state: &AppState) -> Element<'_, Message> {
    view_with_renderer(state)
}

pub(crate) fn view_with_renderer<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);

    let busy = state.busy_action.is_some();
    let header = column![
        row![
            text("TeamProxy").size(18).color(p.text),
            container(text(format!("v{APP_VERSION}")).size(10).color(p.accent))
                .padding([2, 6])
                .style(theme::badge_style(p.accent_soft, p.accent)),
            space::horizontal(),
            button(text(mode.label()).size(11))
                .padding([3, 8])
                .style(theme::btn_secondary(mode))
                .on_press(Message::ToggleTheme),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
        text("6개 풀 통합 로컬 프록시")
            .size(11)
            .color(p.text_muted),
    ]
    .spacing(4);

    // Compact Always-On card (fits cleanly without pushing nav items off-screen)
    let always_on_btn = if state.always_on {
        button(text("켜짐").size(10))
            .padding([3, 9])
            .style(theme::btn_success(mode))
            .on_press_maybe((!busy).then_some(Message::ToggleAlwaysOn(false)))
    } else {
        button(text("꺼짐").size(10))
            .padding([3, 9])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!busy).then_some(Message::ToggleAlwaysOn(true)))
    };
    let always_on_card = container(
        column![
            row![
                text("로그인 자동 시작").size(11).color(p.text),
                space::horizontal(),
                always_on_btn,
            ]
            .align_y(Alignment::Center),
            text("창을 닫아도 트레이에 상주합니다")
                .size(10)
                .color(p.text_dim),
        ]
        .spacing(4),
    )
    .width(Length::Fill)
    .padding([7, 10])
    .style(theme::subtle_box_style(mode));

    // Compact self-update card: auto-update switch, manual check, one status line.
    let su = &state.self_update;
    let auto_update_btn = super::install::auto_update_toggle(state, true);
    let check_btn = button(text("확인").size(10))
        .padding([3, 9])
        .style(theme::btn_secondary(mode))
        .on_press_maybe((!su.is_busy() && !su.restarting).then_some(Message::CheckForUpdate));
    let update_status_color = match su.stage {
        UpdateStage::Failed { .. } => p.danger,
        UpdateStage::Ready { .. } => p.success,
        _ => p.text_dim,
    };
    let update_status = truncate_chars(&su.status_line(), 26);
    // A check or install the user started spins next to its (real) status line; the scheduled
    // background one only updates the line.
    let update_status_line: Element<'a, Message, iced::Theme, R> =
        if crate::views::busy::user_update_running(su) {
            crate::views::busy::inline(mode, update_status, 10)
        } else if su.auto_update_error.is_some() {
            let msg = if su.auto_update { "저장 실패 · 현재 켜짐" } else { "저장 실패 · 현재 꺼짐" };
            text(msg).size(11).color(p.danger).into()
        } else {
            text(update_status).size(10).color(update_status_color).into()
        };
    let auto_update_card = container(
        column![
            row![
                text("자동 업데이트").size(11).color(p.text),
                space::horizontal(),
                check_btn,
                auto_update_btn,
            ]
            .spacing(4)
            .align_y(Alignment::Center),
            update_status_line,
        ]
        .spacing(4),
    )
    .width(Length::Fill)
    .padding([7, 10])
    .style(theme::subtle_box_style(mode));

    // Pool list: service name + running dot + usable/total on one line, status and the account
    // in use (or the port when stopped) on a quieter second line.
    let mut pool_list = column![section_label(p, "AI 풀", "사용 가능/전체")].spacing(2);
    for ov in &state.overviews {
        let selected = ov.pool == state.selected_pool;
        let dot_color = if ov.running { p.success } else { p.text_dim };
        let status_dot = container(space().width(7).height(7))
            .width(7)
            .height(7)
            .style(theme::dot_style(dot_color));

        let (count_text, count_color) = if ov.total == 0 {
            // A pool still loading or whose remote is offline has an unknown account list.
            let label = match pool_row_state(ov) {
                PoolRowState::Loading => "확인 중",
                PoolRowState::Unknown => "미확인",
                _ => "계정 없음",
            };
            (label.to_string(), p.text_dim)
        } else {
            (
                format!("{}/{}", ov.usable, ov.total),
                if ov.usable > 0 { p.success } else { p.warning },
            )
        };
        let subtitle = if ov.running {
            let account = ov
                .manual_account
                .as_deref()
                .map(|m| format!("수동 · {m}"))
                .or_else(|| ov.active_account.clone());
            match account {
                Some(a) => format!("실행 중 · {}", truncate_chars(&a, 12)),
                None => "실행 중".to_string(),
            }
        } else if ov.config_error.is_some() {
            CONFIG_ERROR_LABEL.to_string()
        } else {
            format!("중지됨 · 포트 {}", ov.port)
        };

        let mut card_body = column![
            row![
                status_dot,
                text(pool_display_label(ov.pool)).size(13).color(p.text),
                space::horizontal(),
                text(count_text).size(11).color(count_color),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            text(subtitle)
                .size(10)
                .color(match (&ov.config_error, ov.running) {
                    (Some(_), _) => p.warning,
                    (None, true) => p.text_muted,
                    (None, false) => p.text_dim,
                }),
        ]
        .spacing(2);
        if let Some(notice) = pending_upgrade_notice(ov.running, ov.pending_upgrade.as_deref()) {
            card_body = card_body.push(
                text(notice)
                    .size(10)
                    .color(p.warning)
                    .wrapping(Wrapping::WordOrGlyph),
            );
        }

        pool_list = pool_list.push(
            button(card_body)
                .width(Length::Fill)
                .padding([6, 10])
                .style(theme::btn_sidebar_item(mode, selected))
                .on_press(Message::SelectPool(ov.pool)),
        );
    }

    let nav_items = [
        (NavTab::Dashboard, "대시보드"),
        (NavTab::Usage, "AI 사용량"),
        (NavTab::Byok, "BYOK 설정"),
        (NavTab::Remote, "원격 연결 (Tailscale)"),
        (NavTab::Install, "설치 · CLI 도구"),
    ];

    let mut nav_col = column![section_label(p, "메뉴", "")].spacing(2);
    for (tab, label) in nav_items {
        let selected = state.nav_tab == tab;
        nav_col = nav_col.push(
            button(text(label).size(13))
                .width(Length::Fill)
                .padding([6, 10])
                .style(theme::btn_sidebar_item(mode, selected))
                .on_press(Message::SelectNav(tab)),
        );
    }

    let updated_time = chrono::DateTime::from_timestamp_millis(state.detail.last_updated_ms)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "-".to_string());

    let footer_row: Element<'a, Message, iced::Theme, R> = if let Some(ref busy) = state.busy_action {
        container(crate::views::busy::inline(mode, busy.as_str(), 10))
            .width(Length::Fill)
            .padding([5, 8])
            .style(theme::badge_style(p.accent_soft, p.accent))
            .into()
    } else {
        row![
            text(format!("동기화 {updated_time}"))
                .size(10)
                .color(p.text_dim),
            space::horizontal(),
            button(text("완전 종료").size(10))
                .padding([4, 9])
                .style(theme::btn_secondary(mode))
                .on_press(Message::QuitApp),
        ]
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into()
    };

    // Everything fits at 780px; at the 620px minimum the settings cards scroll, so a thin
    // scrollbar shows there is more below.
    let scroll_body = scrollable(
        // Navigation first (always in reach), then pools, then the two app settings cards.
        column![
            nav_col,
            rule::horizontal(1).style(theme::divider_style(mode)),
            pool_list,
            rule::horizontal(1).style(theme::divider_style(mode)),
            column![always_on_card, auto_update_card].spacing(6),
        ]
        .spacing(10)
        .width(Length::Fill),
    )
    .id(SIDEBAR_SCROLL_ID)
    .direction(scrollable::Direction::Vertical(
        scrollable::Scrollbar::new().width(4).scroller_width(4).margin(1),
    ))
    .style(theme::scrollable_style(mode))
    .width(Length::Fill)
    .height(Length::Fill);

    let content = column![header, scroll_body, footer_row]
        .spacing(8)
        .padding(12)
        .height(Length::Fill);

    container(content)
        .width(244)
        .height(Length::Fill)
        .style(theme::sidebar_style(mode))
        .into()
}

/// Small dim section heading with an optional right-side hint.
fn section_label<'a, R>(
    p: theme::PaletteColors,
    title: &'a str,
    hint: &'a str,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    row![
        text(title).size(11).color(p.text_dim),
        space::horizontal(),
        text(hint).size(10).color(p.text_dim),
    ]
    .padding([0, 4])
    .align_y(Alignment::Center)
    .into()
}
