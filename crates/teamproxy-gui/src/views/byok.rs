//! Easy one-click BYOK configuration view with automatic CSPRNG fixed API key generation.

use crate::backend::pool_display_label;
use crate::state::{mask_secret, AppState, Message};
use crate::theme;
use iced::widget::{button, column, container, row, rule, space, text, toggler};
use iced::{Alignment, Element, Length};

pub fn view(state: &AppState) -> Element<'_, Message> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let d = &state.detail;
    let byok = &d.byok;
    let busy = state.busy_action.is_some();

    let header = row![
        column![
            text(format!("{} · BYOK 외부 앱 연결", pool_display_label(d.pool)))
                .size(22)
                .color(p.text),
            text("외부 AI 앱·에디터·브라우저에서 고정 API 키로 이 풀에 연결합니다.")
                .size(13)
                .color(p.text_muted),
        ]
        .spacing(4),
        space::horizontal(),
        if byok.enabled {
            container(text("BYOK 켜짐").size(12).color(p.success))
                .padding([5, 12])
                .style(theme::badge_style(p.success_soft, p.success))
        } else {
            container(text("BYOK 꺼짐 (기본)").size(12).color(p.text_muted))
                .padding([5, 12])
                .style(theme::badge_style(p.card_elevated, p.text_muted))
        },
    ]
    .align_y(Alignment::Center);

    let main_card: Element<'_, Message> = if !byok.enabled {
        let mut col = column![
            text("기본 모드: 일반 CLI 프록시로 동작합니다.")
                .size(16)
                .color(p.text),
            text("외부 AI 앱이나 브라우저 도구에서 고정 API 키로 연결하고 싶을 때만 아래 버튼으로 켜세요. 고정키를 직접 만들 줄 몰라도 안전한 69자 키(byok-...)가 자동으로 생성됩니다.")
                .size(13)
                .color(p.text_muted),
        ]
        .spacing(10);

        if byok.has_key {
            col = col.push(
                container(
                    text("이전에 생성해 둔 고정 API 키가 보존되어 있습니다. 다시 켜면 기존 외부 앱 설정이 깨지지 않고 그대로 이어집니다.")
                        .size(12)
                        .color(p.accent),
                )
                .width(Length::Fill)
                .padding([10, 12])
                .style(theme::badge_style(p.accent_soft, p.accent)),
            );
        }

        col = col.push(
            button(
                text(if byok.has_key {
                    "BYOK 켜기 (보존된 고정키 사용)"
                } else {
                    "BYOK 켜기 (고정키 자동 생성)"
                })
                .size(14),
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

        let openai_base_url = format!("{}/v1", byok.base_url.trim_end_matches('/'));
        let show_openai_url = !matches!(d.pool, teamproxy_core::config::PoolKind::Anthropic);
        let show_anthropic_url = matches!(
            d.pool,
            teamproxy_core::config::PoolKind::Anthropic | teamproxy_core::config::PoolKind::Gateway
        );

        let base_url_box = container(
            row![
                text(&byok.base_url).size(14).color(p.text),
                space::horizontal(),
                button(text("주소 복사").size(12))
                    .padding([6, 12])
                    .style(theme::btn_secondary(mode))
                    .on_press(Message::CopyText(
                        byok.base_url.clone(),
                        "Anthropic BYOK 주소를".to_string(),
                    )),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([10, 14])
        .style(theme::subtle_box_style(mode));

        let openai_url_box = container(
            row![
                text(openai_base_url.clone()).size(14).color(p.text),
                space::horizontal(),
                button(text("주소 복사").size(12))
                    .padding([6, 12])
                    .style(theme::btn_secondary(mode))
                    .on_press(Message::CopyText(
                        openai_base_url.clone(),
                        "OpenAI 호환 BYOK 주소를".to_string(),
                    )),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([10, 14])
        .style(theme::subtle_box_style(mode));

        let key_box = container(
            row![
                text(displayed_key).size(13).color(p.text),
                space::horizontal(),
                button(
                    text(if state.show_byok_key {
                        "숨기기"
                    } else {
                        "보기"
                    })
                    .size(12),
                )
                .padding([6, 10])
                .style(theme::btn_secondary(mode))
                .on_press(Message::ToggleShowByokKey),
                button(text("키 복사").size(12))
                    .padding([6, 12])
                    .style(theme::btn_primary(mode))
                    .on_press(Message::CopyText(
                        byok.api_key.clone(),
                        "BYOK 고정 API 키를".to_string(),
                    )),
                button(text("새 키로 재발급").size(12))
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
            .on_toggle(Message::ToggleByokAllowLocal)
            .text_size(13);

        let stats_row = row![
            stat_tile(mode, "진행 중 (inflight)", byok.inflight.to_string(), p.accent),
            stat_tile(mode, "허용됨 (admitted)", byok.admitted.to_string(), p.success),
            stat_tile(mode, "거부됨 (rejected)", byok.rejected.to_string(), p.warning),
        ]
        .spacing(12);

        let mut card_col = column![
            row![
                text("외부 앱 연결 정보").size(16).color(p.text),
                space::horizontal(),
                button(text("BYOK 끄기").size(12))
                    .padding([6, 14])
                    .style(theme::btn_danger(mode))
                    .on_press_maybe((!busy).then_some(Message::ByokDisable)),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(12);

        if show_openai_url {
            card_col = card_col
                .push(text("OpenAI 호환 Base URL (ChatGPT 앱 · Cursor · VS Code · OpenWebUI 등)").size(12).color(p.text_muted))
                .push(openai_url_box);
        }
        if show_anthropic_url {
            card_col = card_col
                .push(text("Anthropic 호환 Base URL (Claude API 앱 · Claude Code 등)").size(12).color(p.text_muted))
                .push(base_url_box);
        }

        card_col = card_col
            .push(text("고정 API 키 (CSPRNG 69자 안전 키)").size(12).color(p.text_muted))
            .push(key_box)
            .push(rule::horizontal(1).style(theme::divider_style(mode)))
            .push(local_toggle)
            .push(
                text(if d.pool == teamproxy_core::config::PoolKind::Anthropic {
                    "Claude 풀은 BYOK 요청에 Claude Code 마커를 자동 주입하며, 일반 CLI 경로는 바이트 단위로 영향받지 않습니다."
                } else {
                    "이 풀은 본문 변형 없이 원문 그대로 전달하면서 고정 API 키 검증 · CORS · 브라우저 헤더 제거를 적용합니다."
                })
                .size(11)
                .color(p.text_dim),
            )
            .push(rule::horizontal(1).style(theme::divider_style(mode)))
            .push(text("실시간 BYOK 요청 통계").size(13).color(p.text_muted))
            .push(stats_row);

        container(card_col)
            .width(Length::Fill)
            .padding(22)
            .style(theme::card_style(mode))
            .into()
    };

    let guide_card = container(
        column![
            text("연결 방법 안내").size(15).color(p.text),
            text("• OpenAI/Anthropic 호환 앱의 API Base URL에 위 주소를 넣고, API Key에 고정 키를 붙여넣으세요.")
                .size(12)
                .color(p.text_muted),
            text("• 제어면(/teamproxy/*, /teamclaude/*, /v1/oauth/token)은 BYOK 경로에서 원천 차단(404)됩니다.")
                .size(12)
                .color(p.text_muted),
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding(18)
    .style(theme::card_style(mode));

    column![header, main_card, guide_card]
        .spacing(18)
        .width(Length::Fill)
        .into()
}

fn stat_tile<'a>(
    mode: theme::AppThemeMode,
    label: &'a str,
    val: String,
    accent: iced::Color,
) -> Element<'a, Message> {
    let p = theme::palette(mode);
    container(
        column![
            text(label).size(11).color(p.text_muted),
            text(val).size(20).color(accent),
        ]
        .spacing(4),
    )
    .width(Length::Fill)
    .padding(14)
    .style(theme::subtle_box_style(mode))
    .into()
}
