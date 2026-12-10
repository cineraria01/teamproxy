//! Left sidebar (236px): branding, theme toggle, 5 live pool cards, and navigation menu.

use crate::backend::{pool_display_label, APP_VERSION};
use crate::state::{AppState, Message, NavTab};
use crate::theme;
use iced::widget::{button, column, container, row, rule, scrollable, space, text};
use iced::{Alignment, Element, Length};
use teamproxy_core::updater::UpdateStage;

pub fn view(state: &AppState) -> Element<'_, Message> {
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
    let auto_update_btn = if su.auto_update {
        button(text("켜짐").size(10))
            .padding([3, 9])
            .style(theme::btn_success(mode))
            .on_press(Message::ToggleAutoUpdate(false))
    } else {
        button(text("꺼짐").size(10))
            .padding([3, 9])
            .style(theme::btn_secondary(mode))
            .on_press(Message::ToggleAutoUpdate(true))
    };
    let check_btn = button(text("확인").size(10))
        .padding([3, 9])
        .style(theme::btn_secondary(mode))
        .on_press_maybe((!su.is_busy() && !su.restarting).then_some(Message::CheckForUpdate));
    let update_status_color = match su.stage {
        UpdateStage::Failed { .. } => p.danger,
        UpdateStage::Ready { .. } => p.success,
        _ => p.text_dim,
    };
    let update_status: String = {
        let line = su.status_line();
        if line.chars().count() > 26 {
            format!("{}…", line.chars().take(25).collect::<String>())
        } else {
            line
        }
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
            text(update_status).size(10).color(update_status_color),
        ]
        .spacing(4),
    )
    .width(Length::Fill)
    .padding([7, 10])
    .style(theme::subtle_box_style(mode));

    let mut pool_list = column![text("AI 풀 선택").size(11).color(p.text_dim)].spacing(4);
    for ov in &state.overviews {
        let selected = ov.pool == state.selected_pool;
        let dot_color = if ov.running { p.success } else { p.text_dim };
        let status_dot = container(space().width(8).height(8))
            .width(8)
            .height(8)
            .style(theme::dot_style(dot_color));

        let count_text = format!("{}/{}", ov.usable, ov.total);
        let raw_subtitle = if ov.running {
            ov.manual_account
                .as_deref()
                .map(|m| format!("수동: {m}"))
                .or_else(|| ov.active_account.clone())
                .unwrap_or_else(|| "실행 중".to_string())
        } else {
            "중지됨".to_string()
        };
        let subtitle: String = if raw_subtitle.chars().count() > 16 {
            let prefix: String = raw_subtitle.chars().take(15).collect();
            format!("{prefix}…")
        } else {
            raw_subtitle
        };

        let card_body = column![
            row![
                status_dot,
                text(pool_display_label(ov.pool)).size(12).color(p.text),
                space::horizontal(),
                text(count_text).size(11).color(if ov.usable > 0 {
                    p.success
                } else {
                    p.text_dim
                }),
            ]
            .spacing(7)
            .align_y(Alignment::Center),
            row![
                text(format!("포트 {}", ov.port)).size(10).color(p.text_dim),
                space::horizontal(),
                text(subtitle).size(10).color(if ov.running {
                    p.text_muted
                } else {
                    p.text_dim
                }),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(2);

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
        (NavTab::Byok, "BYOK 설정"),
        (NavTab::Remote, "원격 연결 (Tailscale)"),
        (NavTab::Install, "설치 · CLI 도구"),
    ];

    let mut nav_col = column![text("메뉴").size(11).color(p.text_dim)].spacing(3);
    for (tab, label) in nav_items {
        let selected = state.nav_tab == tab;
        nav_col = nav_col.push(
            button(text(label).size(12))
                .width(Length::Fill)
                .padding([6, 10])
                .style(theme::btn_sidebar_item(mode, selected))
                .on_press(Message::SelectNav(tab)),
        );
    }

    let updated_time = chrono::DateTime::from_timestamp_millis(state.detail.last_updated_ms)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "-".to_string());

    let footer_row: Element<'_, Message> = if let Some(ref busy) = state.busy_action {
        container(text(busy).size(10).color(p.accent))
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

    // Hide scrollbar track completely in sidebar (all items fit cleanly at 780px;
    // wheel/trackpad still scrolls smoothly if window is resized down to 620px).
    let scroll_body = scrollable(
        column![
            always_on_card,
            auto_update_card,
            rule::horizontal(1).style(theme::divider_style(mode)),
            pool_list,
            rule::horizontal(1).style(theme::divider_style(mode)),
            nav_col,
        ]
        .spacing(7)
        .width(Length::Fill),
    )
    .direction(scrollable::Direction::Vertical(
        scrollable::Scrollbar::hidden(),
    ))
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
