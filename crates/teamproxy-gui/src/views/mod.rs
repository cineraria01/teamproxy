//! Root view composition for TeamProxy GUI.

pub mod byok;
pub mod dashboard;
pub mod gemini_mcp;
pub mod ime_input;
pub mod install;
pub mod modals;
pub mod remote;
pub mod sidebar;
pub mod usage;

use crate::state::{AppState, Message, NavTab};
use crate::theme;
use iced::widget::{column, container, row, scrollable, stack};
use iced::{Alignment, Element, Length};

pub fn view(state: &AppState) -> Element<'_, Message> {
    let mode = state.theme_mode;

    let main_content: Element<'_, Message> = match state.nav_tab {
        NavTab::Dashboard => dashboard::view(state),
        NavTab::Usage => usage::view(state),
        NavTab::Byok => byok::view(state),
        NavTab::Remote => remote::view(state),
        NavTab::Install => install::view(state),
    };

    let main_scroll = scrollable(container(main_content).padding(24).width(Length::Fill))
        .direction(scrollable::Direction::Vertical(
            scrollable::Scrollbar::new()
                .width(5)
                .scroller_width(5)
                .margin(2),
        ))
        .style(theme::scrollable_style(mode))
        .width(Length::Fill)
        .height(Length::Fill);
    // "새 버전이 준비되었습니다" banner pinned at the top of the main area (does not scroll).
    let main_column = match install::update_banner(state) {
        Some(banner) => column![banner, main_scroll],
        None => column![main_scroll],
    };
    let main_pane = container(main_column.width(Length::Fill).height(Length::Fill))
    .width(Length::Fill)
    .height(Length::Fill)
    .style(theme::app_bg_style(mode));

    let base_layout: Element<'_, Message> = row![sidebar::view(state), main_pane]
        .width(Length::Fill)
        .height(Length::Fill)
        .into();

    let mut layers: Vec<Element<'_, Message>> = vec![base_layout];

    if let Some(ref toast) = state.toast {
        let toast_overlay = container(modals::toast_banner(mode, toast))
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(20)
            .align_x(Alignment::End)
            .align_y(Alignment::End);
        layers.push(toast_overlay.into());
    }

    if let Some(ref modal) = state.add_modal {
        layers.push(modals::add_account_modal(state, modal));
    }

    if let Some(ref confirm) = state.confirm_modal {
        layers.push(modals::confirm_modal(mode, confirm));
    }

    stack(layers)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
