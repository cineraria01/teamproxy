//! Google screen "Gemini 웹 MCP" card: lets Antigravity hand a job to the Gemini web agent
//! through an MCP server. Two separate status lines — the Antigravity registration and the EGO
//! login check — and three buttons (EGO 연결 확인 · 등록 · 해제). Nothing runs without a button
//! press except the read-only registration read when the Google pool is selected.

use crate::backend::EgoCheckOutcome;
use crate::state::{EgoCheckState, GeminiMcpUi, GeminiRegAction, Message};
use crate::theme::{self, AppThemeMode};
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, text};
use iced::{Alignment, Color, Element, Length};
use teamproxy_core::gemini_mcp::registration::Registration;

const INTRO: &str = "Antigravity가 Gemini 웹 에이전트에 일을 맡길 수 있게 MCP로 연결합니다. 로그인은 EGO 브라우저에서 직접 합니다(TeamProxy는 로그인 정보를 보지 않습니다).";
const NO_SERVER_NOTE: &str = "TeamProxy 서버를 켜지 않아도 동작합니다.";
const AFTER_REGISTER: &str = "Antigravity를 다시 열고 /mcp에서 도구 5개가 보이면 위임할 수 있습니다.";

/// How a status line is colored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Neutral,
    Good,
    Attention,
    Bad,
}

/// Everything the card says and which buttons it enables, derived from [`GeminiMcpUi`] alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardModel {
    pub registration: (String, Tone),
    pub login: (String, Tone),
    /// Extra line under the status lines (after a current registration).
    pub hint: Option<&'static str>,
    pub check_enabled: bool,
    /// "등록 새로고침" (read the registration again; read only).
    pub recheck_enabled: bool,
    /// "등록" or "다시 등록" (an entry of ours pointing at another binary).
    pub register_label: &'static str,
    pub register_enabled: bool,
    pub unregister_enabled: bool,
    pub show_install: bool,
}

fn registration_line(ui: &GeminiMcpUi) -> (String, Tone) {
    let (body, tone) = match (ui.action, &ui.registration) {
        (Some(GeminiRegAction::Register), _) => ("등록하는 중…".to_string(), Tone::Neutral),
        (Some(GeminiRegAction::Unregister), _) => ("해제하는 중…".to_string(), Tone::Neutral),
        (None, None) if ui.reading => ("확인 중…".to_string(), Tone::Neutral),
        (None, None) => ("아직 확인하지 않음".to_string(), Tone::Neutral),
        (None, Some(Err(e))) => (format!("읽지 못함 — {e}"), Tone::Bad),
        (None, Some(Ok(None))) => (
            "TeamProxy CLI를 찾지 못했습니다 · 설치 탭에서 먼저 설치하세요".to_string(),
            Tone::Attention,
        ),
        (None, Some(Ok(Some(reg)))) => {
            // Only core's `is_active` (current and not turned off) shows as connected.
            let tone = match reg {
                _ if reg.is_active() => Tone::Good,
                Registration::Missing => Tone::Neutral,
                Registration::Registered { .. } => Tone::Attention,
                Registration::Conflict { .. } => Tone::Bad,
            };
            (reg.label_ko(), tone)
        }
    };
    (format!("등록 상태: {body}"), tone)
}

fn login_line(ui: &GeminiMcpUi) -> (String, Tone) {
    let (body, tone) = match &ui.ego {
        EgoCheckState::Checking => ("확인 중… (EGO 창이 열릴 수 있습니다)".to_string(), Tone::Neutral),
        EgoCheckState::NotChecked if ui.ego_installed == Some(false) => (
            "EGO 브라우저가 설치되어 있지 않습니다".to_string(),
            Tone::Attention,
        ),
        EgoCheckState::NotChecked => ("아직 확인하지 않음".to_string(), Tone::Neutral),
        EgoCheckState::Done(EgoCheckOutcome::Ready { models }) => {
            (format!("로그인 확인됨 · 모델 {models}개"), Tone::Good)
        }
        // Core's message says what to do in the EGO window (sign in, an extra Google check, …).
        EgoCheckState::Done(EgoCheckOutcome::NeedsUser(m)) => (m.clone(), Tone::Attention),
        EgoCheckState::Done(EgoCheckOutcome::Unavailable(_)) => (
            "EGO 브라우저가 필요합니다 · 설치한 뒤 「EGO 연결 확인」을 누르세요".to_string(),
            Tone::Attention,
        ),
        EgoCheckState::Done(EgoCheckOutcome::Failed(e)) => (format!("확인 실패 — {e}"), Tone::Bad),
    };
    (format!("로그인(EGO): {body}"), tone)
}

pub(crate) fn card_model(ui: &GeminiMcpUi) -> CardModel {
    let idle = ui.action.is_none();
    let reg: Option<&Registration> = match &ui.registration {
        Some(Ok(Some(reg))) => Some(reg),
        _ => None,
    };
    let current = matches!(reg, Some(Registration::Registered { current: true, .. }));
    let ours = matches!(reg, Some(Registration::Registered { .. }));
    let ego_missing = match &ui.ego {
        EgoCheckState::Done(EgoCheckOutcome::Unavailable(_)) => true,
        EgoCheckState::NotChecked => ui.ego_installed == Some(false),
        _ => false,
    };
    CardModel {
        registration: registration_line(ui),
        login: login_line(ui),
        hint: reg.is_some_and(Registration::is_active).then_some(AFTER_REGISTER),
        check_enabled: ui.ego != EgoCheckState::Checking,
        recheck_enabled: idle && !ui.reading,
        register_label: if ours && !current { "다시 등록" } else { "등록" },
        register_enabled: idle
            && matches!(reg, Some(Registration::Missing | Registration::Registered { current: false, .. })),
        unregister_enabled: idle && ours,
        show_install: ego_missing,
    }
}

fn tone_color(mode: AppThemeMode, tone: Tone) -> Color {
    let p = theme::palette(mode);
    match tone {
        Tone::Neutral => p.text_muted,
        Tone::Good => p.success,
        Tone::Attention => p.warning,
        Tone::Bad => p.danger,
    }
}

/// The card. Generic over the renderer so tests can lay it out headlessly.
pub fn card<'a, R>(mode: AppThemeMode, ui: &GeminiMcpUi) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    let m = card_model(ui);
    let status = |(line, tone): (String, Tone)| {
        text(line)
            .size(13)
            .color(tone_color(mode, tone))
            .wrapping(Wrapping::WordOrGlyph)
    };

    let mut buttons = row![
        button(text("EGO 연결 확인").size(12))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(m.check_enabled.then_some(Message::GeminiEgoCheck)),
        button(text(m.register_label).size(12))
            .padding([5, 10])
            .style(theme::btn_primary(mode))
            .on_press_maybe(m.register_enabled.then_some(Message::GeminiMcpRegister)),
        button(text("해제").size(12))
            .padding([5, 10])
            .style(theme::btn_danger(mode))
            .on_press_maybe(m.unregister_enabled.then_some(Message::GeminiMcpUnregister)),
        button(text("등록 새로고침").size(12))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(m.recheck_enabled.then_some(Message::GeminiMcpRecheck)),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    if m.show_install {
        buttons = buttons.push(
            button(text("설치 페이지 열기").size(12))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press(Message::GeminiOpenEgoInstall),
        );
    }

    let mut body = column![
        text("Gemini 웹 MCP").size(15).color(p.text),
        text(INTRO).size(12).color(p.text_muted).wrapping(Wrapping::WordOrGlyph),
        text(NO_SERVER_NOTE).size(12).color(p.text_dim),
        status(m.registration),
        status(m.login),
    ]
    .spacing(6);
    if let Some(hint) = m.hint {
        body = body.push(text(hint).size(12).color(p.text_muted).wrapping(Wrapping::WordOrGlyph));
    }
    body = body.push(buttons.wrap().vertical_spacing(6));

    container(body)
        .width(Length::Fill)
        .padding(16)
        .style(theme::card_style(mode))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{GeminiMcpRegistration, GeminiMcpStatusVm};

    fn with_registration(reg: GeminiMcpRegistration) -> GeminiMcpUi {
        let mut ui = GeminiMcpUi::default();
        let seq = ui.begin_read().unwrap();
        ui.apply_status(seq, GeminiMcpStatusVm { registration: reg, ego_installed: true });
        ui
    }

    fn registered(current: bool, disabled: bool) -> GeminiMcpRegistration {
        Ok(Some(Registration::Registered { current, disabled }))
    }

    #[test]
    fn registration_states_show_their_line_and_only_the_valid_buttons() {
        let missing = card_model(&with_registration(Ok(Some(Registration::Missing))));
        assert_eq!(missing.registration, ("등록 상태: 등록 안 됨".to_string(), Tone::Neutral));
        assert!(missing.register_enabled && !missing.unregister_enabled);
        assert_eq!(missing.register_label, "등록");
        assert_eq!(missing.hint, None);

        let current = card_model(&with_registration(registered(true, false)));
        assert_eq!(current.registration, ("등록 상태: 등록됨".to_string(), Tone::Good));
        assert!(!current.register_enabled && current.unregister_enabled);
        assert_eq!(current.hint, Some(AFTER_REGISTER));

        let disabled = card_model(&with_registration(registered(true, true)));
        assert!(disabled.registration.0.contains("Antigravity에서 꺼 둠"));
        assert_eq!(disabled.registration.1, Tone::Attention);
        assert!(!disabled.register_enabled && disabled.unregister_enabled);
        assert_eq!(disabled.hint, None);

        let outdated = card_model(&with_registration(registered(false, false)));
        assert_eq!(outdated.register_label, "다시 등록");
        assert!(outdated.register_enabled && outdated.unregister_enabled);
        assert_eq!(outdated.registration.1, Tone::Attention);

        let reason = "같은 이름의 MCP 항목이 TeamProxy가 만든 것이 아닙니다".to_string();
        let conflict = card_model(&with_registration(Ok(Some(Registration::Conflict {
            reason: reason.clone(),
        }))));
        assert_eq!(conflict.registration, (format!("등록 상태: {reason}"), Tone::Bad));
        assert!(!conflict.register_enabled && !conflict.unregister_enabled);

        let no_cli = card_model(&with_registration(Ok(None)));
        assert!(no_cli.registration.0.contains("TeamProxy CLI를 찾지 못했습니다"));
        assert!(!no_cli.register_enabled && !no_cli.unregister_enabled);

        let unreadable = card_model(&with_registration(Err("JSON이 아닙니다".to_string())));
        assert_eq!(unreadable.registration, ("등록 상태: 읽지 못함 — JSON이 아닙니다".to_string(), Tone::Bad));
        assert!(!unreadable.register_enabled && !unreadable.unregister_enabled);

        let unread = card_model(&GeminiMcpUi::default());
        assert_eq!(unread.registration.0, "등록 상태: 아직 확인하지 않음");
        assert!(!unread.register_enabled && !unread.unregister_enabled);
    }

    #[test]
    fn ego_outcomes_show_four_distinct_login_lines() {
        let mut ui = with_registration(Ok(Some(Registration::Missing)));
        assert_eq!(card_model(&ui).login.0, "로그인(EGO): 아직 확인하지 않음");

        ui.apply_check(EgoCheckOutcome::Ready { models: 3 });
        let ready = card_model(&ui);
        assert_eq!(ready.login, ("로그인(EGO): 로그인 확인됨 · 모델 3개".to_string(), Tone::Good));
        assert!(!ready.show_install);

        let sign_in = "EGO 창에서 Gemini에 직접 로그인한 뒤 「EGO 연결 확인」을 다시 누르세요.";
        ui.apply_check(EgoCheckOutcome::NeedsUser(sign_in.to_string()));
        let needs = card_model(&ui);
        assert_eq!(needs.login, (format!("로그인(EGO): {sign_in}"), Tone::Attention));
        assert!(!needs.show_install && needs.check_enabled);

        ui.apply_check(EgoCheckOutcome::Unavailable("EGO가 없습니다".to_string()));
        let missing = card_model(&ui);
        assert!(missing.login.0.contains("EGO 브라우저가 필요합니다"));
        assert!(missing.show_install);

        ui.apply_check(EgoCheckOutcome::Failed("시간 초과".to_string()));
        let failed = card_model(&ui);
        assert_eq!(failed.login, ("로그인(EGO): 확인 실패 — 시간 초과".to_string(), Tone::Bad));
        assert!(!failed.show_install);
    }

    #[test]
    fn registration_and_login_lines_never_mix() {
        // A ready login does not make the registration look done, and the other way round.
        let mut ui = with_registration(Ok(Some(Registration::Missing)));
        ui.apply_check(EgoCheckOutcome::Ready { models: 2 });
        let m = card_model(&ui);
        assert_eq!(m.registration.0, "등록 상태: 등록 안 됨");
        assert!(m.register_enabled);

        let mut ui = with_registration(registered(true, false));
        assert_eq!(card_model(&ui).login.0, "로그인(EGO): 아직 확인하지 않음");
        ui.apply_check(EgoCheckOutcome::NeedsUser("x".to_string()));
        let m = card_model(&ui);
        assert_eq!(m.registration, ("등록 상태: 등록됨".to_string(), Tone::Good));
        assert!(m.registration.0.starts_with("등록 상태: ") && m.login.0.starts_with("로그인(EGO): "));
    }

    #[test]
    fn install_lookup_alone_offers_the_install_page_before_any_check() {
        let mut ui = GeminiMcpUi::default();
        let seq = ui.begin_read().unwrap();
        ui.apply_status(
            seq,
            GeminiMcpStatusVm { registration: Ok(Some(Registration::Missing)), ego_installed: false },
        );
        let m = card_model(&ui);
        assert_eq!(m.login.0, "로그인(EGO): EGO 브라우저가 설치되어 있지 않습니다");
        assert!(m.show_install && m.check_enabled);
        // The lookup never counts as a login check.
        assert_eq!(ui.ego, EgoCheckState::NotChecked);
    }

    #[test]
    fn running_actions_disable_their_buttons() {
        let mut ui = with_registration(Ok(Some(Registration::Missing)));
        assert!(card_model(&ui).recheck_enabled);
        ui.begin_action(GeminiRegAction::Register).unwrap();
        let m = card_model(&ui);
        assert_eq!(m.registration.0, "등록 상태: 등록하는 중…");
        assert!(!m.register_enabled && !m.unregister_enabled && !m.recheck_enabled && m.check_enabled);

        // A running read disables "등록 새로고침" (no stacked reads); a read error leaves it on.
        let mut ui = GeminiMcpUi::default();
        ui.begin_read().unwrap();
        assert!(!card_model(&ui).recheck_enabled);
        assert!(card_model(&with_registration(Err("오류".into()))).recheck_enabled);

        let mut ui = with_registration(registered(true, false));
        ui.begin_action(GeminiRegAction::Unregister).unwrap();
        assert_eq!(card_model(&ui).registration.0, "등록 상태: 해제하는 중…");

        let mut ui = GeminiMcpUi::default();
        assert!(ui.begin_check());
        let m = card_model(&ui);
        assert!(!m.check_enabled);
        assert!(m.login.0.starts_with("로그인(EGO): 확인 중"));
    }

    /// Every string the card can show, over all states.
    fn all_card_texts() -> Vec<String> {
        let regs = [
            Ok(Some(Registration::Missing)),
            registered(true, false),
            registered(true, true),
            registered(false, false),
            Ok(Some(Registration::Conflict { reason: "충돌".to_string() })),
            Ok(None),
            Err("오류".to_string()),
        ];
        let checks = [
            EgoCheckOutcome::Ready { models: 1 },
            EgoCheckOutcome::NeedsUser("a".to_string()),
            EgoCheckOutcome::Unavailable("b".to_string()),
            EgoCheckOutcome::Failed("c".to_string()),
        ];
        let mut out = vec![INTRO.to_string(), NO_SERVER_NOTE.to_string(), AFTER_REGISTER.to_string()];
        for reg in regs {
            for check in checks.clone() {
                let mut ui = with_registration(reg.clone());
                out.push(card_model(&ui).login.0);
                ui.apply_check(check);
                let m = card_model(&ui);
                out.extend([m.registration.0, m.login.0, m.register_label.to_string()]);
            }
        }
        out
    }

    #[test]
    fn card_texts_never_name_the_internal_project() {
        // Spelled backwards so the source itself never contains the names.
        let banned: Vec<String> = ["tibro", "빗오", "xga"].iter().map(|s| s.chars().rev().collect()).collect();
        for line in all_card_texts() {
            let lower = line.to_lowercase();
            for name in &banned {
                assert!(!lower.contains(name.as_str()), "{name} in {line:?}");
            }
        }
    }

    #[test]
    fn status_tones_differ_between_themes_and_from_each_other() {
        for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
            let colors = [Tone::Neutral, Tone::Good, Tone::Attention, Tone::Bad].map(|t| tone_color(mode, t));
            for (i, a) in colors.iter().enumerate() {
                for b in &colors[i + 1..] {
                    assert_ne!(a, b, "{mode:?}");
                }
            }
        }
        assert_ne!(tone_color(AppThemeMode::Dark, Tone::Neutral), tone_color(AppThemeMode::Light, Tone::Neutral));
    }

    // The headless `()` renderer exists only with debug assertions (see `ime_input::headless`).
    #[cfg(debug_assertions)]
    mod layout {
        use super::*;
        use iced::advanced::layout::{Layout, Limits};
        use iced::advanced::widget::Tree;
        use iced::{Rectangle, Size};

        fn bounds_all(layout: Layout<'_>, out: &mut Vec<Rectangle>) {
            out.push(layout.bounds());
            for child in layout.children() {
                bounds_all(child, out);
            }
        }

        /// Lays the card out `width` wide and returns every widget's bounds.
        fn lay_out(mode: AppThemeMode, ui: &GeminiMcpUi, width: f32) -> Vec<Rectangle> {
            let mut root: Element<'_, Message, iced::Theme, ()> = card(mode, ui);
            let mut tree = Tree::new(root.as_widget());
            let node = root
                .as_widget_mut()
                .layout(&mut tree, &(), &Limits::new(Size::ZERO, Size::new(width, 2000.0)));
            let mut out = Vec::new();
            bounds_all(Layout::new(&node), &mut out);
            out
        }

        #[test]
        fn card_fits_a_narrow_main_area_in_both_themes() {
            // The window's minimum width (920) minus the sidebar and the page padding.
            let narrow = 560.0;
            let mut ui = with_registration(registered(false, false));
            ui.apply_check(EgoCheckOutcome::Unavailable("없음".to_string()));
            assert!(card_model(&ui).show_install, "all four buttons are shown");
            for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
                for width in [narrow, 300.0] {
                    let all = lay_out(mode, &ui, width);
                    assert!(all.len() > 8);
                    for b in &all {
                        assert!(b.x + b.width <= width + 0.5, "{mode:?} {width}: {b:?} overflows");
                    }
                }
            }
        }
    }
}
