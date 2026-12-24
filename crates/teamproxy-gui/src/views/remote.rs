//! Remote Tailscale serve & remote pool client connection view.

use crate::backend::pool_display_label;
use crate::state::{mask_secret, AppState, Message};
use crate::theme::{self, UiRenderer};
use crate::views::{heading, page_head, Ui};
use iced::widget::{button, column, container, row, rule, space, text, text_input};
use iced::{Alignment, Length};
use teamproxy_core::config::PoolKind;

/// Shown while sharing is on and `allowLogins` is empty: the server then refuses every remote
/// request (403).
pub const ALLOW_LOGINS_EMPTY_TEXT: &str =
    "허용 Tailscale 로그인: 미설정 (모든 원격 요청이 403 차단됨 — 허용 로그인을 추가하세요)";

/// Shown while sharing is off and `allowLogins` is empty: nothing is served remotely, so there is
/// nothing being blocked; turning sharing on registers this machine's login.
pub const ALLOW_LOGINS_EMPTY_OFF_TEXT: &str =
    "허용 Tailscale 로그인: 미설정 (공유를 켜면 이 컴퓨터의 Tailscale 로그인이 자동 등록됩니다)";

/// The allow-list header text and whether it is a warning: the 403 warning only applies while
/// sharing is on (`enabled`) with an empty list.
fn allow_logins_header(enabled: bool, count: usize) -> (String, bool) {
    match (count, enabled) {
        (0, true) => (ALLOW_LOGINS_EMPTY_TEXT.to_string(), true),
        (0, false) => (ALLOW_LOGINS_EMPTY_OFF_TEXT.to_string(), false),
        (n, _) => (format!("허용 Tailscale 로그인 ({n}개)"), false),
    }
}

pub fn view<'a, R: UiRenderer + 'a>(state: &'a AppState) -> Ui<'a, R> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let d = &state.detail;
    let rem = &d.remote;
    let busy = state.busy_action.is_some();

    let header = page_head(
        mode,
        "원격 연결",
        "Tailscale로 이 컴퓨터의 풀을 다른 컴퓨터와 안전하게 함께 쓰거나, 다른 컴퓨터의 풀을 빌려 씁니다.",
    );
    let pool_row = row![
        heading(mode, format!("{} 풀", pool_display_label(d.pool))),
        if rem.enabled {
            container(text(format!("공유 켜짐 (HTTPS :{})", rem.port)).size(theme::SMALL).color(p.success))
                .padding([5, 12])
                .style(theme::badge_style(mode, p.success))
        } else {
            container(text("공유 꺼짐").size(theme::SMALL).color(p.text_muted))
                .padding([5, 12])
                .style(theme::badge_style(mode, p.text_muted))
        },
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    // ── Host sharing card ────────────────────────────────────────────────
    let displayed_token = if state.show_remote_token {
        rem.token.clone()
    } else {
        mask_secret(&rem.token)
    };
    // The server answers only the Tailscale logins listed here; an empty list blocks everyone
    // while sharing is on.
    let (header_text, header_warn) = allow_logins_header(rem.enabled, rem.allow_logins.len());
    let logins_header: Ui<'a, R> = if header_warn {
        container(text(header_text).size(theme::SMALL).color(p.warning))
            .width(Length::Fill)
            .padding([8, 12])
            .style(theme::alert_box_style(mode, p.warning))
            .into()
    } else {
        text(header_text).size(theme::SMALL).color(p.text_muted).into()
    };
    let mut logins_col = column![logins_header].spacing(6);
    for login in &rem.allow_logins {
        logins_col = logins_col.push(
            container(
                row![
                    text(login).size(theme::SMALL).color(p.text),
                    space::horizontal(),
                    button(text("삭제").size(theme::SMALL))
                        .padding([5, 10])
                        .style(theme::btn_danger(mode))
                        .on_press_maybe(
                            (!busy).then(|| Message::RemoveRemoteAllowLogin(login.clone())),
                        ),
                ]
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([6, 12])
            .style(theme::subtle_box_style(mode)),
        );
    }
    logins_col = logins_col.push(
        row![
            text_input("예: user@example.com", &state.remote_allow_login_input)
                .padding(9)
                .style(theme::input_style(mode))
                .on_input(Message::RemoteAllowLoginChanged)
                .on_submit_maybe((!busy).then_some(Message::SubmitRemoteAllowLogin)),
            button(text("추가").size(theme::SMALL))
                .padding([9, 16])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then_some(Message::SubmitRemoteAllowLogin)),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    );
    logins_col = logins_col.push(
        text("원격 공유를 켤 때 목록이 비어 있으면 이 컴퓨터의 Tailscale 로그인이 자동으로 등록됩니다.")
            .size(theme::SMALL)
            .color(p.text_dim),
    );

    let host_card = container(
        column![
            row![
                heading(mode, "이 컴퓨터의 풀 공유 (Tailscale Serve)"),
                space::horizontal(),
                if rem.enabled {
                    button(text("원격 공유 끄기").size(theme::SMALL))
                        .padding([6, 14])
                        .style(theme::btn_danger(mode))
                        .on_press_maybe((!busy).then_some(Message::ToggleRemoteEnabled(false)))
                } else {
                    button(text("원격 공유 켜기").size(theme::SMALL))
                        .padding([6, 14])
                        .style(theme::btn_primary(mode))
                        .on_press_maybe((!busy).then_some(Message::ToggleRemoteEnabled(true)))
                },
            ]
            .align_y(Alignment::Center),
            text(format!(
                "HTTPS 포트: {}  →  로컬 http://127.0.0.1:{}",
                rem.port, d.port
            ))
            .size(theme::SMALL)
            .color(p.text_muted),
            logins_col,
            text("원격 접속 토큰").size(theme::SMALL).color(p.text_muted),
            container(
                row![
                    text(displayed_token).size(theme::SMALL).color(p.text)
                        .width(Length::Fill).wrapping(text::Wrapping::WordOrGlyph),
                    button(
                        text(if state.show_remote_token {
                            "숨기기"
                        } else {
                            "보기"
                        })
                        .size(theme::SMALL),
                    )
                    .padding([6, 10])
                    .style(theme::btn_secondary(mode))
                    .on_press_maybe(rem.has_token.then_some(Message::ToggleShowRemoteToken)),
                    button(text("복사").size(theme::SMALL))
                        .padding([6, 12])
                        .style(theme::btn_secondary(mode))
                        .on_press_maybe(rem.has_token.then(|| {
                            Message::CopyText(rem.token.clone(), "원격 토큰을".to_string())
                        })),
                    button(text("토큰 재발급").size(theme::SMALL))
                        .padding([6, 12])
                        .style(theme::btn_danger(mode))
                        .on_press_maybe((!busy).then_some(Message::RequestRemoteRotateToken)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([10, 14])
            .style(theme::subtle_box_style(mode)),
        ]
        .spacing(10),
    )
    .width(Length::Fill)
    .padding(20)
    .style(theme::card_style(mode));

    // ── Client mode card ─────────────────────────────────────────────────
    let client_card: Ui<'a, R> = if d.pool == PoolKind::Cursor {
        container(
            column![
                heading(mode, "다른 컴퓨터의 풀에 연결"),
                text("Cursor / Build 풀은 로컬 전용(h2c)이므로 원격 클라이언트 모드를 지원하지 않습니다.")
                    .size(theme::SMALL)
                    .color(p.text_muted),
            ]
            .spacing(8),
        )
        .width(Length::Fill)
        .padding(20)
        .style(theme::card_style(mode))
        .into()
    } else if let Some(ref connected_url) = rem.client_url {
        container(
            column![
                row![
                    heading(mode, "원격 풀에 연결됨"),
                    space::horizontal(),
                    button(text("연결 해제").size(theme::SMALL))
                        .padding([6, 14])
                        .style(theme::btn_danger(mode))
                        .on_press_maybe((!busy).then_some(Message::DisconnectRemoteClient)),
                ]
                .align_y(Alignment::Center),
                container(text(connected_url).size(theme::BODY).color(p.success))
                    .width(Length::Fill)
                    .padding([10, 14])
                    .style(theme::subtle_box_style(mode)),
                text("이 컴퓨터에서 CLI를 실행하면 자동으로 위 원격 풀을 통해 요청이 전달됩니다.")
                    .size(theme::SMALL)
                    .color(p.text_muted),
            ]
            .spacing(10),
        )
        .width(Length::Fill)
        .padding(20)
        .style(theme::card_style(mode))
        .into()
    } else {
        container(
            column![
                heading(mode, "다른 컴퓨터의 원격 풀에 연결 (remote use)"),
                text("로컬 계정이 없는 빈 풀에서 호스트의 Tailscale HTTPS 주소와 원격 토큰을 입력하면 바로 연결됩니다.")
                    .size(theme::SMALL)
                    .color(p.text_muted),
                rule::horizontal(1).style(theme::divider_style(mode)),
                text("원격 풀 주소 (URL)").size(theme::SMALL).color(p.text_muted),
                text_input(
                    &format!("예: https://my-mac.tail1234.ts.net:{}", state.selected_pool.default_remote_port()),
                    &state.remote_client_url_input,
                )
                    .padding(10)
                    .style(theme::input_style(mode))
                    .on_input(Message::RemoteClientUrlChanged)
                    .on_submit_maybe((!busy).then_some(Message::SubmitRemoteClientConnect)),
                text("원격 접속 토큰").size(theme::SMALL).color(p.text_muted),
                text_input("호스트에서 복사한 원격 토큰 입력", &state.remote_client_token_input)
                    .secure(true)
                    .padding(10)
                    .style(theme::input_style(mode))
                    .on_input(Message::RemoteClientTokenChanged)
                    .on_submit_maybe((!busy).then_some(Message::SubmitRemoteClientConnect)),
                row![
                    button(text("원격 풀 연결").size(theme::SMALL))
                        .padding([9, 18])
                        .style(theme::btn_secondary(mode))
                        .on_press_maybe((!busy).then_some(Message::SubmitRemoteClientConnect)),
                ],
            ]
            .spacing(10),
        )
        .width(Length::Fill)
        .padding(20)
        .style(theme::card_style(mode))
        .into()
    };

    column![header, super::sidebar::pool_chooser(state), pool_row, host_card, client_card]
        .spacing(18)
        .width(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_allow_list_is_shown_as_blocking_not_unrestricted() {
        assert!(ALLOW_LOGINS_EMPTY_TEXT.contains("미설정"));
        assert!(ALLOW_LOGINS_EMPTY_TEXT.contains("403"));
        assert!(!ALLOW_LOGINS_EMPTY_TEXT.contains("제한 없음"));
    }

    #[test]
    fn the_403_warning_shows_only_while_sharing_is_on() {
        // On + empty: every remote request is refused — a warning.
        assert_eq!(allow_logins_header(true, 0), (ALLOW_LOGINS_EMPTY_TEXT.to_string(), true));
        // Off + empty: nothing is served, nothing is blocked — no 403 warning.
        let (off_text, off_warn) = allow_logins_header(false, 0);
        assert!(!off_warn);
        assert!(!off_text.contains("403"), "{off_text}");
        assert!(off_text.contains("미설정"));
        // A listed login: a plain count either way.
        assert_eq!(allow_logins_header(true, 2), ("허용 Tailscale 로그인 (2개)".to_string(), false));
        assert_eq!(allow_logins_header(false, 1), ("허용 Tailscale 로그인 (1개)".to_string(), false));
    }
}
