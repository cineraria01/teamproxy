//! Codex screen "ChatGPT Dot 연동" card: checkbox toggle switching `teamcodex` exclusively onto
//! ChatGPT Dot over OpenAI's official Secure MCP Tunnel (`tunnel-client` + MCP Events), inline
//! tunnel/key configuration, live subscription & 7-day expiry readout, and one-click bootstrap
//! prompt copy.

use crate::state::{CodexDotUi, Message};
use crate::theme::{self, AppThemeMode};
use crate::views::busy;
use crate::views::ime_input::ime_input;
use iced::widget::text::Wrapping;
use iced::widget::{button, checkbox, column, container, row, rule, space, text, text_input};
use iced::{Alignment, Element, Length};
use teamproxy_core::dot_bridge::{
    allowed_efforts_for, BOOTSTRAP_PROMPT_KO, CHATGPT_CONNECTORS_URL, DOT_MODELS,
    PLATFORM_API_KEYS_URL, PLATFORM_TUNNELS_URL, TUNNEL_CLIENT_RELEASES_URL,
};

const INTRO: &str = "체크하면 일반 ChatGPT Codex 계정·API를 일절 사용하지 않고, OpenAI 공식 Secure MCP Tunnel을 통해 개인 ChatGPT Dot 대화로 모든 teamcodex 요청과 로컬 도구 호출을 처리합니다.";

pub(crate) fn card<'a, R>(
    mode: AppThemeMode,
    ui: &'a CodexDotUi,
    app_busy: bool,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    let controls_enabled = !app_busy && !ui.saving;
    let enabled = ui.is_enabled();

    let (badge_label, badge_fg, badge_bg) = if enabled {
        ("켜짐 · 일반 Codex 미사용", p.success, p.success_soft)
    } else {
        ("꺼짐 · 기존 Codex 풀 사용", p.text_muted, p.card_elevated)
    };
    let mode_badge = container(text(badge_label).size(12).color(badge_fg))
        .padding([4, 10])
        .style(theme::badge_style(badge_bg, badge_fg));

    let refresh_btn: Element<'a, Message, iced::Theme, R> = if ui.reading && ui.status.is_some() {
        button(busy::inline(mode, "확인 중…", 12))
            .padding([6, 12])
            .style(theme::btn_secondary(mode))
            .into()
    } else {
        button(text("상태 새로고침").size(12))
            .padding([6, 12])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(controls_enabled.then_some(Message::CodexDotRefresh))
            .into()
    };

    let header_row = row![
        text("ChatGPT Dot 연동").size(17).color(p.text),
        mode_badge,
        space::horizontal(),
        refresh_btn,
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    let toggle_box = container(
        column![
            checkbox(enabled)
                .label("ChatGPT Dot 연동 사용 (체크 시 Codex 계정 풀을 쓰지 않고 Dot으로만 동작)")
                .on_toggle_maybe(controls_enabled.then_some(Message::CodexDotToggle))
                .text_size(14),
            text(if enabled {
                "현재 모든 teamcodex / codex 요청이 ChatGPT Dot 브리지로 전달됩니다. Dot 미준비 시에도 일반 Codex로 몰래 우회하지 않습니다."
            } else {
                "현재 기존 ChatGPT Codex OAuth 계정 풀을 사용 중입니다. 위 항목을 체크하면 즉시 Dot 연동 모드로 전환됩니다."
            })
            .size(12)
            .color(if enabled { p.success } else { p.text_muted })
            .wrapping(Wrapping::WordOrGlyph),
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding(14)
    .style(theme::subtle_box_style(mode));

    let status_section: Element<'a, Message, iced::Theme, R> = match &ui.status {
        None => busy::inline(mode, "Dot 연동 상태 읽는 중…", 13),
        Some(snap) => {
            let (ready_line, ready_color) = if !snap.enabled {
                (
                    "연동 상태: 꺼짐 (체크하면 즉시 활성화됩니다)".to_string(),
                    p.text_muted,
                )
            } else if snap.ready {
                (
                    format!(
                        "연동 상태: 준비 완료 · 활성 이벤트 구독 {}개{}",
                        snap.active_subscriptions,
                        snap.subscription_refresh_before
                            .as_deref()
                            .map(|t| format!(" (갱신 기한: {t})"))
                            .unwrap_or_default()
                    ),
                    p.success,
                )
            } else {
                (
                    format!(
                        "연동 대기: {}",
                        snap.not_ready_reason_ko
                            .as_deref()
                            .unwrap_or("설정 또는 Dot 구독 확인이 필요합니다.")
                    ),
                    p.warning,
                )
            };

            let tunnel_line = match (&snap.tunnel_client_path, snap.tunnel_pid) {
                (Some(path), Some(pid)) => format!("공식 tunnel-client: 실행 중 (PID {pid}) · {path}"),
                (Some(path), None) => format!("공식 tunnel-client: 설치됨 (대기 중) · {path}"),
                (None, _) => "공식 tunnel-client: 미설치 (PATH 또는 ~/.local/bin에 설치 필요)".to_string(),
            };
            let tunnel_color = if snap.tunnel_running {
                p.success
            } else if snap.tunnel_client_installed {
                p.text_muted
            } else {
                p.warning
            };

            let sub_line = format!(
                "MCP Events 구독: 활성 {}개 · 진행 중 턴 {}건 · 소유자 핀: {}",
                snap.active_subscriptions,
                snap.outstanding_turns.len(),
                snap.owner_subject_prefix
                    .as_deref()
                    .map(|h| format!("고정됨 ({h})"))
                    .unwrap_or_else(|| "첫 응답 시 자동 고정".to_string())
            );

            let mut col = column![
                text(ready_line)
                    .size(13)
                    .color(ready_color)
                    .wrapping(Wrapping::WordOrGlyph),
                text(tunnel_line)
                    .size(12)
                    .color(tunnel_color)
                    .wrapping(Wrapping::WordOrGlyph),
                text(sub_line)
                    .size(12)
                    .color(p.text_muted)
                    .wrapping(Wrapping::WordOrGlyph),
            ]
            .spacing(5);

            if let Some(ref err) = snap.tunnel_last_error {
                col = col.push(
                    text(format!("터널 최근 오류: {err}"))
                        .size(12)
                        .color(p.danger)
                        .wrapping(Wrapping::WordOrGlyph),
                );
            }

            let mut action_btns = row![].spacing(8);
            if !snap.tunnel_client_installed {
                action_btns = action_btns.push(
                    button(text("tunnel-client 공식 다운로드").size(12))
                        .padding([5, 10])
                        .style(theme::btn_secondary(mode))
                        .on_press(Message::OpenUrl(TUNNEL_CLIENT_RELEASES_URL.to_string())),
                );
            } else {
                action_btns = action_btns.push(
                    button(text("터널 재시작").size(12))
                        .padding([5, 10])
                        .style(theme::btn_secondary(mode))
                        .on_press_maybe(controls_enabled.then_some(Message::CodexDotRestartTunnel)),
                );
            }
            if snap.owner_pinned {
                action_btns = action_btns.push(
                    button(text("소유자 핀 초기화").size(12))
                        .padding([5, 10])
                        .style(theme::btn_secondary(mode))
                        .on_press_maybe(controls_enabled.then_some(Message::CodexDotResetOwner)),
                );
            }
            col.push(action_btns.wrap().vertical_spacing(6)).into()
        }
    };

    let has_saved_key = ui.status.as_ref().is_some_and(|s| s.has_api_key);
    let key_placeholder = if has_saved_key {
        "저장됨 (0600 격리) — 교체할 때만 새 런타임 API 키 입력"
    } else {
        "sk-... (Tunnels Read + Use 권한 런타임 API 키)"
    };

    let tunnel_id_field: Element<'a, Message, iced::Theme, R> = column![
        text("Tunnel ID").size(12).color(p.text_muted),
        ime_input(
            text_input("tunnel_xxxxxxxxxxxxxxxx", &ui.tunnel_id_input)
                .on_input(Message::CodexDotTunnelIdChanged)
                .padding([8, 10])
                .size(13)
                .style(theme::input_style(mode)),
        ),
    ]
    .spacing(4)
    .width(Length::FillPortion(3))
    .into();

    let org_id_field: Element<'a, Message, iced::Theme, R> = column![
        text("Organization ID (선택)").size(12).color(p.text_muted),
        ime_input(
            text_input("org_... (단일 조직 키면 비워둠)", &ui.org_id_input)
                .on_input(Message::CodexDotOrgIdChanged)
                .padding([8, 10])
                .size(13)
                .style(theme::input_style(mode)),
        ),
    ]
    .spacing(4)
    .width(Length::FillPortion(2))
    .into();

    let api_key_row = row![
        ime_input(
            text_input(key_placeholder, &ui.api_key_input)
                .on_input(Message::CodexDotApiKeyChanged)
                .secure(true)
                .padding([8, 10])
                .size(13)
                .style(theme::input_style(mode)),
        ),
        button(text("저장된 키 삭제").size(12))
            .padding([8, 12])
            .style(theme::btn_danger(mode))
            .on_press_maybe((controls_enabled && has_saved_key).then_some(Message::CodexDotClearApiKey)),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let mut model_chips = row![text("기본 서브레인:").size(12).color(p.text_muted)]
        .spacing(6)
        .align_y(Alignment::Center);
    for &m in DOT_MODELS {
        let selected = ui.selected_model() == m;
        let msg = controls_enabled.then(|| Message::CodexDotModelSelected(m.to_string()));
        let chip_btn: Element<'a, Message, iced::Theme, R> = if selected {
            button(text(m).size(12))
                .padding([4, 10])
                .style(theme::btn_primary(mode))
                .on_press_maybe(msg)
                .into()
        } else {
            button(text(m).size(12))
                .padding([4, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe(msg)
                .into()
        };
        model_chips = model_chips.push(chip_btn);
    }

    let mut effort_chips = row![text("기본 추론 강도:").size(12).color(p.text_muted)]
        .spacing(6)
        .align_y(Alignment::Center);
    for &eff in allowed_efforts_for(ui.selected_model()) {
        let selected = ui.selected_effort() == eff;
        let msg = controls_enabled.then(|| Message::CodexDotEffortSelected(eff.to_string()));
        let chip_btn: Element<'a, Message, iced::Theme, R> = if selected {
            button(text(eff).size(12))
                .padding([4, 9])
                .style(theme::btn_primary(mode))
                .on_press_maybe(msg)
                .into()
        } else {
            button(text(eff).size(12))
                .padding([4, 9])
                .style(theme::btn_secondary(mode))
                .on_press_maybe(msg)
                .into()
        };
        effort_chips = effort_chips.push(chip_btn);
    }

    let save_btn: Element<'a, Message, iced::Theme, R> = if ui.saving {
        button(busy::inline(mode, "저장 중…", 13))
            .padding([8, 16])
            .style(theme::btn_primary(mode))
            .into()
    } else {
        button(text("터널 · 모델 설정 저장").size(13))
            .padding([8, 16])
            .style(theme::btn_primary(mode))
            .on_press_maybe(controls_enabled.then_some(Message::CodexDotSaveConfig))
            .into()
    };

    let links_and_save = row![
        save_btn,
        button(text("Platform Tunnels 열기").size(12))
            .padding([7, 12])
            .style(theme::btn_secondary(mode))
            .on_press(Message::OpenUrl(PLATFORM_TUNNELS_URL.to_string())),
        button(text("런타임 API 키 발급").size(12))
            .padding([7, 12])
            .style(theme::btn_secondary(mode))
            .on_press(Message::OpenUrl(PLATFORM_API_KEYS_URL.to_string())),
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .wrap()
    .vertical_spacing(6);

    let bootstrap_row = column![
        text("최초 1회(및 7일마다) ChatGPT Connectors에서 터널을 Refresh한 뒤 개인 Dot 대화에 부트스트랩 프롬프트를 붙여넣으세요.")
            .size(12)
            .color(p.text_muted)
            .wrapping(Wrapping::WordOrGlyph),
        row![
            button(text("Dot 부트스트랩 프롬프트 복사").size(12))
                .padding([7, 12])
                .style(theme::btn_secondary(mode))
                .on_press(Message::CopyText(
                    BOOTSTRAP_PROMPT_KO.to_string(),
                    "Dot 부트스트랩 프롬프트를".to_string(),
                )),
            button(text("ChatGPT Connectors 열기").size(12))
                .padding([7, 12])
                .style(theme::btn_secondary(mode))
                .on_press(Message::OpenUrl(CHATGPT_CONNECTORS_URL.to_string())),
        ]
        .spacing(8)
        .wrap()
        .vertical_spacing(6),
    ]
    .spacing(6);

    container(
        column![
            header_row,
            text(INTRO)
                .size(13)
                .color(p.text_muted)
                .wrapping(Wrapping::WordOrGlyph),
            toggle_box,
            status_section,
            rule::horizontal(1).style(theme::divider_style(mode)),
            row![tunnel_id_field, org_id_field].spacing(10),
            column![
                text("런타임 API 키 (Tunnels Read + Use · 0600 파일 격리)")
                    .size(12)
                    .color(p.text_muted),
                api_key_row,
            ]
            .spacing(4),
            model_chips.wrap().vertical_spacing(6),
            effort_chips.wrap().vertical_spacing(6),
            links_and_save,
            rule::horizontal(1).style(theme::divider_style(mode)),
            bootstrap_row,
        ]
        .spacing(12),
    )
    .width(Length::Fill)
    .padding(20)
    .style(theme::card_style(mode))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use teamproxy_core::config::PoolKind;
    use teamproxy_server::dot_adapter::DotStatusSnapshot;

    fn sample_snapshot(enabled: bool) -> DotStatusSnapshot {
        DotStatusSnapshot {
            enabled,
            ready: enabled,
            not_ready_reason_ko: (!enabled).then(|| "꺼짐".into()),
            dot_dir: "/tmp/codex-dot".into(),
            tunnel_id: Some("tunnel_gui_1".into()),
            organization_id: None,
            has_api_key: true,
            auto_start_tunnel: true,
            tunnel_health_port: 18080,
            default_dot_model: "gpt-6.3-astra".into(),
            default_effort: "high".into(),
            turn_timeout_secs: 1800,
            tunnel_client_installed: true,
            tunnel_client_path: Some("/usr/local/bin/tunnel-client".into()),
            tunnel_running: enabled,
            tunnel_pid: enabled.then_some(4242),
            tunnel_last_error: None,
            active_subscriptions: usize::from(enabled),
            subscription_refresh_before: Some("2026-12-26T00:00:00Z".into()),
            subscription_refresh_before_ms: Some(1_798_243_200_000),
            subscriptions: Vec::new(),
            owner_pinned: true,
            owner_subject_prefix: Some("abcdef012345".into()),
            waiter_active: false,
            outstanding_turns: Vec::new(),
            last_seq: 3,
        }
    }

    #[test]
    fn codex_dot_ui_syncs_checkbox_preserves_dirty_inputs_and_clamps_effort() {
        let mut st = AppState::initial();
        st.selected_pool = PoolKind::Codex;
        assert!(!st.codex_dot.is_enabled());

        let seq = st.codex_dot.begin_read().unwrap();
        let _ = st.update(Message::CodexDotStatusLoaded(
            seq,
            Box::new(sample_snapshot(true)),
        ));
        assert!(st.codex_dot.is_enabled());
        assert_eq!(st.codex_dot.tunnel_id_input, "tunnel_gui_1");

        // Dirty edits survive periodic status refreshes until saved.
        let _ = st.update(Message::CodexDotTunnelIdChanged("tunnel_draft".into()));
        let seq2 = st.codex_dot.begin_read().unwrap();
        let _ = st.update(Message::CodexDotStatusLoaded(
            seq2,
            Box::new(sample_snapshot(false)),
        ));
        assert!(!st.codex_dot.is_enabled());
        assert_eq!(st.codex_dot.tunnel_id_input, "tunnel_draft");

        // Selecting gpt-6.1-terra clamps `persistent` down to `max`.
        let _ = st.update(Message::CodexDotEffortSelected("persistent".into()));
        let _ = st.update(Message::CodexDotModelSelected("gpt-6.1-terra".into()));
        assert_eq!(st.codex_dot.selected_model(), "gpt-6.1-terra");
        assert_eq!(st.codex_dot.selected_effort(), "max");
    }
}
