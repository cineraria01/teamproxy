//! Left sidebar (236px): branding, theme toggle, 5 live pool cards, and navigation menu.

use crate::backend::{pool_display_label, APP_VERSION};
use crate::state::{AppState, Message, NavTab};
use crate::theme;
use iced::widget::{button, column, container, row, rule, scrollable, space, text};
use iced::{Alignment, Element, Length};

pub fn view(state: &AppState) -> Element<'_, Message> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);

    let busy = state.busy_action.is_some();
    let header = column![
        row![
            text("TeamProxy").size(20).color(p.text),
            space::horizontal(),
            container(text(format!("v{APP_VERSION}")).size(11).color(p.accent))
                .padding([2, 8])
                .style(theme::badge_style(p.accent_soft, p.accent)),
        ]
        .align_y(Alignment::Center),
        text("6개 풀 통합 로컬 프록시")
            .size(12)
            .color(p.text_muted),
        button(
            row![
                text(mode.label()).size(12),
            ]
            .align_y(Alignment::Center)
        )
        .width(Length::Fill)
        .padding([6, 10])
        .style(theme::btn_secondary(mode))
        .on_press(Message::ToggleTheme),
    ]
    .spacing(8);

    // Prominent one-click Always-On (Autostart + Tray Residency + CLI 6-pool links + Auto-start pools)
    let always_on_badge = if state.always_on {
        container(text("켜짐").size(10).color(p.success))
            .padding([2, 7])
            .style(theme::badge_style(p.success_soft, p.success))
    } else {
        container(text("꺼짐").size(10).color(p.text_dim))
            .padding([2, 7])
            .style(theme::badge_style(p.card_bg, p.text_dim))
    };
    let always_on_btn = if state.always_on {
        button(text("로그인 자동 시작 끄기").size(11))
            .width(Length::Fill)
            .padding([6, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!busy).then_some(Message::ToggleAlwaysOn(false)))
    } else {
        button(text("원클릭 자동 시작 켜기").size(11))
            .width(Length::Fill)
            .padding([6, 10])
            .style(theme::btn_success(mode))
            .on_press_maybe((!busy).then_some(Message::ToggleAlwaysOn(true)))
    };
    let always_on_card = container(
        column![
            row![
                text("항상 켜두기 (트레이 상주)").size(12).color(p.text),
                space::horizontal(),
                always_on_badge,
            ]
            .align_y(Alignment::Center),
            text(if state.always_on {
                "창을 닫아도 상단 메뉴바에서 계속 실행되며 로그인 시 자동 시작됩니다."
            } else {
                "창을 닫아도 트레이에 살아 있습니다. 버튼으로 로그인 자동 시작도 켤 수 있습니다."
            })
            .size(10)
            .color(p.text_muted),
            always_on_btn,
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding(10)
    .style(theme::subtle_box_style(mode));

    let mut pool_list = column![text("AI 풀 선택").size(11).color(p.text_dim)].spacing(6);
    for ov in &state.overviews {
        let selected = ov.pool == state.selected_pool;
        let dot_color = if ov.running { p.success } else { p.text_dim };
        let status_dot = container(space().width(9).height(9))
            .width(9)
            .height(9)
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
                text(pool_display_label(ov.pool)).size(13).color(p.text),
                space::horizontal(),
                text(count_text).size(12).color(if ov.usable > 0 {
                    p.success
                } else {
                    p.text_dim
                }),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            row![
                text(format!("포트 {}", ov.port)).size(11).color(p.text_dim),
                space::horizontal(),
                text(subtitle).size(11).color(if ov.running {
                    p.text_muted
                } else {
                    p.text_dim
                }),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(4);

        pool_list = pool_list.push(
            button(card_body)
                .width(Length::Fill)
                .padding([9, 10])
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

    let mut nav_col = column![text("메뉴").size(11).color(p.text_dim)].spacing(4);
    for (tab, label) in nav_items {
        let selected = state.nav_tab == tab;
        nav_col = nav_col.push(
            button(text(label).size(13))
                .width(Length::Fill)
                .padding([8, 12])
                .style(theme::btn_sidebar_item(mode, selected))
                .on_press(Message::SelectNav(tab)),
        );
    }

    let updated_time = chrono::DateTime::from_timestamp_millis(state.detail.last_updated_ms)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "-".to_string());

    let footer = if let Some(ref busy) = state.busy_action {
        container(text(busy).size(11).color(p.accent))
            .width(Length::Fill)
            .padding([6, 10])
            .style(theme::badge_style(p.accent_soft, p.accent))
    } else {
        container(
            text(format!("2초마다 동기화 · {updated_time}"))
                .size(11)
                .color(p.text_dim),
        )
        .width(Length::Fill)
        .padding([4, 6])
    };

    let quit_btn = button(text("완전 종료").size(11))
        .width(Length::Fill)
        .padding([5, 10])
        .style(theme::btn_secondary(mode))
        .on_press(Message::QuitApp);

    let scroll_body = scrollable(
        column![
            always_on_card,
            rule::horizontal(1).style(theme::divider_style(mode)),
            pool_list,
            rule::horizontal(1).style(theme::divider_style(mode)),
            nav_col,
        ]
        .spacing(8)
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill);

    let content = column![header, scroll_body, footer, quit_btn]
        .spacing(8)
        .padding(12)
        .height(Length::Fill);

    container(content)
        .width(248)
        .height(Length::Fill)
        .style(theme::sidebar_style(mode))
        .into()
}
