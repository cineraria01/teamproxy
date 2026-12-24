//! Unified BYOK view: shared 6-pool master key & HTTP Basic Auth card + per-pool BYOK controls.

use crate::backend::{pool_display_label, REMOTE_BYOK_KEY_HIDDEN_NOTICE};
use crate::state::{mask_secret, AppState, Message};
use crate::theme::{self, UiRenderer};
use crate::views::{heading, page_head, Ui};
use iced::widget::{button, column, container, row, rule, space, text, text_input, toggler};
use iced::{Alignment, Length};
use teamproxy_core::byok::format_byok_base_url;
use teamproxy_core::config::PoolKind;

pub fn view<'a, R: UiRenderer + 'a>(state: &'a AppState) -> Ui<'a, R> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let d = &state.detail;
    let byok = &d.byok;
    let shared = &state.shared_byok;
    let busy = state.busy_action.is_some();

    let shared_card = shared_byok_card(state, mode, busy);
    let off = byok_off_text(shared, state.is_remote_client());

    // The long description gets its own full-width line: in one row with the badge it took the
    // width first and squeezed the badge into one glyph per line.
    let header = column![
        super::sidebar::pool_chooser(state),
        row![
            heading(mode, format!("{} 풀만 따로 정하기", pool_display_label(d.pool))),
            if byok.enabled {
                container(text("BYOK 켜짐").size(theme::SMALL).color(p.success))
                    .padding([5, 12])
                    .style(theme::badge_style(mode, p.success))
            } else {
                container(text(off.badge).size(theme::SMALL).color(p.text_muted))
                    .padding([5, 12])
                    .style(theme::badge_style(mode, p.text_muted))
            },
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        text("처음에는 모두 켜져 있습니다. 풀마다 켜고 끌 수 있고, 이 풀 전용 고정키·키 없는 로컬 접속·실시간 통계를 여기서 봅니다.")
            .size(theme::SMALL)
            .color(p.text_muted),
    ]
    .spacing(8);

    let main_card: Ui<'a, R> = if !byok.enabled {
        let mut col = column![
            heading(mode, off.title),
            text(off.body)
                .size(theme::SMALL)
                .color(p.text_muted),
        ]
        .spacing(10);

        if byok.has_key {
            col = col.push(
                container(
                    text("이전에 생성해 둔 고정 API 키가 보존되어 있습니다. 다시 켜면 기존 외부 앱 설정이 깨지지 않고 그대로 이어집니다.")
                        .size(theme::SMALL)
                        .color(p.text),
                )
                .width(Length::Fill)
                .padding([10, 12])
                .style(theme::badge_style(mode, p.text)),
            );
        }

        col = col.push(
            button(
                text(if byok.has_key {
                    "이 풀 BYOK 켜기 (보존된 고정키 사용)"
                } else {
                    "이 풀 BYOK 켜기 (고정키 자동 생성)"
                })
                .size(theme::BODY),
            )
            .padding([11, 20])
            .style(theme::btn_primary(mode))
            .on_press_maybe((!busy).then_some(Message::ByokEnableAuto)),
        );

        container(col)
            .width(Length::Fill)
            .padding(22)
            .style(theme::card_style(mode))
            .into()
    } else {
        let displayed_key = if state.show_byok_key {
            byok.api_key.clone()
        } else {
            mask_secret(&byok.api_key)
        };

        let unified_base_url = if byok.base_url.trim_end_matches('/').ends_with("/v1") {
            byok.base_url.trim_end_matches('/').to_string()
        } else {
            format!("{}/v1", byok.base_url.trim_end_matches('/'))
        };

        let base_url_box = container(
            row![
                long_value(unified_base_url.clone(), p.text),
                button(text("주소 복사").size(theme::SMALL))
                    .padding([6, 12])
                    .style(theme::btn_secondary(mode))
                    .on_press(Message::CopyText(
                        unified_base_url.clone(),
                        "BYOK 주소를".to_string(),
                    )),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([10, 14])
        .style(theme::subtle_box_style(mode));

        let key_box = container(
            row![
                long_value(displayed_key, p.text),
                button(
                    text(if state.show_byok_key {
                        "숨기기"
                    } else {
                        "보기"
                    })
                    .size(theme::SMALL),
                )
                .padding([6, 10])
                .style(theme::btn_secondary(mode))
                .on_press(Message::ToggleShowByokKey),
                button(text("키 복사").size(theme::SMALL))
                    .padding([6, 12])
                    .style(theme::btn_primary(mode))
                    .on_press_maybe(byok.has_key.then(|| {
                        Message::CopyText(
                            byok.api_key.clone(),
                            "BYOK 고정 API 키를".to_string(),
                        )
                    })),
                button(text("이 풀 키 재발급").size(theme::SMALL))
                    .padding([6, 12])
                    .style(theme::btn_danger(mode))
                    .on_press_maybe((!busy).then_some(Message::RequestByokRotate)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([10, 14])
        .style(theme::subtle_box_style(mode));

        let local_toggle = toggler(byok.allow_local_without_key)
            .label("로컬(127.0.0.1)에서 키 없이 접속 허용 (allowLocalWithoutKey)")
            .on_toggle_maybe((!busy).then_some(Message::ToggleByokAllowLocal))
            .size(20)
            .style(theme::switch_style(mode))
            .text_size(theme::BODY);

        let stats_row = row![
            stat_tile(mode, "진행 중 (inflight)", byok.inflight.to_string(), p.text),
            stat_tile(mode, "허용됨 (admitted)", byok.admitted.to_string(), p.success),
            stat_tile(mode, "거부됨 (rejected)", byok.rejected.to_string(), p.warning),
        ]
        .spacing(12);

        let pool_note = match d.pool {
            PoolKind::Anthropic => "Claude 풀은 BYOK 요청에 Claude Code 마커를 자동 주입하며, 일반 CLI 경로는 바이트 단위로 영향받지 않습니다.",
            PoolKind::Agy => "Antigravity 풀은 /byok/v1internal:* 경로를 자동 정규화해 전달하며, 공통 마스터 키 · Basic Auth를 모두 허용합니다.",
            PoolKind::Codex => "Codex 풀은 /byok/v1/* 경로를 자동 정규화해 전달하며, 일반 CLI 경로와 독립된 BYOK 인증을 적용합니다.",
            PoolKind::Cursor => "Cursor / Build 풀은 /byok/v1/models · /byok/v1/chat/completions OpenAI 호환 경로를 지원합니다.",
            _ => "이 풀은 본문 변형 없이 원문 그대로 전달하면서 공통 마스터 키 · 풀 개별 키 · Basic Auth 검증, CORS, 브라우저 헤더 제거를 적용합니다.",
        };

        let card_col = column![
            row![
                heading(mode, "외부 앱 연결 정보"),
                space::horizontal(),
                button(text("이 풀 BYOK 끄기").size(theme::SMALL))
                    .padding([6, 14])
                    .style(theme::btn_danger(mode))
                    .on_press_maybe((!busy).then_some(Message::ByokDisable)),
            ]
            .align_y(Alignment::Center),
            text("BYOK Base URL (모든 풀 통일 주소 · /byok 및 /byok/v1 자동 호환)")
                .size(theme::SMALL)
                .color(p.text_muted),
            base_url_box,
            text("유효 API 키 (풀 개별 키 우선 · 미설정 시 공통 마스터 키 사용)")
                .size(theme::SMALL)
                .color(p.text_muted),
            key_box,
        ]
        .spacing(12);
        let card_col = if remote_byok_key_hidden(d.remote.client_url.is_some(), &byok.api_key) {
            card_col.push(text(REMOTE_BYOK_KEY_HIDDEN_NOTICE).size(theme::SMALL).color(p.warning))
        } else {
            card_col
        }
        .push(rule::horizontal(1).style(theme::divider_style(mode)))
        .push(local_toggle)
        .push(text(pool_note).size(theme::SMALL).color(p.text_dim))
        .push(rule::horizontal(1).style(theme::divider_style(mode)))
        .push(text("실시간 BYOK 요청 통계").size(theme::SMALL).color(p.text_muted))
        .push(stats_row);

        container(card_col)
            .width(Length::Fill)
            .padding(22)
            .style(theme::card_style(mode))
            .into()
    };

    let guide_card = container(
        column![
            heading(mode, "연결 방법 안내"),
            text(format!(
                "• 6개 풀 모두 http://127.0.0.1:<포트>{}/v1 통일 주소로 연결하며, 공통 마스터 키(x-api-key / Bearer), 풀 개별 키, HTTP Basic Auth(Authorization: Basic) 3종 인증을 모두 지원합니다.",
                shared.prefix.trim_end_matches('/')
            ))
            .size(theme::SMALL)
            .color(p.text_muted),
            text(format!(
                "• 전 풀 기본 BYOK ON · 최소 가용 계정 {}개(minUsableAccounts: {}) · 동시 요청 한도 {}개이며, ~/.config/teamproxy-byok.json 변경 시 서버 재시작 없이 즉시 핫리로드됩니다.",
                shared.min_usable_accounts, shared.min_usable_accounts, shared.max_concurrent
            ))
            .size(theme::SMALL)
            .color(p.text_muted),
            text("• 제어면(/teamproxy/*, /teamclaude/*, /v1/oauth/token)은 BYOK 경로에서 원천 차단(404)됩니다.")
                .size(theme::SMALL)
                .color(p.text_muted),
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding(18)
    .style(theme::card_style(mode));

    let title = page_head(
        mode,
        "BYOK",
        "Claude Code 같은 전용 프로그램이 아닌 다른 AI 앱도 키 하나로 이 풀들을 쓰게 합니다.",
    );
    column![title, shared_card, header, main_card, guide_card]
        .spacing(18)
        .width(Length::Fill)
        .into()
}

const SHARED_BYOK_TOGGLE_LABEL: &str =
    "공용 BYOK 켜기 (끄면 자체 고정 API 키가 있는 개별 풀만 유지되며, 키가 없는 풀은 비활성화됩니다)";

fn shared_byok_card<'a, R: UiRenderer + 'a>(
    state: &'a AppState,
    mode: theme::AppThemeMode,
    busy: bool,
) -> Ui<'a, R> {
    let p = theme::palette(mode);
    let shared = &state.shared_byok;

    let status_badge = if shared.load_error.is_some() {
        container(text("설정 오류").size(theme::SMALL).color(p.danger))
            .padding([5, 11])
            .style(theme::badge_style(mode, p.danger))
    } else if shared.enabled {
        container(text("6개 풀 기본 ON").size(theme::SMALL).color(p.success))
            .padding([5, 11])
            .style(theme::badge_style(mode, p.success))
    } else {
        container(text("공통 BYOK 꺼짐").size(theme::SMALL).color(p.text_muted))
            .padding([5, 11])
            .style(theme::badge_style(mode, p.text_muted))
    };

    let basic_badge = if shared.basic_auth_enabled {
        container(
            // The id itself is shown in the Basic Auth section below.
            text("Basic Auth 활성").size(theme::SMALL).color(p.success),
        )
        .padding([5, 11])
        .style(theme::badge_style(mode, p.success))
    } else {
        container(text("Basic Auth 미설정").size(theme::SMALL).color(p.text_muted))
            .padding([5, 11])
            .style(theme::badge_style(mode, p.text_muted))
    };

    // The state badges get their own row: beside the long description they only got the width it
    // left and wrapped one glyph per line.
    let card_header = column![
        row![
            heading(mode, "여섯 풀이 함께 쓰는 인증"),
            container(text("이 컴퓨터 공용 설정").size(theme::SMALL).color(p.text_muted))
                .padding([3, 9])
                .style(theme::badge_style(mode, p.text_muted)),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        row![status_badge, basic_badge]
            .spacing(8)
            .align_y(Alignment::Center),
        text("이 컴퓨터의 6개 풀이 함께 쓰는 설정입니다 (풀 서버가 여는 파일: 풀 설정의 sharedByokConfig, 없으면 ~/.config/teamproxy-byok.json). 마스터 키 또는 Basic Auth를 한 번 설정하면 재시작 없이 즉시 반영됩니다.")
            .size(theme::SMALL)
            .color(p.text_muted),
    ]
    .spacing(8);

    let enabled_toggle = toggler(shared.enabled)
        .label(SHARED_BYOK_TOGGLE_LABEL)
        .on_toggle_maybe((!busy).then_some(Message::ToggleSharedByokEnabled))
        .size(20)
        .style(theme::switch_style(mode))
        .text_size(theme::BODY);

    let displayed_master = if state.show_shared_byok_key {
        shared.api_key.clone()
    } else {
        mask_secret(&shared.api_key)
    };

    let master_key_box = container(
        row![
            long_value(displayed_master, p.text),
            button(
                text(if state.show_shared_byok_key {
                    "숨기기"
                } else {
                    "보기"
                })
                .size(theme::SMALL),
            )
            .padding([6, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(shared.has_key.then_some(Message::ToggleShowSharedByokKey)),
            button(text("키 복사").size(theme::SMALL))
                .padding([6, 12])
                .style(theme::btn_secondary(mode))
                .on_press_maybe(shared.has_key.then(|| {
                    Message::CopyText(
                        shared.api_key.clone(),
                        "전 풀 공통 BYOK 마스터 키를".to_string(),
                    )
                })),
            button(text("재발급").size(theme::SMALL))
                .padding([6, 12])
                .style(theme::btn_danger(mode))
                .on_press_maybe((!busy).then_some(Message::RequestSharedByokRotate)),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding([10, 14])
    .style(theme::subtle_box_style(mode));

    let mut auth_header = row![
        text("Basic Auth (아이디 · 비밀번호)")
            .size(theme::BODY)
            .color(p.text),
        space::horizontal(),
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    if shared.basic_auth_enabled {
        auth_header = auth_header.push(
            container(
                text(format!("아이디: {}", shared.username))
                    .size(theme::SMALL)
                    .color(p.success)
                    .wrapping(text::Wrapping::WordOrGlyph),
            )
            .padding([4, 10])
            // A long id wraps to several lines; a pill radius would clip its corners.
            .style(theme::alert_box_style(mode, p.success)),
        );
    }

    let auth_controls = column![
        row![
            text_input("아이디", &state.shared_auth_user_input)
                .padding(9)
                .style(theme::input_style(mode))
                .on_input(Message::SharedByokUserChanged)
                .on_submit_maybe((!busy).then_some(Message::SubmitSharedByokAuth)),
            text_input("비밀번호 입력", &state.shared_auth_pass_input)
                .secure(true)
                .padding(9)
                .style(theme::input_style(mode))
                .on_input(Message::SharedByokPasswordChanged)
                .on_submit_maybe((!busy).then_some(Message::SubmitSharedByokAuth)),
        ].spacing(8),
        row![
            button(text("인증 저장").size(theme::SMALL))
                .padding([9, 16])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then_some(Message::SubmitSharedByokAuth)),
            button(text("인증 해제").size(theme::SMALL))
                .padding([9, 14])
                .style(theme::btn_danger(mode))
                .on_press_maybe(
                    (!busy && shared.basic_auth_enabled).then_some(Message::ClearSharedByokAuth),
                ),
        ].spacing(8),
    ].spacing(8);

    let mut urls_col = column![].spacing(6);
    for pool in PoolKind::ALL {
        let port = state
            .overviews
            .iter()
            .find(|o| o.pool == pool)
            .map(|o| o.port)
            .unwrap_or_else(|| pool.default_port());
        let url = format_byok_base_url(port, &shared.prefix);
        let pool_label = format!("{} (:{port})", pool_display_label(pool));
        let copy_label = format!("{} BYOK 주소를", pool_display_label(pool));
        urls_col = urls_col.push(
            container(
                row![
                    text(pool_label).size(theme::SMALL).color(p.text_muted).width(160),
                    long_value(url.clone(), p.text),
                    button(text("복사").size(theme::SMALL))
                        .padding([5, 12])
                        .style(theme::btn_secondary(mode))
                        .on_press(Message::CopyText(url, copy_label)),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([7, 12])
            .style(theme::subtle_box_style(mode)),
        );
    }

    let mut card_col = column![card_header].spacing(11);
    if let Some(err_text) = shared_byok_load_error_notice(shared) {
        card_col = card_col.push(
            container(
                text(err_text)
                    .size(theme::SMALL)
                    .color(p.danger)
                    .wrapping(text::Wrapping::WordOrGlyph),
            )
            .width(Length::Fill)
            .padding([10, 14])
            .style(theme::alert_box_style(mode, p.danger)),
        );
    }
    card_col = card_col
        .push(enabled_toggle)
        .push(rule::horizontal(1).style(theme::divider_style(mode)))
        .push(
            text("공통 마스터 키 (6개 풀 공용 · x-api-key / Authorization: Bearer)")
                .size(theme::SMALL)
                .color(p.text_muted),
        )
        .push(master_key_box)
        .push(rule::horizontal(1).style(theme::divider_style(mode)))
        .push(auth_header)
        .push(
            text("비밀번호는 해시로 저장합니다. 저장에 실패하면 입력한 내용을 유지합니다.")
                .size(theme::SMALL)
                .color(p.text_dim),
        )
        .push(auth_controls)
        .push(rule::horizontal(1).style(theme::divider_style(mode)))
        .push(
            text("6개 풀 통일 접속 주소 (http://127.0.0.1:3456~3461/byok/v1)")
                .size(theme::SMALL)
                .color(p.text_muted),
        )
        .push(urls_col);

    container(card_col)
    .width(Length::Fill)
    .padding(22)
    .style(theme::card_style(mode))
    .into()
}

struct ByokOffText {
    badge: &'static str,
    title: &'static str,
    body: &'static str,
}

/// Why the shown pool's BYOK is off, from what this computer knows: a pool follows the shared
/// switch unless it says otherwise, and a relay pool follows its remote server alone.
fn byok_off_text(shared: &crate::backend::SharedByokViewState, remote_client: bool) -> ByokOffText {
    if remote_client {
        return ByokOffText {
            badge: "원격에서 꺼짐",
            title: "원격 서버에서 이 풀의 BYOK가 꺼져 있습니다.",
            body: "이 풀은 원격 서버의 BYOK 설정을 따릅니다. 아래에서 켜면 원격 서버의 설정이 바뀝니다.",
        };
    }
    if shared_byok_load_error_notice(shared).is_some() {
        return ByokOffText {
            badge: "BYOK 꺼짐",
            title: "이 풀의 BYOK가 꺼져 있습니다.",
            body: "공용 BYOK 설정을 쓸 수 없어(위 카드의 오류) 전용 고정키로 따로 켠 풀만 동작합니다. 위 오류를 먼저 고치세요.",
        };
    }
    if !shared.enabled {
        return ByokOffText {
            badge: "공통 BYOK 꺼짐",
            title: "이 풀의 BYOK가 꺼져 있습니다.",
            body: "전 풀 공통 BYOK가 꺼져 있어 전용 고정키로 따로 켠 풀만 동작합니다. 위 카드에서 공통 BYOK를 켜거나, 아래에서 이 풀만 켜세요.",
        };
    }
    ByokOffText {
        badge: "이 풀 개별 꺼짐",
        title: "이 풀은 개별적으로 BYOK가 꺼져 있습니다.",
        body: "전 풀 공통 BYOK는 기본 켜짐 상태이며, 이 풀만 개별적으로 꺼 둔 상태입니다. 다시 켜면 공통 마스터 키 또는 이 풀 전용 고정키(69자 CSPRNG)로 외부 AI 앱에서 바로 연결할 수 있습니다.",
    }
}

fn shared_byok_load_error_notice(shared: &crate::backend::SharedByokViewState) -> Option<&str> {
    shared.load_error.as_deref().filter(|s| !s.trim().is_empty())
}

/// A key or URL beside buttons: fills only the width the buttons leave and wraps there (mid-token
/// too, keys have no spaces) instead of pushing the buttons out.
fn long_value<'a, R: UiRenderer + 'a>(value: String, color: iced::Color) -> Ui<'a, R> {
    text(value)
        .size(theme::BODY)
        .color(color)
        .width(Length::Fill)
        .wrapping(text::Wrapping::WordOrGlyph)
        .into()
}

/// A pool relaying to a remote host never receives that host's plaintext BYOK key: say where to
/// read it instead of showing an empty key.
fn remote_byok_key_hidden(remote_client: bool, api_key: &str) -> bool {
    remote_client && api_key.trim().is_empty()
}

fn stat_tile<'a, R: UiRenderer + 'a>(
    mode: theme::AppThemeMode,
    label: &'a str,
    val: String,
    accent: iced::Color,
) -> Ui<'a, R> {
    let p = theme::palette(mode);
    container(
        column![
            text(label).size(theme::SMALL).color(p.text_muted),
            text(val).size(theme::TITLE).color(accent),
        ]
        .spacing(4),
    )
    .width(Length::Fill)
    .padding(14)
    .style(theme::subtle_box_style(mode))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_remote_key_notice_only_for_a_relay_without_the_key() {
        assert!(remote_byok_key_hidden(true, ""));
        assert!(remote_byok_key_hidden(true, "  "));
        assert!(!remote_byok_key_hidden(true, "byok-abc"));
        assert!(!remote_byok_key_hidden(false, ""));
        // The notice is the exact text the CLI shows for the same answer.
        assert!(REMOTE_BYOK_KEY_HIDDEN_NOTICE.contains("'byok status'"));
    }

    #[test]
    fn byok_view_renders_for_a_relay_pool_with_a_hidden_key() {
        let mut st = AppState::initial();
        st.detail.byok.enabled = true;
        st.detail.byok.has_key = true;
        st.detail.byok.api_key = String::new();
        st.detail.remote.client_url = Some("https://host.ts.net:8444".to_string());
        let _ = view::<iced::Renderer>(&st);
    }

    /// Only with the shared BYOK on is "this pool was turned off by itself" true.
    #[test]
    fn a_pool_that_is_off_names_the_switch_that_turned_it_off() {
        let mut shared = AppState::initial().shared_byok;
        shared.enabled = true;
        let own = byok_off_text(&shared, false);
        assert!(own.badge.contains("개별") && own.body.contains("이 풀만 개별적으로 꺼 둔"));

        shared.enabled = false;
        let off = byok_off_text(&shared, false);
        assert!(off.body.contains("공통 BYOK가 꺼져 있어"), "{}", off.body);

        shared.load_error = Some("expected value".into());
        let unreadable = byok_off_text(&shared, false);
        assert!(unreadable.body.contains("공용 BYOK 설정을 쓸 수 없어"), "{}", unreadable.body);

        shared.load_error = None;
        shared.enabled = true;
        let remote = byok_off_text(&shared, true);
        assert!(remote.body.contains("원격 서버"), "{}", remote.body);

        for text in [&off, &unreadable, &remote] {
            for part in [text.badge, text.title, text.body] {
                assert!(!part.contains("개별") && !part.contains("기본 켜짐"), "{part}");
            }
        }
    }

    #[test]
    fn shared_byok_card_surfaces_load_error_banner() {
        let mut st = AppState::initial();
        assert_eq!(shared_byok_load_error_notice(&st.shared_byok), None);
        st.shared_byok.enabled = false;
        st.shared_byok.load_error = Some("공용 BYOK 설정 파일을 읽지 못했습니다: expected value".into());
        assert!(shared_byok_load_error_notice(&st.shared_byok)
            .is_some_and(|s| s.contains("읽지 못했습니다")));
        let _ = view::<iced::Renderer>(&st);
    }

    #[test]
    fn shared_byok_toggle_label_describes_per_pool_key_requirement_when_off() {
        assert!(
            SHARED_BYOK_TOGGLE_LABEL.contains("고정 API 키"),
            "toggle label must state that only pools with their own fixed API key stay active: {SHARED_BYOK_TOGGLE_LABEL}"
        );
        assert!(
            SHARED_BYOK_TOGGLE_LABEL.contains("비활성화"),
            "toggle label must state that pools without their own key are disabled: {SHARED_BYOK_TOGGLE_LABEL}"
        );
    }
}
