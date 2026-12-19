//! Codex screen "ChatGPT Dot 연동" card:
//! - **Default (`DotTransportMode::Ego`)**: zero-setup one-checkbox switch routing `teamcodex`
//!   exclusively through the user's signed-in EGO browser ChatGPT Dot page (`chatgpt.com/dots/...`)
//!   with zero Tunnel ID, API key, Connectors setup, bootstrap prompt, or `tunnel-client` install.
//! - **Collapsible Advanced (`DotTransportMode::Tunnel`)**: headless pure-Rust built-in OpenAI
//!   Secure MCP Tunnel mode (also requiring zero external `tunnel-client` binary).

use crate::state::{CodexDotUi, Message};
use crate::theme::{self, AppThemeMode};
use crate::views::busy;
use crate::views::ime_input::ime_input;
use iced::widget::text::Wrapping;
use iced::widget::{button, checkbox, column, container, row, rule, space, text, text_input};
use iced::{Alignment, Element, Length};
use teamproxy_core::dot_bridge::{
    allowed_efforts_for, DotTransportMode, BOOTSTRAP_PROMPT_KO, CHATGPT_CONNECTORS_URL,
    CHATGPT_HOME_URL, DOT_MODELS, PLATFORM_API_KEYS_URL, PLATFORM_TUNNELS_URL,
};
use teamproxy_core::gemini_mcp::EGO_INSTALL_URL;

const INTRO: &str = "체크만 켜면 별도 터널·API 키·프롬프트 설정 없이 EGO 브라우저에 로그인된 ChatGPT Dot으로 즉시 연결되며, 일반 Codex 계정·API는 일절 사용하지 않습니다.";

pub(crate) fn card<'a, R>(
    mode: AppThemeMode,
    ui: &'a CodexDotUi,
    app_busy: bool,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    let controls_enabled = !app_busy && !ui.saving && !ui.probing_ego;
    let enabled = ui.is_enabled();
    let transport = ui.selected_transport();

    let (badge_label, badge_fg, badge_bg) = if enabled {
        ("켜짐 · 일반 Codex 미사용", p.success, p.success_soft)
    } else {
        ("꺼짐 · 기존 Codex 풀 사용", p.text_muted, p.card_elevated)
    };
    let mode_badge = container(text(badge_label).size(12).color(badge_fg))
        .padding([4, 10])
        .style(theme::badge_style(badge_bg, badge_fg));

    let probe_btn: Element<'a, Message, iced::Theme, R> = if ui.probing_ego {
        button(busy::inline(mode, "EGO 확인 중…", 12))
            .padding([6, 12])
            .style(theme::btn_secondary(mode))
            .into()
    } else {
        button(text("EGO 연결 확인").size(12))
            .padding([6, 12])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(controls_enabled.then_some(Message::CodexDotProbeEgo))
            .into()
    };

    let refresh_btn: Element<'a, Message, iced::Theme, R> = if ui.reading && ui.status.is_some() {
        button(busy::inline(mode, "새로고침 중…", 12))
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

    let mut header_actions = row![].spacing(8).align_y(Alignment::Center);
    if transport == DotTransportMode::Ego {
        header_actions = header_actions.push(probe_btn);
    }
    header_actions = header_actions.push(refresh_btn);

    let header_row = row![
        text("ChatGPT Dot 연동").size(17).color(p.text),
        mode_badge,
        space::horizontal(),
        header_actions,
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
                match transport {
                    DotTransportMode::Ego => "현재 모든 teamcodex / codex 요청이 EGO 브라우저의 ChatGPT Dot 대화로 바로 전달됩니다 (별도 설정 불필요 · 일반 Codex 우회 차단).",
                    DotTransportMode::Tunnel => "현재 모든 teamcodex / codex 요청이 순수 Rust 내장 Secure MCP Tunnel로만 전달됩니다 (외부 tunnel-client 불필요 · 일반 Codex 우회 차단).",
                }
            } else {
                "현재 기존 ChatGPT Codex OAuth 계정 풀을 사용 중입니다. 위 항목을 체크하면 복잡한 설정 없이 바로 Dot 연동 모드로 전환됩니다."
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
        None => busy::inline(mode, "Dot 연동 상태 확인 중…", 13),
        Some(snap) => match transport {
            DotTransportMode::Ego => render_ego_status(mode, snap),
            DotTransportMode::Tunnel => render_tunnel_status(mode, snap, controls_enabled),
        },
    };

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

    let adv_toggle_label = if ui.show_advanced_tunnel {
        "고급 연결 방식 접기"
    } else {
        "고급: 서버용 공식 터널 방식 설정 (순수 Rust 내장 · 기본 EGO 사용 시 불필요)"
    };
    let adv_toggle_btn = button(text(adv_toggle_label).size(12))
        .padding([5, 10])
        .style(theme::btn_secondary(mode))
        .on_press(Message::CodexDotToggleAdvanced);

    let mut body_col = column![
        header_row,
        text(INTRO)
            .size(13)
            .color(p.text_muted)
            .wrapping(Wrapping::WordOrGlyph),
        toggle_box,
        status_section,
        model_chips.wrap().vertical_spacing(6),
        effort_chips.wrap().vertical_spacing(6),
        row![adv_toggle_btn],
    ]
    .spacing(12);

    if ui.show_advanced_tunnel {
        body_col = body_col
            .push(rule::horizontal(1).style(theme::divider_style(mode)))
            .push(render_advanced_panel(mode, ui, controls_enabled));
    }

    container(body_col)
        .width(Length::Fill)
        .padding(20)
        .style(theme::card_style(mode))
        .into()
}

fn render_ego_status<'a, R>(
    mode: AppThemeMode,
    snap: &'a teamproxy_server::dot_adapter::DotStatusSnapshot,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    let (headline, headline_color) = if !snap.ego_installed {
        (
            "EGO 브라우저 미설치 — EGO 브라우저를 설치하고 ChatGPT에 로그인하면 별도 설정 없이 바로 동작합니다."
                .to_string(),
            p.warning,
        )
    } else if snap.ego_status.ready {
        (
            format!(
                "EGO ChatGPT Dot 준비 완료 · {} ({} · 프로필: {})",
                snap.ego_status
                    .masked_email
                    .as_deref()
                    .unwrap_or("ChatGPT 로그인됨"),
                snap.ego_status.plan.as_deref().unwrap_or("활성"),
                snap.ego_status.profile_name.as_deref().unwrap_or("기본"),
            ),
            p.success,
        )
    } else if let Some(ref err) = snap.ego_status.last_error {
        (format!("EGO 연결 안내: {err}"), p.warning)
    } else if snap.enabled {
        (
            "연동 활성화됨 · EGO 브라우저의 ChatGPT Dot 세션으로 요청 시 즉시 자동 연결됩니다."
                .to_string(),
            p.success,
        )
    } else {
        (
            "EGO 브라우저 감지됨 · 위 체크박스만 켜면 별도 터널·API 키 없이 바로 Dot으로 동작합니다."
                .to_string(),
            p.text_muted,
        )
    };

    let mut col = column![text(headline)
        .size(13)
        .color(headline_color)
        .wrapping(Wrapping::WordOrGlyph)]
    .spacing(6);

    if !snap.ego_installed {
        col = col.push(
            row![button(text("EGO 브라우저 설치 페이지 열기").size(12))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press(Message::OpenUrl(EGO_INSTALL_URL.to_string()))],
        );
    } else if snap.ego_status.last_error.is_some() && !snap.ego_status.ready {
        col = col.push(
            row![button(text("ChatGPT 웹 열기").size(12))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press(Message::OpenUrl(CHATGPT_HOME_URL.to_string()))],
        );
    }

    col.into()
}

fn render_tunnel_status<'a, R>(
    mode: AppThemeMode,
    snap: &'a teamproxy_server::dot_adapter::DotStatusSnapshot,
    controls_enabled: bool,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    let (ready_line, ready_color) = if !snap.enabled {
        (
            "공식 터널 모드: 꺼짐 (체크하면 순수 Rust 내장 터널이 자동 기동됩니다)".to_string(),
            p.text_muted,
        )
    } else if snap.ready {
        (
            format!(
                "연동 준비 완료 · 활성 이벤트 구독 {}개{}",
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
                    .unwrap_or("터널 설정 또는 Dot 구독이 필요합니다.")
            ),
            p.warning,
        )
    };

    let tunnel_line = format!(
        "100% 순수 Rust 내장 터널(외부 tunnel-client 불필요): {} · 처리 명령 {}건 · 진행 중 턴 {}건",
        if snap.tunnel_connected {
            "연결됨"
        } else if snap.tunnel_running {
            "폴링 연결 중"
        } else {
            "대기 중"
        },
        snap.tunnel_handled_commands,
        snap.outstanding_turns.len(),
    );

    let mut col = column![
        text(ready_line)
            .size(13)
            .color(ready_color)
            .wrapping(Wrapping::WordOrGlyph),
        text(tunnel_line)
            .size(12)
            .color(if snap.tunnel_connected {
                p.success
            } else {
                p.text_muted
            })
            .wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(5);

    if let Some(ref err) = snap.tunnel_last_error {
        col = col.push(
            text(format!("내장 터널 최근 오류: {err}"))
                .size(12)
                .color(p.danger)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }

    let mut btns = row![button(text("내장 터널 재연결").size(12))
        .padding([5, 10])
        .style(theme::btn_secondary(mode))
        .on_press_maybe(controls_enabled.then_some(Message::CodexDotRestartTunnel))]
    .spacing(8);

    if snap.owner_pinned {
        btns = btns.push(
            button(text("소유자 핀 초기화").size(12))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe(controls_enabled.then_some(Message::CodexDotResetOwner)),
        );
    }

    col.push(btns.wrap().vertical_spacing(6)).into()
}

fn render_advanced_panel<'a, R>(
    mode: AppThemeMode,
    ui: &'a CodexDotUi,
    controls_enabled: bool,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    let current_transport = ui.selected_transport();

    let ego_mode_btn: Element<'a, Message, iced::Theme, R> =
        if current_transport == DotTransportMode::Ego {
            button(text("EGO 브라우저 직결 (무설정 · 기본)").size(12))
                .padding([5, 12])
                .style(theme::btn_primary(mode))
                .on_press_maybe(
                    controls_enabled.then_some(Message::CodexDotTransportSelected(DotTransportMode::Ego)),
                )
                .into()
        } else {
            button(text("EGO 브라우저 직결 (무설정 · 기본)").size(12))
                .padding([5, 12])
                .style(theme::btn_secondary(mode))
                .on_press_maybe(
                    controls_enabled.then_some(Message::CodexDotTransportSelected(DotTransportMode::Ego)),
                )
                .into()
        };

    let tunnel_mode_btn: Element<'a, Message, iced::Theme, R> =
        if current_transport == DotTransportMode::Tunnel {
            button(text("공식 Secure MCP Tunnel (순수 Rust 내장 · 서버용)").size(12))
                .padding([5, 12])
                .style(theme::btn_primary(mode))
                .on_press_maybe(controls_enabled.then_some(Message::CodexDotTransportSelected(
                    DotTransportMode::Tunnel,
                )))
                .into()
        } else {
            button(text("공식 Secure MCP Tunnel (순수 Rust 내장 · 서버용)").size(12))
                .padding([5, 12])
                .style(theme::btn_secondary(mode))
                .on_press_maybe(controls_enabled.then_some(Message::CodexDotTransportSelected(
                    DotTransportMode::Tunnel,
                )))
                .into()
        };

    let transport_row = row![
        text("연결 방식:").size(12).color(p.text_muted),
        ego_mode_btn,
        tunnel_mode_btn,
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .wrap()
    .vertical_spacing(6);

    if current_transport == DotTransportMode::Ego {
        return column![
            transport_row,
            text("현재 기본 「EGO 브라우저 직결」 모드입니다. Tunnel ID · API 키 · 부트스트랩 프롬프트가 전혀 필요하지 않으며, 브라우저가 없는 원격 리눅스 서버에서만 오른쪽 공식 터널 모드를 선택하세요.")
                .size(12)
                .color(p.text_muted)
                .wrapping(Wrapping::WordOrGlyph),
        ]
        .spacing(8)
        .into();
    }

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
            .on_press_maybe(
                (controls_enabled && has_saved_key).then_some(Message::CodexDotClearApiKey)
            ),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let save_btn: Element<'a, Message, iced::Theme, R> = if ui.saving {
        button(busy::inline(mode, "저장 중…", 13))
            .padding([8, 16])
            .style(theme::btn_primary(mode))
            .into()
    } else {
        button(text("터널 설정 저장").size(13))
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
    .align_y(Alignment::Center)
    .wrap()
    .vertical_spacing(6);

    column![
        transport_row,
        row![tunnel_id_field, org_id_field].spacing(10),
        column![
            text("런타임 API 키 (Tunnels Read + Use · 0600 파일 격리 · 외부 tunnel-client 불필요)")
                .size(12)
                .color(p.text_muted),
            api_key_row,
        ]
        .spacing(4),
        links_and_save,
    ]
    .spacing(10)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use teamproxy_core::config::PoolKind;
    use teamproxy_core::dot_bridge::EgoDotStatus;
    use teamproxy_server::dot_adapter::DotStatusSnapshot;

    fn sample_snapshot(enabled: bool) -> DotStatusSnapshot {
        DotStatusSnapshot {
            enabled,
            transport: DotTransportMode::Ego,
            ready: enabled,
            not_ready_reason_ko: (!enabled).then(|| "꺼짐".into()),
            dot_dir: "/tmp/codex-dot".into(),
            ego_installed: true,
            ego_path: Some("/usr/local/bin/ego-browser".into()),
            ego_profile_id: None,
            ego_status: EgoDotStatus {
                ready: true,
                profile_id: None,
                profile_name: Some("기본".into()),
                masked_email: Some("h***@gmail.com".into()),
                plan: Some("Pro".into()),
                checked_at_ms: Some(1_797_689_000_000),
                last_error: None,
            },
            tunnel_id: Some("tunnel_gui_1".into()),
            organization_id: None,
            has_api_key: true,
            auto_start_tunnel: true,
            tunnel_health_port: 18080,
            default_dot_model: "gpt-6.3-astra".into(),
            default_effort: "high".into(),
            turn_timeout_secs: 1800,
            embedded_tunnel: true,
            tunnel_client_installed: true,
            tunnel_client_path: Some("built-in:rust".into()),
            tunnel_running: false,
            tunnel_connected: false,
            tunnel_handled_commands: 0,
            tunnel_pid: None,
            tunnel_last_error: None,
            active_subscriptions: 0,
            subscription_refresh_before: None,
            subscription_refresh_before_ms: None,
            subscriptions: Vec::new(),
            owner_pinned: false,
            owner_subject_prefix: None,
            waiter_active: false,
            outstanding_turns: Vec::new(),
            last_seq: 0,
        }
    }

    #[test]
    fn codex_dot_ui_defaults_to_clean_ego_view_and_clamps_effort() {
        let mut st = AppState::initial();
        st.selected_pool = PoolKind::Codex;
        assert!(!st.codex_dot.is_enabled());
        assert!(!st.codex_dot.show_advanced_tunnel);
        assert_eq!(st.codex_dot.selected_transport(), DotTransportMode::Ego);

        // Selecting gpt-6.1-terra clamps `persistent` down to `max` before any snapshot is loaded.
        let _ = st.update(Message::CodexDotEffortSelected("persistent".into()));
        let _ = st.update(Message::CodexDotModelSelected("gpt-6.1-terra".into()));
        assert_eq!(st.codex_dot.selected_model(), "gpt-6.1-terra");
        assert_eq!(st.codex_dot.selected_effort(), "max");

        let seq = st.codex_dot.begin_read().unwrap();
        let mut snap = sample_snapshot(true);
        st.codex_dot.model_dirty = false;
        st.codex_dot.effort_dirty = false;
        let _ = st.update(Message::CodexDotStatusLoaded(seq, Box::new(snap.clone())));
        assert!(st.codex_dot.is_enabled());
        assert!(!st.codex_dot.show_advanced_tunnel);

        // Dirty tunnel edits survive periodic status refreshes.
        let _ = st.update(Message::CodexDotTunnelIdChanged("tunnel_draft".into()));
        snap.enabled = false;
        let seq2 = st.codex_dot.begin_read().unwrap();
        let _ = st.update(Message::CodexDotStatusLoaded(seq2, Box::new(snap)));
        assert!(!st.codex_dot.is_enabled());
        assert_eq!(st.codex_dot.tunnel_id_input, "tunnel_draft");
    }
}
