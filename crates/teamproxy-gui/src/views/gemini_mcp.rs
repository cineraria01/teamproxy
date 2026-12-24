//! Google screen "Gemini 웹 MCP" card: lets Antigravity hand a job to the Gemini web agent or
//! plain chat across one or more signed-in EGO browser profiles through an MCP server, and
//! optionally install the Antigravity relay plugin (`/gemini-web` · `/gemini-web-off` ·
//! `/gemini-web-effort` · model shortcuts).
//!
//! Nothing launches EGO or writes files without a button press; selecting the Google pool only
//! performs read-only status checks (registration, saved accounts registry, EGO binary lookup,
//! and Antigravity relay plugin status).

use crate::backend::{
    format_gemini_scan_summary, format_gemini_usage_refresh_summary, EgoCheckOutcome, GaugeVm,
    ScanRelaySetup,
};
use crate::state::{
    EgoCheckState, GeminiAccountsScanState, GeminiMcpUi, GeminiRegAction, GeminiRelayAction,
    GeminiUsageRefreshState, Message,
};
use crate::theme::{self, AppThemeMode, UiRenderer};
use crate::views::busy;
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, text};
use iced::{Alignment, Color, Element, Length};
use teamproxy_core::gemini_mcp::registration::Registration;
use teamproxy_core::gemini_mcp::{
    format_budget_exhausted_ko, format_disabled_modes_ko, format_quota_reached_ko,
    format_reset_remaining_ko, format_unresolved_limit_ko, AccountHealth, AccountPublicView,
    QuotaScope, UsageWindow,
};

const INTRO: &str = "Antigravity가 Gemini 웹 에이전트에 일을 맡길 수 있게 MCP로 연결합니다. 로그인은 EGO 브라우저에서 직접 합니다(TeamProxy는 로그인 정보를 보지 않습니다).";
const NO_SERVER_NOTE: &str = "TeamProxy 서버를 켜지 않아도 동작합니다.";
const SCAN_AUTO_SETUP_NOTE: &str =
    "계정 찾기는 빠진 MCP 등록·중계 설치도 함께 합니다(끄려면 해제 버튼)";
const AFTER_REGISTER: &str = "Antigravity를 다시 열고 /mcp에서 도구 5개가 보이면 위임할 수 있습니다.";
const ACCOUNTS_EMPTY_NOTE: &str =
    "등록된 계정 없음 · 「EGO에서 계정 찾기」로 EGO의 모든 프로필을 등록할 수 있습니다.";
const RELAY_HINT: &str =
    "Antigravity 대화에서 /gemini-web 으로 켜고 /gemini-web-off 로 끌 수 있습니다. 추론 강도는 /gemini-web-effort <값> 으로 바꿉니다.";
const RELAY_DEFAULT_ON_HINT: &str = "항상 중계가 켜져 있어 모든 새 Antigravity 대화(자동 실행 포함)가 Gemini 웹으로 중계되며 동시 실행은 한 번에 하나씩 처리됩니다. 특정 대화만 끄려면 /gemini-web-off를 입력하고, 자동 실행(레인·스크립트)에서 끄려면 TEAMPROXY_GEMINI_RELAY=off로 실행하세요.";
const RELAY_DEFAULT_NEEDS_INSTALL_HINT: &str = "항상 중계가 켜져 있지만 중계 플러그인이 설치되지 않아 아직 동작하지 않습니다 — 「중계 설치」를 누르세요.";
const RELAY_DEFAULT_NO_AGY_HINT: &str = "항상 중계가 켜져 있지만 Antigravity CLI(agy)가 설치되지 않아 중계를 사용할 수 없습니다.";
const RELAY_DEFAULT_STATUS_ERROR_HINT: &str = "항상 중계가 켜져 있지만 중계 플러그인 상태를 확인하지 못했습니다 — 「등록 새로고침」으로 다시 확인하세요.";
const RELAY_DEFAULT_DISABLED_HINT: &str = "항상 중계가 켜져 있지만 중계 플러그인이 비활성화되어 있습니다 — 「중계 설치」로 다시 켜거나 Antigravity에서 활성화하세요.";
const ACCOUNTS_SAVING: &str = "계정 설정 저장 중…";

/// How a status line is colored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Neutral,
    Good,
    Attention,
    Bad,
    /// A job started by a button is still running: drawn with the rotating ring
    /// ([`busy::inline`]) and the line says which job.
    Busy,
}

/// One registered EGO account row inside the card (public fields only — never raw emails,
/// hashes, tokens, cookies, or filesystem paths).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AccountRowModel {
    pub profile_id: String,
    pub summary: String,
    pub status_label: &'static str,
    pub status_tone: Tone,
    pub enabled: bool,
    pub toggle_label: &'static str,
    pub toggle_enabled: bool,
    pub priority: usize,
    pub move_up_enabled: bool,
    pub move_down_enabled: bool,
    /// Two rolling usage gauges: `[0] = 5시간(Ses)`, `[1] = 주간(Wk)`.
    pub gauges: [GaugeVm; 2],
    pub daily_remaining_label: Option<String>,
    pub locked_modes_label: Option<String>,
    pub fetched_label: Option<String>,
    pub usage_stale: bool,
    pub usage_error: Option<String>,
}

/// Everything the card says and which buttons it enables, derived from [`GeminiMcpUi`] alone.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CardModel {
    pub registration: (String, Tone),
    pub login: (String, Tone),
    /// Extra line under the status lines (after a current registration).
    pub hint: Option<&'static str>,
    /// Optional status line for "EGO에서 계정 찾기".
    pub scan: Option<(String, Tone)>,
    /// Optional status line for "사용량 새로고침".
    pub usage_refresh: Option<(String, Tone)>,
    /// Error line when the saved accounts registry could not be read.
    pub accounts_error: Option<String>,
    /// Registered EGO accounts in priority order.
    pub accounts: Vec<AccountRowModel>,
    /// Muted empty-state note when no accounts are registered.
    pub accounts_empty_note: Option<&'static str>,
    /// Busy line right above the account list while an enable/priority edit is saved.
    pub accounts_busy: Option<&'static str>,
    /// Antigravity relay mode status line.
    pub relay: (String, Tone),
    /// Extra line under the relay line when installed and enabled or always-relay is on.
    pub relay_hint: Option<&'static str>,
    /// Extra line listing dynamically generated `/gemini-web-<model>` shortcuts.
    pub relay_model_commands: Option<String>,
    pub relay_install_enabled: bool,
    pub relay_uninstall_enabled: bool,
    pub relay_default_on: bool,
    pub relay_default_label: &'static str,
    pub relay_default_enabled: bool,
    /// The always-relay write is in flight: the button carries the rotating ring.
    pub relay_default_busy: bool,
    pub check_enabled: bool,
    pub scan_enabled: bool,
    pub usage_refresh_enabled: bool,
    /// "등록 새로고침" (read the registration/accounts/relay again; read only).
    pub recheck_enabled: bool,
    /// A read of an already known state runs (「등록 새로고침」, or the re-read on a pool
    /// select): the ring and 「확인 중…」 sit in that button while the status lines keep the
    /// known values. A first, still unknown read spins on the registration line instead.
    pub recheck_busy: bool,
    /// "등록" or "다시 등록" (an entry of ours pointing at another binary).
    pub register_label: &'static str,
    pub register_enabled: bool,
    pub unregister_enabled: bool,
    pub show_install: bool,
}

fn registration_line(ui: &GeminiMcpUi) -> (String, Tone) {
    let (body, tone) = match (ui.action, &ui.registration) {
        (Some(GeminiRegAction::Register), _) => ("등록하는 중…".to_string(), Tone::Busy),
        (Some(GeminiRegAction::Unregister), _) => ("해제하는 중…".to_string(), Tone::Busy),
        // Reads also run on every pool select / return to the dashboard. They can take seconds
        // (the relay status runs `agy`, up to `STATUS_AGY_TIMEOUT`), so a re-read of a known
        // state keeps the known line and spins in the 「등록 새로고침」 button instead
        // (`recheck_busy`); only the first, still unknown read spins on this line.
        (None, None) if ui.reading => ("확인 중…".to_string(), Tone::Busy),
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
        EgoCheckState::Checking => ("확인 중… (EGO 창이 열릴 수 있습니다)".to_string(), Tone::Busy),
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

fn scan_line(ui: &GeminiMcpUi) -> Option<(String, Tone)> {
    match &ui.accounts_scan {
        GeminiAccountsScanState::Idle => None,
        GeminiAccountsScanState::Scanning => Some((
            "EGO 프로필 찾는 중… (EGO 창이 열릴 수 있습니다)".to_string(),
            Tone::Busy,
        )),
        GeminiAccountsScanState::Done {
            ready,
            needs_login,
            failed,
            setup,
        } => {
            let (line, has_error) =
                format_gemini_scan_summary(*ready, *needs_login, *failed, setup.as_ref());
            let has_skip = matches!(
                setup.as_ref().and_then(|s| s.relay.as_ref()),
                Some(ScanRelaySetup::SkippedNoAgy)
            );
            let tone = if has_error {
                Tone::Bad
            } else if *ready > 0 && *needs_login == 0 && *failed == 0 && !has_skip {
                Tone::Good
            } else if *ready > 0 || *needs_login > 0 {
                Tone::Attention
            } else {
                Tone::Bad
            };
            Some((line, tone))
        }
        GeminiAccountsScanState::Unavailable(_) => Some((
            "EGO 브라우저가 필요합니다 · 설치한 뒤 「EGO에서 계정 찾기」를 누르세요".to_string(),
            Tone::Attention,
        )),
        GeminiAccountsScanState::Failed(e) => Some((format!("계정 찾기 실패 — {e}"), Tone::Bad)),
    }
}

fn usage_refresh_line(ui: &GeminiMcpUi) -> Option<(String, Tone)> {
    match &ui.usage_refresh {
        GeminiUsageRefreshState::Idle => None,
        GeminiUsageRefreshState::Refreshing => Some((
            "사용량 읽는 중… (EGO 창이 열릴 수 있습니다)".to_string(),
            Tone::Busy,
        )),
        GeminiUsageRefreshState::Done {
            total,
            updated,
            failed,
        } => {
            let (line, _) = format_gemini_usage_refresh_summary(*total, *updated, *failed);
            let tone = if *failed == 0 && *updated > 0 {
                Tone::Good
            } else if *updated > 0 {
                Tone::Attention
            } else if *total == 0 {
                Tone::Neutral
            } else {
                Tone::Bad
            };
            Some((line, tone))
        }
        GeminiUsageRefreshState::Unavailable(_) => Some((
            "EGO 브라우저가 필요합니다 · 설치한 뒤 「사용량 새로고침」을 누르세요".to_string(),
            Tone::Attention,
        )),
        GeminiUsageRefreshState::Failed(e) => {
            Some((format!("사용량 새로고침 실패 — {e}"), Tone::Bad))
        }
    }
}

fn usage_window_gauge(
    label: &str,
    window: Option<&UsageWindow>,
    has_error: bool,
    now_ms: i64,
) -> GaugeVm {
    match window {
        Some(w) => GaugeVm {
            label: label.to_string(),
            percent: Some(w.percent_used.as_f32()),
            reset_text: w
                .reset_at_ms
                .map(|ts| format_reset_remaining_ko(ts, now_ms))
                .unwrap_or_default(),
            note: None,
        },
        None => GaugeVm {
            label: label.to_string(),
            percent: None,
            reset_text: String::new(),
            note: Some(if has_error { "읽기 실패" } else { "미측정" }.to_string()),
        },
    }
}

fn format_fetched_label(fetched_at_ms: i64, stale: bool) -> Option<String> {
    if fetched_at_ms <= 0 {
        return None;
    }
    let dt = chrono::DateTime::from_timestamp_millis(fetched_at_ms)?;
    let local = dt.with_timezone(&chrono::Local).format("%m-%d %H:%M");
    if stale {
        Some(format!("읽은 시각 {local} · 오래됨"))
    } else {
        Some(format!("읽은 시각 {local}"))
    }
}

fn account_row_model(
    acc: &AccountPublicView,
    total: usize,
    can_edit: bool,
    now_ms: i64,
) -> AccountRowModel {
    let name = if acc.profile_name.trim().is_empty() {
        acc.profile_id.as_str()
    } else {
        acc.profile_name.as_str()
    };
    let email = if acc.masked_email.trim().is_empty() {
        "로그인 미확인"
    } else {
        acc.masked_email.as_str()
    };
    let summary = format!(
        "#{} {} · {} · [{}] · 모델 {}개",
        acc.priority,
        name,
        email,
        acc.mode.label_ko(),
        acc.model_count
    );
    let (status_label, status_tone) = if !acc.enabled {
        ("꺼짐", Tone::Neutral)
    } else {
        let tone = match acc.status {
            AccountHealth::Ready => Tone::Good,
            AccountHealth::NeedsLogin
            | AccountHealth::RateLimited
            | AccountHealth::AccountChanged
            | AccountHealth::Blocked => Tone::Attention,
            AccountHealth::Error => Tone::Bad,
            AccountHealth::Unknown => Tone::Neutral,
        };
        (acc.status.label_ko(), tone)
    };
    let usage = acc.usage.as_ref();
    let usage_error = usage
        .and_then(|u| u.last_error.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let has_error = usage_error.is_some();
    let gauges = [
        usage_window_gauge(
            "5시간(Ses)",
            usage.and_then(|u| u.five_hour.as_ref()),
            has_error,
            now_ms,
        ),
        usage_window_gauge(
            "주간(Wk)",
            usage.and_then(|u| u.weekly.as_ref()),
            has_error,
            now_ms,
        ),
    ];
    let daily_remaining_label = usage
        .and_then(|u| u.daily_remaining)
        .map(|rem| format!("일일 남음 {rem}회"));
    let locked_modes_label = usage.and_then(|u| {
        let mut parts: Vec<String> = Vec::new();
        if let Some(disabled) = format_disabled_modes_ko(&u.disabled_modes, u.refill_at_ms, now_ms)
        {
            parts.push(disabled);
        } else if let Some(exhausted) = format_budget_exhausted_ko(u, now_ms) {
            parts.push(exhausted);
        }
        if let Some(until) = u.quota_limited_until_ms.filter(|&t| t > now_ms) {
            let scope = u.quota_limited_scope.unwrap_or(QuotaScope::Query);
            parts.push(format_quota_reached_ko(scope, Some(until), now_ms));
        }
        if let Some(mark) = format_unresolved_limit_ko(u, now_ms) {
            parts.push(mark);
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    });
    let usage_stale = usage.is_some_and(|u| u.is_stale(now_ms));
    let fetched_label = usage.and_then(|u| format_fetched_label(u.fetched_at_ms, usage_stale));

    AccountRowModel {
        profile_id: acc.profile_id.clone(),
        summary,
        status_label,
        status_tone,
        enabled: acc.enabled,
        toggle_label: if acc.enabled { "켜짐" } else { "꺼짐" },
        toggle_enabled: can_edit,
        priority: acc.priority,
        move_up_enabled: can_edit && acc.priority > 1,
        move_down_enabled: can_edit && acc.priority < total,
        gauges,
        daily_remaining_label,
        locked_modes_label,
        fetched_label,
        usage_stale,
        usage_error,
    }
}

fn relay_line(ui: &GeminiMcpUi) -> (String, Tone) {
    let (body, tone) = match (ui.relay_action, &ui.relay) {
        (Some(GeminiRelayAction::Install), _) => ("설치하는 중…", Tone::Busy),
        (Some(GeminiRelayAction::Uninstall), _) => ("해제하는 중…", Tone::Busy),
        (None, None) if ui.reading => ("확인 중…", Tone::Busy),
        (None, None) => ("아직 확인하지 않음", Tone::Neutral),
        (None, Some(r)) if !r.agy_available => ("agy CLI를 찾지 못했습니다", Tone::Attention),
        (None, Some(r)) if r.status_error.is_some() => ("상태를 확인하지 못함", Tone::Attention),
        (None, Some(r)) if r.installed && r.enabled => ("설치됨(켜짐)", Tone::Good),
        (None, Some(r)) if r.installed => ("설치됨(꺼짐)", Tone::Attention),
        (None, Some(_)) => ("설치 안 됨", Tone::Neutral),
    };
    (format!("중계 모드(Antigravity): {body}"), tone)
}

pub(crate) fn card_model(ui: &GeminiMcpUi) -> CardModel {
    card_model_at(ui, teamproxy_core::config::now_ms())
}

pub(crate) fn card_model_at(ui: &GeminiMcpUi, now_ms: i64) -> CardModel {
    let idle = ui.action.is_none();
    let reg: Option<&Registration> = match &ui.registration {
        Some(Ok(Some(reg))) => Some(reg),
        _ => None,
    };
    let current = matches!(reg, Some(Registration::Registered { current: true, .. }));
    let ours = matches!(reg, Some(Registration::Registered { .. }));
    let scanning = matches!(ui.accounts_scan, GeminiAccountsScanState::Scanning);
    let refreshing = matches!(ui.usage_refresh, GeminiUsageRefreshState::Refreshing);
    let ego_missing = match ui.ego_installed {
        Some(false) => true,
        Some(true) => false,
        None => {
            matches!(ui.ego, EgoCheckState::Done(EgoCheckOutcome::Unavailable(_)))
                || matches!(ui.accounts_scan, GeminiAccountsScanState::Unavailable(_))
                || matches!(ui.usage_refresh, GeminiUsageRefreshState::Unavailable(_))
        }
    };
    let ego_busy = ui.ego == EgoCheckState::Checking || scanning || refreshing;
    let can_edit = !ui.account_busy && !scanning && !refreshing;
    let (accounts, accounts_error, accounts_empty_note) = match &ui.accounts {
        Some(Ok(list)) if !list.is_empty() => {
            let total = list.len();
            let rows = list
                .iter()
                .map(|acc| account_row_model(acc, total, can_edit, now_ms))
                .collect();
            (rows, None, None)
        }
        Some(Ok(_)) => (Vec::new(), None, Some(ACCOUNTS_EMPTY_NOTE)),
        Some(Err(e)) => (
            Vec::new(),
            Some(format!("계정 목록을 읽지 못했습니다 — {e}")),
            None,
        ),
        None if ui.reading => (Vec::new(), None, None),
        None => (Vec::new(), None, Some(ACCOUNTS_EMPTY_NOTE)),
    };
    let has_accounts = !accounts.is_empty();
    let relay_idle = ui.relay_action.is_none();
    let relay_agy = ui.relay.as_ref().is_some_and(|r| r.agy_available);
    let relay_active = ui
        .relay
        .as_ref()
        .is_some_and(|r| r.agy_available && r.status_error.is_none() && r.installed && r.enabled);
    let relay_removable = ui
        .relay
        .as_ref()
        .is_some_and(|r| r.agy_available && (r.installed || r.staged));
    let relay_default_on = ui.relay_default.as_ref().is_some_and(|s| s.enabled);
    let relay_default_label = if ui.relay_default_busy {
        "항상 중계 저장 중…"
    } else if relay_default_on {
        "항상 중계: 켜짐"
    } else {
        "항상 중계: 꺼짐"
    };
    let relay_default_enabled = ui.relay_default.is_some() && !ui.relay_default_busy;
    let missing_english_titles = ui
        .accounts
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .is_some_and(|list| {
            let enabled_models: Vec<_> = list
                .iter()
                .filter(|a| a.enabled)
                .flat_map(|a| a.models.iter().cloned())
                .collect();
            teamproxy_core::gemini_mcp::relay::has_models_missing_english_title(&enabled_models)
        });
    let relay_model_commands = if relay_idle {
        ui.relay.as_ref().and_then(|r| {
            if !r.model_commands.is_empty() {
                let suffix = if missing_english_titles {
                    " (일부 등급 이름 · 「EGO에서 계정 찾기」로 갱신)"
                } else {
                    ""
                };
                Some(format!(
                    "모델 바로가기: {}{suffix}",
                    r.model_commands.join(" · ")
                ))
            } else if r.installed && r.enabled {
                Some("모델 바로가기: 없음 · 「EGO에서 계정 찾기」 후 자동 생성됩니다".to_string())
            } else {
                None
            }
        })
    } else {
        None
    };
    CardModel {
        registration: registration_line(ui),
        login: login_line(ui),
        hint: reg.is_some_and(Registration::is_active).then_some(AFTER_REGISTER),
        scan: scan_line(ui),
        usage_refresh: usage_refresh_line(ui),
        accounts_error,
        accounts,
        accounts_empty_note,
        accounts_busy: ui.account_busy.then_some(ACCOUNTS_SAVING),
        relay: relay_line(ui),
        relay_hint: if relay_idle {
            match (relay_active, relay_default_on) {
                (true, true) => Some(RELAY_DEFAULT_ON_HINT),
                (true, false) => Some(RELAY_HINT),
                (false, true) => Some(match ui.relay.as_ref() {
                    Some(r) if !r.agy_available => RELAY_DEFAULT_NO_AGY_HINT,
                    Some(r) if r.status_error.is_some() => RELAY_DEFAULT_STATUS_ERROR_HINT,
                    Some(r) if r.installed && !r.enabled => RELAY_DEFAULT_DISABLED_HINT,
                    _ => RELAY_DEFAULT_NEEDS_INSTALL_HINT,
                }),
                (false, false) => None,
            }
        } else {
            None
        },
        relay_model_commands,
        relay_install_enabled: relay_idle && !scanning && relay_agy && !relay_active,
        relay_uninstall_enabled: relay_idle && !scanning && relay_removable,
        relay_default_on,
        relay_default_label,
        relay_default_enabled,
        relay_default_busy: ui.relay_default_busy,
        check_enabled: !ego_busy,
        scan_enabled: !ego_busy && !ui.account_busy && idle && relay_idle,
        usage_refresh_enabled: !ego_busy && !ui.account_busy && idle && has_accounts,
        recheck_enabled: idle && !ui.reading,
        // `reading` implies no registration write (state.rs `invalidate_pending_read`).
        recheck_busy: ui.reading && ui.registration.is_some(),
        register_label: if ours && !current { "다시 등록" } else { "등록" },
        register_enabled: idle
            && !scanning
            && matches!(reg, Some(Registration::Missing | Registration::Registered { current: false, .. })),
        unregister_enabled: idle && !scanning && ours,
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
        // The tokens' warning is the accent itself; a busy line has its ring to tell it apart.
        Tone::Busy => p.text,
    }
}

/// One status line: a busy line gets the rotating ring next to its label, any other line is
/// plain colored text.
fn status_line<'a, R>(mode: AppThemeMode, line: String, tone: Tone, size: u32) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    if tone == Tone::Busy {
        busy::inline(mode, line, size)
    } else {
        text(line)
            .size(size)
            .color(tone_color(mode, tone))
            .wrapping(Wrapping::WordOrGlyph)
            .into()
    }
}

/// The card. Generic over the renderer so tests can lay it out headlessly.
pub fn card<'a, R>(mode: AppThemeMode, ui: &GeminiMcpUi) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    render_card(mode, card_model(ui))
}

fn render_card<'a, R>(mode: AppThemeMode, m: CardModel) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let p = theme::palette(mode);
    let status = |(line, tone): (String, Tone)| status_line::<R>(mode, line, tone, theme::SMALL);

    // While a re-read runs the button says so, with the ring before 「확인 중…」.
    let recheck_content: Element<'a, Message, iced::Theme, R> = if m.recheck_busy {
        row![busy::spinner(12.0, p.accent), text("확인 중…").size(theme::SMALL)]
            .spacing(6)
            .align_y(Alignment::Center)
            .into()
    } else {
        text("등록 새로고침").size(theme::SMALL).into()
    };

    let mut buttons = row![
        button(text("EGO에서 계정 찾기").size(theme::SMALL))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(m.scan_enabled.then_some(Message::GeminiAccountsScan)),
        button(text("사용량 새로고침").size(theme::SMALL))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(m.usage_refresh_enabled.then_some(Message::GeminiUsageRefresh)),
        button(text("EGO 연결 확인").size(theme::SMALL))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(m.check_enabled.then_some(Message::GeminiEgoCheck)),
        button(text(m.register_label).size(theme::SMALL))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(m.register_enabled.then_some(Message::GeminiMcpRegister)),
        button(text("해제").size(theme::SMALL))
            .padding([5, 10])
            .style(theme::btn_danger(mode))
            .on_press_maybe(m.unregister_enabled.then_some(Message::GeminiMcpUnregister)),
        button(recheck_content)
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(m.recheck_enabled.then_some(Message::GeminiMcpRecheck)),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    if m.show_install {
        buttons = buttons.push(
            button(text("설치 페이지 열기").size(theme::SMALL))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press(Message::GeminiOpenEgoInstall),
        );
    }

    let mut body = column![
        crate::views::heading(mode, "Gemini 웹 MCP"),
        text(INTRO)
            .size(theme::SMALL)
            .color(p.text_muted)
            .wrapping(Wrapping::WordOrGlyph),
        text(NO_SERVER_NOTE)
            .size(theme::SMALL)
            .color(p.text_dim)
            .wrapping(Wrapping::WordOrGlyph),
        text(SCAN_AUTO_SETUP_NOTE)
            .size(theme::SMALL)
            .color(p.text_dim)
            .wrapping(Wrapping::WordOrGlyph),
        status(m.registration),
        status(m.login),
    ]
    .spacing(6);
    if let Some(hint) = m.hint {
        body = body.push(
            text(hint)
                .size(theme::SMALL)
                .color(p.text_muted)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }
    body = body.push(buttons.wrap().vertical_spacing(6));

    if let Some((scan_text, scan_tone)) = m.scan {
        body = body.push(status_line(mode, scan_text, scan_tone, theme::SMALL));
    }
    if let Some((refresh_text, refresh_tone)) = m.usage_refresh {
        body = body.push(status_line(mode, refresh_text, refresh_tone, theme::SMALL));
    }

    if let Some(saving) = m.accounts_busy {
        body = body.push(busy::inline(mode, saving, theme::SMALL));
    }
    if let Some(err) = m.accounts_error {
        body = body.push(
            text(err)
                .size(theme::SMALL)
                .color(tone_color(mode, Tone::Bad))
                .wrapping(Wrapping::WordOrGlyph),
        );
    } else if let Some(empty) = m.accounts_empty_note {
        body = body.push(
            text(empty)
                .size(theme::SMALL)
                .color(p.text_muted)
                .wrapping(Wrapping::WordOrGlyph),
        );
    } else if !m.accounts.is_empty() {
        let mut accounts_col = column![].spacing(4);
        for acc in m.accounts {
            let profile_id = acc.profile_id;
            let toggle_msg = acc
                .toggle_enabled
                .then(|| Message::GeminiAccountToggle(profile_id.clone(), !acc.enabled));
            let up_msg = acc.move_up_enabled.then(|| {
                Message::GeminiAccountMove(profile_id.clone(), acc.priority.saturating_sub(1))
            });
            let down_msg = acc
                .move_down_enabled
                .then(|| Message::GeminiAccountMove(profile_id, acc.priority + 1));

            let line = row![
                text(acc.summary)
                    .size(theme::SMALL)
                    .color(if acc.enabled { p.text } else { p.text_muted })
                    .wrapping(Wrapping::WordOrGlyph),
                text(acc.status_label)
                    .size(theme::SMALL)
                    .color(tone_color(mode, acc.status_tone))
                    .wrapping(Wrapping::WordOrGlyph),
                button(text(acc.toggle_label).size(theme::SMALL))
                    .padding([3, 8])
                    .style(theme::btn_secondary(mode))
                    .on_press_maybe(toggle_msg),
                button(text("↑").size(theme::SMALL))
                    .padding([3, 7])
                    .style(theme::btn_secondary(mode))
                    .on_press_maybe(up_msg),
                button(text("↓").size(theme::SMALL))
                    .padding([3, 7])
                    .style(theme::btn_secondary(mode))
                    .on_press_maybe(down_msg),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .wrap()
            .vertical_spacing(4);

            let gauges_row = row![
                crate::views::dashboard::gauge_widget(mode, &acc.gauges[0]),
                crate::views::dashboard::gauge_widget(mode, &acc.gauges[1]),
            ]
            .spacing(16)
            .width(Length::Fill);

            let mut acc_col = column![line, gauges_row].spacing(6).width(Length::Fill);

            let mut meta_parts: Vec<String> = Vec::new();
            if let Some(daily) = acc.daily_remaining_label {
                meta_parts.push(daily);
            }
            if let Some(locked) = acc.locked_modes_label {
                meta_parts.push(locked);
            }
            if let Some(fetched) = acc.fetched_label {
                meta_parts.push(fetched);
            }
            if !meta_parts.is_empty() {
                let meta_color = if acc.usage_stale {
                    p.text_dim
                } else {
                    p.text_muted
                };
                acc_col = acc_col.push(
                    text(meta_parts.join(" · "))
                        .size(theme::SMALL)
                        .color(meta_color)
                        .wrapping(Wrapping::WordOrGlyph),
                );
            }
            if let Some(err) = acc.usage_error {
                acc_col = acc_col.push(
                    text(err)
                        .size(theme::SMALL)
                        .color(tone_color(mode, Tone::Attention))
                        .wrapping(Wrapping::WordOrGlyph),
                );
            }

            accounts_col = accounts_col.push(
                container(acc_col)
                    .width(Length::Fill)
                    .padding([8, 10])
                    .style(theme::subtle_box_style(mode)),
            );
        }
        body = body.push(accounts_col);
    }

    // While saving, the ring sits inside the button, right before "항상 중계 저장 중…".
    let relay_default_content: Element<'a, Message, iced::Theme, R> = if m.relay_default_busy {
        row![
            busy::spinner(12.0, p.accent),
            text(m.relay_default_label).size(theme::SMALL)
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        .into()
    } else {
        text(m.relay_default_label).size(theme::SMALL).into()
    };
    let relay_default_btn = if m.relay_default_on {
        button(relay_default_content)
            .padding([4, 10])
            .style(theme::btn_choice(mode, true))
            .on_press_maybe(
                m.relay_default_enabled
                    .then_some(Message::GeminiRelayDefaultToggle(false)),
            )
    } else {
        button(relay_default_content)
            .padding([4, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(
                m.relay_default_enabled
                    .then_some(Message::GeminiRelayDefaultToggle(true)),
            )
    };
    let relay_row = row![
        status(m.relay),
        button(text("중계 설치").size(theme::SMALL))
            .padding([4, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe(m.relay_install_enabled.then_some(Message::GeminiRelayInstall)),
        button(text("중계 해제").size(theme::SMALL))
            .padding([4, 10])
            .style(theme::btn_danger(mode))
            .on_press_maybe(
                m.relay_uninstall_enabled
                    .then_some(Message::GeminiRelayUninstall)
            ),
        relay_default_btn,
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .wrap()
    .vertical_spacing(4);
    body = body.push(relay_row);
    if let Some(relay_hint) = m.relay_hint {
        body = body.push(
            text(relay_hint)
                .size(theme::SMALL)
                .color(p.text_muted)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }
    if let Some(cmds) = m.relay_model_commands {
        body = body.push(
            text(cmds)
                .size(theme::SMALL)
                .color(p.text_muted)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }

    container(body)
        .width(Length::Fill)
        .padding(16)
        .style(theme::card_style(mode))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{GeminiAccountsScanOutcome, GeminiMcpRegistration, GeminiMcpStatusVm};
    use teamproxy_core::gemini_mcp::{
        AccountMode, BudgetWarningLevel, RelaySessionState, RelayStatus,
    };

    fn sample_relay(agy_available: bool, installed: bool, enabled: bool) -> RelayStatus {
        sample_relay_with_models(agy_available, installed, enabled, &[])
    }

    fn sample_relay_with_models(
        agy_available: bool,
        installed: bool,
        enabled: bool,
        model_commands: &[&str],
    ) -> RelayStatus {
        RelayStatus {
            plugin_name: teamproxy_core::gemini_mcp::relay::PLUGIN_NAME.to_string(),
            agy_available,
            staged: installed,
            installed,
            enabled,
            detail: String::new(),
            model_commands: model_commands.iter().copied().map(str::to_string).collect(),
            status_error: None,
        }
    }

    fn sample_account(
        id: &str,
        name: &str,
        masked_email: &str,
        mode: AccountMode,
        priority: usize,
    ) -> AccountPublicView {
        AccountPublicView {
            n: priority,
            profile_id: id.to_string(),
            profile_name: name.to_string(),
            masked_email: masked_email.to_string(),
            mode,
            enabled: true,
            priority,
            status: AccountHealth::Ready,
            status_reason: String::new(),
            model_count: 3,
            models: Vec::new(),
            last_checked_ms: 1_700_000_000_000,
            usage: None,
            auto_select_note: None,
        }
    }

    /// #98 audit atq9pwf 중간 2: a `Ready` account moved behind the healthy ones says so on its
    /// row; once the mark is gone the row is unchanged.
    #[test]
    fn account_row_shows_auto_select_mark_even_when_ready() {
        use teamproxy_core::gemini_mcp::{AccountUsage, UnresolvedLimitSignal};
        let now_ms = teamproxy_core::config::now_ms();
        let mut acc = sample_account("Profile A", "알파", "al…@example.com", AccountMode::Agent, 1);
        acc.usage = Some(AccountUsage {
            daily_remaining: Some(9),
            fetched_at_ms: now_ms - 1_000,
            unresolved_limit_at_ms: Some(now_ms - 60_000),
            unresolved_limit_signal: Some(UnresolvedLimitSignal::Unknown),
            ..Default::default()
        });
        let row = account_row_model(&acc, 2, true, now_ms);
        assert_eq!(row.status_label, "정상");
        let label = row.locked_modes_label.as_deref().unwrap_or("");
        assert!(
            label.contains("자동 선택에서 뒤로 밀림") && label.contains("끄고 켜면 풀림"),
            "{label}"
        );
        if let Some(u) = acc.usage.as_mut() {
            u.unresolved_limit_at_ms = None;
            u.unresolved_limit_signal = None;
        }
        assert_eq!(account_row_model(&acc, 2, true, now_ms).locked_modes_label, None);
    }

    fn sample_three_accounts() -> Vec<AccountPublicView> {
        let a = sample_account("Profile A", "알파", "al…@example.com", AccountMode::Agent, 1);
        let mut b = sample_account("Profile B", "베타", "", AccountMode::Chat, 2);
        b.status = AccountHealth::NeedsLogin;
        b.model_count = 0;
        let mut c = sample_account("Profile C", "감마", "ga…@example.com", AccountMode::Chat, 3);
        c.enabled = false;
        c.status = AccountHealth::Error;
        c.model_count = 2;
        vec![a, b, c]
    }

    fn with_registration(reg: GeminiMcpRegistration) -> GeminiMcpUi {
        let mut ui = GeminiMcpUi::default();
        let seq = ui.begin_read().unwrap();
        ui.apply_status(
            seq,
            GeminiMcpStatusVm {
                registration: reg,
                ego_installed: true,
                accounts: Ok(Vec::new()),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            },
        );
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
            GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: false,
                accounts: Ok(Vec::new()),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            },
        );
        let m = card_model(&ui);
        assert_eq!(m.login.0, "로그인(EGO): EGO 브라우저가 설치되어 있지 않습니다");
        assert!(m.show_install && m.check_enabled);
        // The lookup never counts as a login check or scan.
        assert_eq!(ui.ego, EgoCheckState::NotChecked);
        assert_eq!(ui.accounts_scan, GeminiAccountsScanState::Idle);
    }

    #[test]
    fn running_actions_disable_their_buttons() {
        let mut ui = with_registration(Ok(Some(Registration::Missing)));
        assert!(card_model(&ui).recheck_enabled);
        ui.begin_action(GeminiRegAction::Register).unwrap();
        let m = card_model(&ui);
        assert_eq!(m.registration.0, "등록 상태: 등록하는 중…");
        assert!(
            !m.register_enabled
                && !m.unregister_enabled
                && !m.recheck_enabled
                && m.check_enabled
                && !m.scan_enabled
        );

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
        assert!(!m.check_enabled && !m.scan_enabled);
        assert!(m.login.0.starts_with("로그인(EGO): 확인 중"));

        let mut ui = with_registration(Ok(Some(Registration::Missing)));
        assert!(ui.begin_scan());
        let m = card_model(&ui);
        assert!(
            !m.check_enabled
                && !m.scan_enabled
                && !m.register_enabled
                && !m.unregister_enabled
                && !m.relay_install_enabled
                && !m.relay_uninstall_enabled
        );
        assert!(m.scan.unwrap().0.starts_with("EGO 프로필 찾는 중"));

        let mut ui_ours = with_registration(registered(true, false));
        assert!(ui_ours.begin_scan());
        let m_ours = card_model(&ui_ours);
        assert!(!m_ours.register_enabled && !m_ours.unregister_enabled);

        let mut ui = GeminiMcpUi::default();
        assert!(ui.begin_account_edit());
        let m = card_model(&ui);
        assert!(!m.scan_enabled && m.check_enabled);
    }

    #[test]
    fn account_rows_render_modes_health_tones_and_priority_bounds() {
        // Empty registry shows the muted empty note.
        let empty = card_model(&with_registration(Ok(Some(Registration::Missing))));
        assert!(empty.accounts.is_empty());
        assert_eq!(empty.accounts_empty_note, Some(ACCOUNTS_EMPTY_NOTE));
        assert_eq!(empty.accounts_error, None);

        // Three accounts: 1 Agent + 2 Chat, enabled/disabled, and priority edge buttons ↑/↓.
        let mut ui = with_registration(registered(true, false));
        ui.apply_scan(GeminiAccountsScanOutcome::Done {
            accounts: sample_three_accounts(),
            ready: 1,
            needs_login: 1,
            failed: 1,
            registration: None,
            relay: None,
            setup: None,
        });
        let m = card_model(&ui);
        assert_eq!(m.accounts_empty_note, None);
        assert_eq!(m.accounts_error, None);
        assert_eq!(
            m.scan,
            Some((
                "프로필 3개 확인됨 · 정상 1 · 로그인 필요 1 · 오류 1".to_string(),
                Tone::Attention
            ))
        );
        assert_eq!(m.accounts.len(), 3);

        let r1 = &m.accounts[0];
        assert_eq!(r1.summary, "#1 알파 · al…@example.com · [에이전트] · 모델 3개");
        assert_eq!((r1.status_label, r1.status_tone), ("정상", Tone::Good));
        assert_eq!(r1.toggle_label, "켜짐");
        assert!(r1.toggle_enabled && !r1.move_up_enabled && r1.move_down_enabled);

        let r2 = &m.accounts[1];
        assert_eq!(r2.summary, "#2 베타 · 로그인 미확인 · [일반 채팅] · 모델 0개");
        assert_eq!((r2.status_label, r2.status_tone), ("로그인 필요", Tone::Attention));
        assert_eq!(r2.toggle_label, "켜짐");
        assert!(r2.toggle_enabled && r2.move_up_enabled && r2.move_down_enabled);

        let r3 = &m.accounts[2];
        assert_eq!(r3.summary, "#3 감마 · ga…@example.com · [일반 채팅] · 모델 2개");
        assert_eq!((r3.status_label, r3.status_tone), ("꺼짐", Tone::Neutral));
        assert_eq!(r3.toggle_label, "꺼짐");
        assert!(r3.toggle_enabled && r3.move_up_enabled && !r3.move_down_enabled);

        // Remaining enabled health tones map to Attention / Bad / Neutral.
        for (health, expected_tone) in [
            (AccountHealth::RateLimited, Tone::Attention),
            (AccountHealth::AccountChanged, Tone::Attention),
            (AccountHealth::Blocked, Tone::Attention),
            (AccountHealth::Error, Tone::Bad),
            (AccountHealth::Unknown, Tone::Neutral),
        ] {
            let mut acc = sample_account("P", "이름", "u…@example.com", AccountMode::Agent, 1);
            acc.status = health;
            acc.model_count = 1;
            let row = account_row_model(&acc, 1, true, 1_700_000_000_000);
            assert_eq!(row.status_tone, expected_tone, "{health:?}");
            assert_eq!(row.status_label, health.label_ko());
        }

        // Busy editing disables toggle, priority, and scan buttons.
        assert!(ui.begin_account_edit());
        let busy = card_model(&ui);
        assert!(!busy.scan_enabled);
        for r in &busy.accounts {
            assert!(!r.toggle_enabled && !r.move_up_enabled && !r.move_down_enabled);
        }
    }

    #[test]
    fn scan_line_reflects_setup_outcomes_and_card_shows_auto_setup_note() {
        use crate::backend::{GeminiScanSetupOutcome, ScanMcpSetup};

        assert_eq!(
            SCAN_AUTO_SETUP_NOTE,
            "계정 찾기는 빠진 MCP 등록·중계 설치도 함께 합니다(끄려면 해제 버튼)"
        );

        let mut ui = with_registration(Ok(Some(Registration::Missing)));
        let active_reg = registered(true, false);

        // Fresh registration + relay install -> Good tone, both shown in one line.
        ui.apply_scan(GeminiAccountsScanOutcome::Done {
            accounts: sample_three_accounts(),
            ready: 3,
            needs_login: 0,
            failed: 0,
            registration: Some(active_reg.clone()),
            relay: Some(Box::new(sample_relay_with_models(
                true,
                true,
                true,
                &["/gemini-web-auto", "/gemini-web-carbon"],
            ))),
            setup: Some(GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::Registered,
                relay: Some(ScanRelaySetup::Installed { model_commands: 2 }),
            }),
        });
        let m = card_model(&ui);
        assert_eq!(m.registration, ("등록 상태: 등록됨".to_string(), Tone::Good));
        assert_eq!(
            m.scan,
            Some((
                "계정 3개 · MCP 등록함 · 중계 설치함(명령 2개)".to_string(),
                Tone::Good
            ))
        );

        // Already configured + refreshed -> Good tone.
        ui.apply_scan(GeminiAccountsScanOutcome::Done {
            accounts: sample_three_accounts(),
            ready: 3,
            needs_login: 0,
            failed: 0,
            registration: Some(active_reg.clone()),
            relay: Some(Box::new(sample_relay(true, true, true))),
            setup: Some(GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::AlreadyConfigured,
                relay: Some(ScanRelaySetup::Refreshed { model_commands: 0 }),
            }),
        });
        assert_eq!(
            card_model(&ui).scan,
            Some(("계정 3개 · 이미 설정됨 · 명령 갱신".to_string(), Tone::Good))
        );

        // Missing agy -> Attention tone with skip notice.
        ui.apply_scan(GeminiAccountsScanOutcome::Done {
            accounts: sample_three_accounts(),
            ready: 3,
            needs_login: 0,
            failed: 0,
            registration: Some(active_reg),
            relay: Some(Box::new(sample_relay(false, false, false))),
            setup: Some(GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::Registered,
                relay: Some(ScanRelaySetup::SkippedNoAgy),
            }),
        });
        assert_eq!(
            card_model(&ui).scan,
            Some((
                "계정 3개 · MCP 등록함 · Antigravity가 없어 중계 설치를 건너뜀".to_string(),
                Tone::Attention
            ))
        );

        // MCP registration failure -> Bad tone.
        ui.apply_scan(GeminiAccountsScanOutcome::Done {
            accounts: sample_three_accounts(),
            ready: 3,
            needs_login: 0,
            failed: 0,
            registration: Some(Ok(Some(Registration::Conflict {
                reason: "남의 항목".to_string(),
            }))),
            relay: None,
            setup: Some(GeminiScanSetupOutcome {
                mcp: ScanMcpSetup::Failed("남의 항목".to_string()),
                relay: None,
            }),
        });
        let m_fail = card_model(&ui);
        assert_eq!(
            m_fail.scan,
            Some(("계정 3개 · MCP 등록 실패: 남의 항목".to_string(), Tone::Bad))
        );
        assert_eq!(m_fail.registration.1, Tone::Bad);
    }

    #[test]
    fn relay_states_and_button_enablement() {
        let unread = card_model(&GeminiMcpUi::default());
        assert_eq!(
            unread.relay,
            ("중계 모드(Antigravity): 아직 확인하지 않음".to_string(), Tone::Neutral)
        );
        assert!(!unread.relay_install_enabled && !unread.relay_uninstall_enabled);
        assert_eq!(unread.relay_hint, None);
        assert_eq!(unread.relay_model_commands, None);

        let mut reading = GeminiMcpUi::default();
        reading.begin_read().unwrap();
        assert_eq!(
            card_model(&reading).relay,
            ("중계 모드(Antigravity): 확인 중…".to_string(), Tone::Busy)
        );

        let with_relay = |relay: RelayStatus| {
            let mut ui = GeminiMcpUi::default();
            let seq = ui.begin_read().unwrap();
            ui.apply_status(
                seq,
                GeminiMcpStatusVm {
                    registration: Ok(Some(Registration::Missing)),
                    ego_installed: true,
                    accounts: Ok(Vec::new()),
                    relay,
                    relay_default: RelaySessionState::default(),
                },
            );
            ui
        };

        let no_agy = card_model(&with_relay(sample_relay(false, false, false)));
        assert_eq!(
            no_agy.relay,
            ("중계 모드(Antigravity): agy CLI를 찾지 못했습니다".to_string(), Tone::Attention)
        );
        assert!(!no_agy.relay_install_enabled && !no_agy.relay_uninstall_enabled);
        assert_eq!(no_agy.relay_model_commands, None);

        let not_installed = card_model(&with_relay(sample_relay(true, false, false)));
        assert_eq!(
            not_installed.relay,
            ("중계 모드(Antigravity): 설치 안 됨".to_string(), Tone::Neutral)
        );
        assert!(not_installed.relay_install_enabled && !not_installed.relay_uninstall_enabled);
        assert_eq!(not_installed.relay_model_commands, None);

        let disabled = card_model(&with_relay(sample_relay(true, true, false)));
        assert_eq!(
            disabled.relay,
            ("중계 모드(Antigravity): 설치됨(꺼짐)".to_string(), Tone::Attention)
        );
        assert!(disabled.relay_install_enabled && disabled.relay_uninstall_enabled);
        assert_eq!(disabled.relay_hint, None);
        assert_eq!(disabled.relay_model_commands, None);

        let mut active_ui = with_relay(sample_relay(true, true, true));
        let active = card_model(&active_ui);
        assert_eq!(
            active.relay,
            ("중계 모드(Antigravity): 설치됨(켜짐)".to_string(), Tone::Good)
        );
        assert!(!active.relay_install_enabled && active.relay_uninstall_enabled);
        assert_eq!(active.relay_hint, Some(RELAY_HINT));
        assert!(RELAY_HINT.contains("/gemini-web-effort"));
        assert_eq!(
            active.relay_model_commands.as_deref(),
            Some("모델 바로가기: 없음 · 「EGO에서 계정 찾기」 후 자동 생성됩니다")
        );

        let mut active_models_ui = with_relay(sample_relay_with_models(
            true,
            true,
            true,
            &["/gemini-web-auto", "/gemini-web-carbon"],
        ));
        let active_models = card_model(&active_models_ui);
        assert_eq!(
            active_models.relay_model_commands.as_deref(),
            Some("모델 바로가기: /gemini-web-auto · /gemini-web-carbon")
        );
        assert!(active_models_ui.begin_relay_action(GeminiRelayAction::Uninstall));
        assert_eq!(card_model(&active_models_ui).relay_model_commands, None);

        assert!(active_ui.begin_relay_action(GeminiRelayAction::Uninstall));
        let uninstalling = card_model(&active_ui);
        assert_eq!(
            uninstalling.relay,
            ("중계 모드(Antigravity): 해제하는 중…".to_string(), Tone::Busy)
        );
        assert!(!uninstalling.relay_install_enabled && !uninstalling.relay_uninstall_enabled);
        assert_eq!(uninstalling.relay_model_commands, None);

        let mut installing_ui = with_relay(sample_relay(true, false, false));
        assert!(installing_ui.begin_relay_action(GeminiRelayAction::Install));
        let installing = card_model(&installing_ui);
        assert_eq!(
            installing.relay,
            ("중계 모드(Antigravity): 설치하는 중…".to_string(), Tone::Busy)
        );
        assert!(
            !installing.relay_install_enabled
                && !installing.relay_uninstall_enabled
                && !installing.scan_enabled
        );
        assert_eq!(installing.relay_model_commands, None);

        // Scanning accounts disables relay install/uninstall buttons to prevent races.
        let mut scanning_ui = with_relay(sample_relay(true, true, true));
        assert!(scanning_ui.begin_scan());
        let scanning_model = card_model(&scanning_ui);
        assert!(!scanning_model.relay_install_enabled && !scanning_model.relay_uninstall_enabled);

        // Legacy accounts lacking englishTitle surface a rescan hint alongside model commands.
        let mut legacy_ui = with_relay(sample_relay_with_models(
            true,
            true,
            true,
            &["/gemini-web-ultra"],
        ));
        let mut legacy_acc = sample_account("P", "알파", "al…@example.com", AccountMode::Agent, 1);
        legacy_acc.models = vec![teamproxy_core::gemini_mcp::AccountModelSummary {
            id: "95a4c0abcba24364".to_string(),
            title: "카본".to_string(),
            english_title: None,
            mode_category: Some("MODE_CATEGORY_ULTRA".to_string()),
        }];
        legacy_ui.accounts = Some(Ok(vec![legacy_acc]));
        assert!(
            card_model(&legacy_ui)
                .relay_model_commands
                .unwrap()
                .contains("EGO에서 계정 찾기")
        );
    }

    #[test]
    fn relay_default_button_states_and_hint_branches() {
        // Unread state: disabled button, OFF label, no hint.
        let unread = card_model(&GeminiMcpUi::default());
        assert!(!unread.relay_default_on);
        assert_eq!(unread.relay_default_label, "항상 중계: 꺼짐");
        assert!(!unread.relay_default_enabled);
        assert_eq!(unread.relay_hint, None);

        // Loaded with relay not installed and always-relay OFF.
        let mut ui = GeminiMcpUi::default();
        let seq = ui.begin_read().unwrap();
        ui.apply_status(
            seq,
            GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Ok(Vec::new()),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            },
        );
        let off = card_model(&ui);
        assert!(!off.relay_default_on);
        assert_eq!(off.relay_default_label, "항상 중계: 꺼짐");
        assert!(off.relay_default_enabled);
        assert_eq!(off.relay_hint, None);

        // Saving in flight disables the button and shows the saving label.
        assert!(ui.begin_relay_default_edit());
        let saving = card_model(&ui);
        assert_eq!(saving.relay_default_label, "항상 중계 저장 중…");
        assert!(!saving.relay_default_enabled);

        // Saved ON while plugin is not installed -> needs-install hint.
        let on_state = RelaySessionState {
            enabled: true,
            ..Default::default()
        };
        ui.apply_relay_default_edit(&Ok(on_state.clone()));
        let on_uninstalled = card_model(&ui);
        assert!(on_uninstalled.relay_default_on);
        assert_eq!(on_uninstalled.relay_default_label, "항상 중계: 켜짐");
        assert!(on_uninstalled.relay_default_enabled);
        assert_eq!(on_uninstalled.relay_hint, Some(RELAY_DEFAULT_NEEDS_INSTALL_HINT));

        // Installed but disabled plugin + always-relay ON -> disabled hint.
        ui.relay = Some(sample_relay(true, true, false));
        assert_eq!(
            card_model(&ui).relay_hint,
            Some(RELAY_DEFAULT_DISABLED_HINT)
        );

        // Active plugin + always-relay ON -> always-relay active hint.
        ui.relay = Some(sample_relay(true, true, true));
        let on_active = card_model(&ui);
        assert!(on_active.relay_default_on);
        assert_eq!(on_active.relay_default_label, "항상 중계: 켜짐");
        assert!(on_active.relay_default_enabled);
        assert_eq!(on_active.relay_hint, Some(RELAY_DEFAULT_ON_HINT));
        assert!(RELAY_DEFAULT_ON_HINT.contains("자동 실행 포함"));
        assert!(RELAY_DEFAULT_ON_HINT.contains("하나씩 처리"));
        assert!(RELAY_DEFAULT_ON_HINT.contains("TEAMPROXY_GEMINI_RELAY=off"));

        // Active plugin + always-relay OFF -> standard per-conversation relay hint.
        ui.apply_relay_default_edit(&Ok(RelaySessionState::default()));
        let off_active = card_model(&ui);
        assert!(!off_active.relay_default_on);
        assert_eq!(off_active.relay_default_label, "항상 중계: 꺼짐");
        assert!(off_active.relay_default_enabled);
        assert_eq!(off_active.relay_hint, Some(RELAY_HINT));

        // Relay install/uninstall in flight hides relay_hint even when always-relay is ON.
        ui.apply_relay_default_edit(&Ok(on_state));
        assert!(ui.begin_relay_action(GeminiRelayAction::Uninstall));
        assert_eq!(card_model(&ui).relay_hint, None);
    }

    #[test]
    fn relay_default_inactive_hint_distinguishes_no_agy_status_error_disabled_and_uninstalled() {
        let mut ui = GeminiMcpUi {
            relay_default: Some(RelaySessionState {
                enabled: true,
                ..Default::default()
            }),
            relay: Some(sample_relay(false, false, false)),
            ..Default::default()
        };

        // 1) agy unavailable
        let no_agy = card_model(&ui).relay_hint.expect("no-agy hint");
        assert!(
            no_agy.contains("Antigravity CLI(agy)가 설치되지 않아 중계를 사용할 수 없습니다"),
            "unexpected no-agy hint: {no_agy}"
        );

        // 2) status_error present
        let mut err_relay = sample_relay(true, false, false);
        err_relay.status_error = Some("agy plugin list 실패".to_string());
        ui.relay = Some(err_relay);
        let err_hint = card_model(&ui).relay_hint.expect("status-error hint");
        assert!(
            err_hint.contains("상태를 확인하지 못했습니다"),
            "unexpected status-error hint: {err_hint}"
        );
        // The status line says so too, whether or not 「항상 중계」 is on.
        ui.relay_default = Some(RelaySessionState::default());
        assert_eq!(
            card_model(&ui).relay,
            ("중계 모드(Antigravity): 상태를 확인하지 못함".to_string(), Tone::Attention)
        );
        ui.relay_default = Some(RelaySessionState { enabled: true, ..Default::default() });

        // 3) installed && !enabled
        ui.relay = Some(sample_relay(true, true, false));
        let disabled_hint = card_model(&ui).relay_hint.expect("disabled hint");
        assert!(
            disabled_hint.contains("중계 플러그인이 비활성화되어 있습니다"),
            "unexpected disabled hint: {disabled_hint}"
        );

        // 4) !installed
        ui.relay = Some(sample_relay(true, false, false));
        assert_eq!(
            card_model(&ui).relay_hint,
            Some(RELAY_DEFAULT_NEEDS_INSTALL_HINT)
        );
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
        let mut out = vec![
            INTRO.to_string(),
            NO_SERVER_NOTE.to_string(),
            SCAN_AUTO_SETUP_NOTE.to_string(),
            AFTER_REGISTER.to_string(),
            ACCOUNTS_EMPTY_NOTE.to_string(),
            RELAY_HINT.to_string(),
            RELAY_DEFAULT_ON_HINT.to_string(),
            RELAY_DEFAULT_NEEDS_INSTALL_HINT.to_string(),
            RELAY_DEFAULT_NO_AGY_HINT.to_string(),
            RELAY_DEFAULT_STATUS_ERROR_HINT.to_string(),
            RELAY_DEFAULT_DISABLED_HINT.to_string(),
            ACCOUNTS_SAVING.to_string(),
            "EGO에서 계정 찾기".to_string(),
            "사용량 새로고침".to_string(),
            "EGO 연결 확인".to_string(),
            "등록".to_string(),
            "다시 등록".to_string(),
            "해제".to_string(),
            "등록 새로고침".to_string(),
            "설치 페이지 열기".to_string(),
            "켜짐".to_string(),
            "꺼짐".to_string(),
            "↑".to_string(),
            "↓".to_string(),
            "중계 설치".to_string(),
            "중계 해제".to_string(),
            "항상 중계: 켜짐".to_string(),
            "항상 중계: 꺼짐".to_string(),
            "항상 중계 저장 중…".to_string(),
        ];
        for reg in regs {
            for check in checks.clone() {
                let mut ui = with_registration(reg.clone());
                out.push(card_model(&ui).login.0);
                ui.apply_check(check);
                let m = card_model(&ui);
                out.extend([m.registration.0, m.login.0, m.register_label.to_string()]);
            }
        }
        for outcome in [
            GeminiAccountsScanOutcome::Done {
                accounts: sample_three_accounts(),
                ready: 1,
                needs_login: 1,
                failed: 1,
                registration: None,
                relay: None,
                setup: None,
            },
            GeminiAccountsScanOutcome::Done {
                accounts: sample_three_accounts(),
                ready: 3,
                needs_login: 0,
                failed: 0,
                registration: Some(registered(true, false)),
                relay: Some(Box::new(sample_relay_with_models(
                    true,
                    true,
                    true,
                    &["/gemini-web-auto"],
                ))),
                setup: Some(crate::backend::GeminiScanSetupOutcome {
                    mcp: crate::backend::ScanMcpSetup::Registered,
                    relay: Some(ScanRelaySetup::Installed { model_commands: 1 }),
                }),
            },
            GeminiAccountsScanOutcome::Done {
                accounts: sample_three_accounts(),
                ready: 3,
                needs_login: 0,
                failed: 0,
                registration: Some(registered(true, false)),
                relay: Some(Box::new(sample_relay(false, false, false))),
                setup: Some(crate::backend::GeminiScanSetupOutcome {
                    mcp: crate::backend::ScanMcpSetup::AlreadyConfigured,
                    relay: Some(ScanRelaySetup::SkippedNoAgy),
                }),
            },
            GeminiAccountsScanOutcome::Done {
                accounts: sample_three_accounts(),
                ready: 3,
                needs_login: 0,
                failed: 0,
                registration: None,
                relay: None,
                setup: Some(crate::backend::GeminiScanSetupOutcome {
                    mcp: crate::backend::ScanMcpSetup::Failed("충돌".into()),
                    relay: None,
                }),
            },
            GeminiAccountsScanOutcome::Unavailable("없음".into()),
            GeminiAccountsScanOutcome::Failed("실패".into()),
        ] {
            let mut ui = with_registration(registered(true, false));
            assert!(ui.begin_scan());
            if let Some((line, _)) = card_model(&ui).scan {
                out.push(line);
            }
            ui.apply_scan(outcome);
            let m = card_model(&ui);
            if let Some((line, _)) = m.scan {
                out.push(line);
            }
            for acc in m.accounts {
                out.push(acc.summary);
                out.push(acc.status_label.to_string());
                out.push(acc.toggle_label.to_string());
                for g in acc.gauges {
                    out.push(g.label);
                    out.push(g.reset_text);
                    if let Some(note) = g.note {
                        out.push(note);
                    }
                }
                if let Some(daily) = acc.daily_remaining_label {
                    out.push(daily);
                }
                if let Some(locked) = acc.locked_modes_label {
                    out.push(locked);
                }
                if let Some(fetched) = acc.fetched_label {
                    out.push(fetched);
                }
                if let Some(err) = acc.usage_error {
                    out.push(err);
                }
            }
        }
        for outcome in [
            crate::backend::GeminiUsageRefreshOutcome::Done {
                accounts: sample_three_accounts(),
                total: 3,
                updated: 3,
                failed: 0,
            },
            crate::backend::GeminiUsageRefreshOutcome::Done {
                accounts: sample_three_accounts(),
                total: 3,
                updated: 2,
                failed: 1,
            },
            crate::backend::GeminiUsageRefreshOutcome::Done {
                accounts: sample_three_accounts(),
                total: 3,
                updated: 0,
                failed: 3,
            },
            crate::backend::GeminiUsageRefreshOutcome::Unavailable("없음".into()),
            crate::backend::GeminiUsageRefreshOutcome::Failed("오류".into()),
        ] {
            let mut ui = with_registration(registered(true, false));
            assert!(ui.begin_usage_refresh());
            if let Some((line, _)) = card_model(&ui).usage_refresh {
                out.push(line);
            }
            ui.apply_usage_refresh(outcome);
            if let Some((line, _)) = card_model(&ui).usage_refresh {
                out.push(line);
            }
        }
        let mut err_ui = GeminiMcpUi::default();
        let seq = err_ui.begin_read().unwrap();
        err_ui.apply_status(
            seq,
            GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Err("읽기 오류".into()),
                relay: sample_relay(false, false, false),
                relay_default: RelaySessionState::default(),
            },
        );
        if let Some(err) = card_model(&err_ui).accounts_error {
            out.push(err);
        }
        for relay in [
            sample_relay(false, false, false),
            sample_relay(true, false, false),
            sample_relay(true, true, false),
            sample_relay(true, true, true),
            sample_relay_with_models(
                true,
                true,
                true,
                &[
                    "/gemini-web-auto",
                    "/gemini-web-carbon",
                    "/gemini-web-hydrogen",
                    "/gemini-web-neon",
                ],
            ),
        ] {
            for default_on in [false, true] {
                let mut ui = GeminiMcpUi::default();
                let seq = ui.begin_read().unwrap();
                ui.apply_status(
                    seq,
                    GeminiMcpStatusVm {
                        registration: Ok(Some(Registration::Missing)),
                        ego_installed: true,
                        accounts: Ok(Vec::new()),
                        relay: relay.clone(),
                        relay_default: RelaySessionState {
                            enabled: default_on,
                            ..Default::default()
                        },
                    },
                );
                let m = card_model(&ui);
                out.push(m.relay.0);
                out.push(m.relay_default_label.to_string());
                if let Some(h) = m.relay_hint {
                    out.push(h.to_string());
                }
                if let Some(cmds) = m.relay_model_commands {
                    out.push(cmds);
                }
                assert!(ui.begin_relay_default_edit());
                out.push(card_model(&ui).relay_default_label.to_string());
                assert!(ui.begin_relay_action(GeminiRelayAction::Install));
                out.push(card_model(&ui).relay.0);
                ui.relay_action = Some(GeminiRelayAction::Uninstall);
                out.push(card_model(&ui).relay.0);
            }
        }
        out
    }

    /// Names of the lines/buttons that carry the rotating ring.
    fn busy_parts(m: &CardModel) -> Vec<&'static str> {
        let mut out = Vec::new();
        if m.registration.1 == Tone::Busy {
            out.push("registration");
        }
        if m.login.1 == Tone::Busy {
            out.push("login");
        }
        if m.scan.as_ref().is_some_and(|(_, t)| *t == Tone::Busy) {
            out.push("scan");
        }
        if m.usage_refresh.as_ref().is_some_and(|(_, t)| *t == Tone::Busy) {
            out.push("usage_refresh");
        }
        if m.accounts_busy.is_some() {
            out.push("accounts");
        }
        if m.relay.1 == Tone::Busy {
            out.push("relay");
        }
        if m.relay_default_busy {
            out.push("relay_default");
        }
        if m.recheck_busy {
            out.push("recheck");
        }
        out
    }

    fn loaded(reg: GeminiMcpRegistration, relay: RelayStatus) -> GeminiMcpUi {
        let mut ui = GeminiMcpUi::default();
        let seq = ui.begin_read().unwrap();
        ui.apply_status(
            seq,
            GeminiMcpStatusVm {
                registration: reg,
                ego_installed: true,
                accounts: Ok(sample_three_accounts()),
                relay,
                relay_default: RelaySessionState::default(),
            },
        );
        assert!(busy_parts(&card_model(&ui)).is_empty(), "a finished read leaves no ring");
        ui
    }

    #[test]
    fn registration_write_and_read_show_the_ring_until_they_end() {
        // 등록: busy line while running; success and failure both clear it.
        for result in [registered(true, false), Err("쓰기 실패".to_string())] {
            let mut ui = loaded(Ok(Some(Registration::Missing)), sample_relay(true, false, false));
            let seq = ui.begin_action(GeminiRegAction::Register).unwrap();
            let m = card_model(&ui);
            assert_eq!(m.registration, ("등록 상태: 등록하는 중…".to_string(), Tone::Busy));
            assert_eq!(busy_parts(&m), vec!["registration"]);
            assert!(ui.apply_action(seq, &result).is_some());
            let done = card_model(&ui);
            assert_ne!(done.registration.1, Tone::Busy);
            assert!(busy_parts(&done).is_empty());
        }

        // 해제.
        let mut ui = loaded(registered(true, false), sample_relay(true, false, false));
        let seq = ui.begin_action(GeminiRegAction::Unregister).unwrap();
        assert_eq!(
            card_model(&ui).registration,
            ("등록 상태: 해제하는 중…".to_string(), Tone::Busy)
        );
        ui.apply_action(seq, &Ok(Some(Registration::Missing)));
        assert_eq!(
            card_model(&ui).registration,
            ("등록 상태: 등록 안 됨".to_string(), Tone::Neutral)
        );

        // A re-read of a known state (pool select, back to the dashboard, 「등록 새로고침」) keeps
        // the known lines on screen and spins only in the 「등록 새로고침」 button.
        let mut ui = loaded(registered(true, false), sample_relay(true, true, true));
        let seq = ui.begin_read().unwrap();
        let m = card_model(&ui);
        assert_eq!(m.registration, ("등록 상태: 등록됨".to_string(), Tone::Good));
        assert_eq!(busy_parts(&m), vec!["recheck"]);
        assert!(!m.recheck_enabled);
        ui.apply_status(
            seq,
            GeminiMcpStatusVm {
                registration: registered(true, false),
                ego_installed: true,
                accounts: Ok(sample_three_accounts()),
                relay: sample_relay(true, true, true),
                relay_default: RelaySessionState::default(),
            },
        );
        let m = card_model(&ui);
        assert_eq!(m.registration, ("등록 상태: 등록됨".to_string(), Tone::Good));
        assert!(busy_parts(&m).is_empty());

        // First read: both unknown lines say 확인 중 with the ring.
        let mut ui = GeminiMcpUi::default();
        ui.begin_read().unwrap();
        assert_eq!(busy_parts(&card_model(&ui)), vec!["registration", "relay"]);

        // A stale read is dropped: the write that superseded it keeps its ring until it ends.
        let mut ui = loaded(Ok(Some(Registration::Missing)), sample_relay(true, false, false));
        let stale = ui.begin_read().unwrap();
        let seq = ui.begin_action(GeminiRegAction::Register).unwrap();
        ui.apply_status(
            stale,
            GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Ok(Vec::new()),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            },
        );
        assert_eq!(busy_parts(&card_model(&ui)), vec!["registration"]);
        assert_eq!(ui.apply_action(stale, &registered(true, false)), None, "old write id ignored");
        assert_eq!(busy_parts(&card_model(&ui)), vec!["registration"]);
        ui.apply_action(seq, &registered(true, false));
        assert!(busy_parts(&card_model(&ui)).is_empty());

        // A read superseded by a scan stops showing 확인 중 (the scan line has the ring).
        let mut ui = loaded(registered(true, false), sample_relay(true, true, true));
        ui.begin_read().unwrap();
        assert!(ui.begin_scan());
        let m = card_model(&ui);
        assert_eq!(m.registration, ("등록 상태: 등록됨".to_string(), Tone::Good));
        assert_eq!(busy_parts(&m), vec!["scan"]);
    }

    #[test]
    fn ego_check_and_scan_show_the_ring_until_any_outcome() {
        for outcome in [
            EgoCheckOutcome::Ready { models: 2 },
            EgoCheckOutcome::NeedsUser("로그인".to_string()),
            EgoCheckOutcome::Unavailable("없음".to_string()),
            EgoCheckOutcome::Failed("시간 초과".to_string()),
        ] {
            let mut ui = loaded(registered(true, false), sample_relay(true, false, false));
            assert!(ui.begin_check());
            let m = card_model(&ui);
            assert_eq!(
                m.login,
                ("로그인(EGO): 확인 중… (EGO 창이 열릴 수 있습니다)".to_string(), Tone::Busy)
            );
            assert_eq!(busy_parts(&m), vec!["login"]);
            ui.apply_check(outcome);
            assert!(busy_parts(&card_model(&ui)).is_empty());
        }

        for outcome in [
            GeminiAccountsScanOutcome::Done {
                accounts: sample_three_accounts(),
                ready: 3,
                needs_login: 0,
                failed: 0,
                registration: None,
                relay: None,
                setup: None,
            },
            GeminiAccountsScanOutcome::Unavailable("없음".to_string()),
            GeminiAccountsScanOutcome::Failed("실패".to_string()),
        ] {
            let mut ui = loaded(registered(true, false), sample_relay(true, false, false));
            assert!(ui.begin_scan());
            let m = card_model(&ui);
            assert_eq!(
                m.scan,
                Some((
                    "EGO 프로필 찾는 중… (EGO 창이 열릴 수 있습니다)".to_string(),
                    Tone::Busy
                ))
            );
            assert_eq!(busy_parts(&m), vec!["scan"]);
            ui.apply_scan(outcome);
            let done = card_model(&ui);
            assert!(done.scan.as_ref().is_some_and(|(_, t)| *t != Tone::Busy));
            assert!(busy_parts(&done).is_empty());
        }
    }

    #[test]
    fn account_edit_shows_a_saving_line_above_the_list_until_it_ends() {
        for result in [Ok(sample_three_accounts()), Err("저장 실패".to_string())] {
            let mut ui = loaded(registered(true, false), sample_relay(true, false, false));
            assert_eq!(card_model(&ui).accounts_busy, None);
            assert!(ui.begin_account_edit());
            let m = card_model(&ui);
            assert_eq!(m.accounts_busy, Some(ACCOUNTS_SAVING));
            assert_eq!(m.accounts.len(), 3, "the list stays under the saving line");
            assert_eq!(busy_parts(&m), vec!["accounts"]);
            ui.apply_account_edit(&result);
            let done = card_model(&ui);
            assert_eq!(done.accounts_busy, None);
            assert!(busy_parts(&done).is_empty());
        }
    }

    #[test]
    fn relay_install_and_always_relay_show_the_ring_until_they_end() {
        for (action, result) in [
            (GeminiRelayAction::Install, Ok(sample_relay(true, true, true))),
            (GeminiRelayAction::Install, Err("설치 실패".to_string())),
            (GeminiRelayAction::Uninstall, Ok(sample_relay(true, false, false))),
            (GeminiRelayAction::Uninstall, Err("해제 실패".to_string())),
        ] {
            let mut ui = loaded(registered(true, false), sample_relay(true, true, false));
            assert!(ui.begin_relay_action(action));
            let m = card_model(&ui);
            assert_eq!(m.relay.1, Tone::Busy);
            assert_eq!(busy_parts(&m), vec!["relay"]);
            assert_eq!(ui.apply_relay_action(&result), Some(action));
            assert!(busy_parts(&card_model(&ui)).is_empty(), "{action:?} {result:?}");
            // A second (late) result for the same job changes nothing.
            assert_eq!(ui.apply_relay_action(&result), None);
            assert!(busy_parts(&card_model(&ui)).is_empty());
        }

        for result in [
            Ok(RelaySessionState {
                enabled: true,
                ..Default::default()
            }),
            Err("저장 실패".to_string()),
        ] {
            let mut ui = loaded(registered(true, false), sample_relay(true, true, true));
            assert!(ui.begin_relay_default_edit());
            let m = card_model(&ui);
            assert!(m.relay_default_busy && !m.relay_default_enabled);
            assert_eq!(m.relay_default_label, "항상 중계 저장 중…");
            assert_eq!(busy_parts(&m), vec!["relay_default"]);
            ui.apply_relay_default_edit(&result);
            let done = card_model(&ui);
            assert!(!done.relay_default_busy && done.relay_default_enabled);
            assert!(busy_parts(&done).is_empty());
        }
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
    fn account_row_usage_models_gauges_meta_stale_and_errors() {
        use teamproxy_core::gemini_mcp::{
            AccountUsage, DisabledModeInfo, UsagePct, GEMINI_USAGE_STALE_MS,
        };

        let now_ms = 1_765_862_400_000i64; // deterministic reference timestamp

        // 1) No usage measured yet: both gauges show "미측정", no meta/error, not stale.
        let unmeasured = sample_account("P0", "미측정계정", "u0…@example.com", AccountMode::Agent, 1);
        let r0 = account_row_model(&unmeasured, 1, true, now_ms);
        assert_eq!(r0.gauges[0].label, "5시간(Ses)");
        assert_eq!(r0.gauges[0].percent, None);
        assert_eq!(r0.gauges[0].note.as_deref(), Some("미측정"));
        assert_eq!(r0.gauges[1].label, "주간(Wk)");
        assert_eq!(r0.gauges[1].percent, None);
        assert_eq!(r0.gauges[1].note.as_deref(), Some("미측정"));
        assert_eq!(r0.daily_remaining_label, None);
        assert_eq!(r0.locked_modes_label, None);
        assert_eq!(r0.fetched_label, None);
        assert!(!r0.usage_stale);
        assert_eq!(r0.usage_error, None);

        // 2) Fresh usage (< 30 min): gauges, reset texts, daily remaining, locked modes, fresh timestamp.
        let five_reset = now_ms + 2 * 3_600_000 + 15 * 60_000;
        let weekly_reset = now_ms + 3 * 86_400_000 + 4 * 3_600_000;
        let refill_ts = now_ms + 90 * 60_000;
        let mut fresh_acc = sample_account("P1", "신선계정", "u1…@example.com", AccountMode::Agent, 1);
        fresh_acc.usage = Some(AccountUsage {
            five_hour: Some(UsageWindow {
                percent_used: UsagePct::from_bps(4250),
                remaining_credits: Some(575),
                reset_at_ms: Some(five_reset),
            }),
            weekly: Some(UsageWindow {
                percent_used: UsagePct::from_bps(1800),
                remaining_credits: Some(20_500),
                reset_at_ms: Some(weekly_reset),
            }),
            daily_remaining: Some(25),
            disabled_modes: vec![DisabledModeInfo {
                mode_category: "MODE_CATEGORY_ULTRA".to_string(),
                disabled_thinking_levels: vec!["THINKING_LEVEL_DEEP_THINK".to_string()],
                hosts: vec!["agent".to_string()],
                refill_at_ms: Some(refill_ts),
            }],
            fetched_at_ms: now_ms - 5 * 60_000,
            ..Default::default()
        });
        let r1 = account_row_model(&fresh_acc, 2, true, now_ms);
        assert_eq!(r1.gauges[0].label, "5시간(Ses)");
        assert_eq!(r1.gauges[0].percent, Some(42.5));
        assert_eq!(r1.gauges[0].reset_text, "2시간 15분 후 초기화");
        assert_eq!(r1.gauges[0].note, None);
        assert_eq!(r1.gauges[1].label, "주간(Wk)");
        assert_eq!(r1.gauges[1].percent, Some(18.0));
        assert_eq!(r1.gauges[1].reset_text, "3일 4시간 후 초기화");
        assert_eq!(r1.gauges[1].note, None);
        assert_eq!(r1.daily_remaining_label.as_deref(), Some("일일 남음 25회"));
        let locked = r1.locked_modes_label.as_deref().unwrap();
        assert!(locked.starts_with("잠긴 모드: "), "{locked}");
        assert!(locked.contains("Deep Think"), "{locked}");
        assert!(locked.contains("1시간 30분 뒤"), "{locked}");
        let fetched = r1.fetched_label.as_deref().unwrap();
        assert!(fetched.starts_with("읽은 시각 "), "{fetched}");
        assert!(!fetched.contains("오래됨"), "{fetched}");
        assert!(!r1.usage_stale);
        assert_eq!(r1.usage_error, None);

        // 3) Stale usage (>= 30 min) + Exhausted budget warning without disabled_modes.
        let mut stale_acc = sample_account("P2", "오래된계정", "u2…@example.com", AccountMode::Chat, 2);
        stale_acc.usage = Some(AccountUsage {
            five_hour: Some(UsageWindow {
                percent_used: UsagePct::FULL,
                remaining_credits: Some(0),
                reset_at_ms: Some(five_reset),
            }),
            weekly: None,
            budget_warning: BudgetWarningLevel::Exhausted,
            refill_at_ms: Some(refill_ts),
            fetched_at_ms: now_ms - GEMINI_USAGE_STALE_MS,
            ..Default::default()
        });
        let r2 = account_row_model(&stale_acc, 2, true, now_ms);
        assert!(r2.usage_stale, "30분 경과 시 stale 이어야 함");
        let stale_fetched = r2.fetched_label.as_deref().unwrap();
        assert!(stale_fetched.starts_with("읽은 시각 "), "{stale_fetched}");
        assert!(stale_fetched.ends_with(" · 오래됨"), "{stale_fetched}");
        let exhausted = r2.locked_modes_label.as_deref().unwrap();
        assert!(exhausted.starts_with("전체 한도 도달 · "), "{exhausted}");
        assert_eq!(r2.gauges[1].percent, None);
        assert_eq!(r2.gauges[1].note.as_deref(), Some("미측정"));

        // 4) Error-only usage: gauges show "읽기 실패" and usage_error holds the Korean error.
        let mut err_acc = sample_account("P3", "오류계정", "u3…@example.com", AccountMode::Agent, 3);
        err_acc.usage = Some(AccountUsage {
            last_error: Some("사용량을 읽지 못함(웹 쿼리 오류)".to_string()),
            ..Default::default()
        });
        let r3 = account_row_model(&err_acc, 3, true, now_ms);
        assert_eq!(r3.gauges[0].percent, None);
        assert_eq!(r3.gauges[0].note.as_deref(), Some("읽기 실패"));
        assert_eq!(r3.gauges[1].percent, None);
        assert_eq!(r3.gauges[1].note.as_deref(), Some("읽기 실패"));
        assert_eq!(r3.fetched_label, None);
        assert_eq!(
            r3.usage_error.as_deref(),
            Some("사용량을 읽지 못함(웹 쿼리 오류)")
        );

        // 5) Preserved prior measurements + refresh error keeps gauges and displays the error line.
        let mut kept_acc = fresh_acc.clone();
        kept_acc.usage.as_mut().unwrap().last_error =
            Some("사용량을 읽지 못함(응답 시간 초과)".to_string());
        let r4 = account_row_model(&kept_acc, 1, true, now_ms);
        assert_eq!(r4.gauges[0].percent, Some(42.5));
        assert_eq!(r4.gauges[1].percent, Some(18.0));
        assert_eq!(
            r4.usage_error.as_deref(),
            Some("사용량을 읽지 못함(응답 시간 초과)")
        );
    }

    #[test]
    fn usage_refresh_button_enablement_and_status_lines() {
        use crate::backend::GeminiUsageRefreshOutcome;

        // Empty registry -> "사용량 새로고침" disabled.
        let empty = with_registration(registered(true, false));
        let m_empty = card_model(&empty);
        assert!(!m_empty.usage_refresh_enabled);
        assert_eq!(m_empty.usage_refresh, None);

        // With accounts -> enabled.
        let mut ui = with_registration(registered(true, false));
        ui.accounts = Some(Ok(sample_three_accounts()));
        let m_ready = card_model(&ui);
        assert!(m_ready.usage_refresh_enabled);

        // Refreshing disables usage refresh, check, scan, and per-account edit buttons.
        assert!(ui.begin_usage_refresh());
        let m_busy = card_model(&ui);
        assert!(!m_busy.usage_refresh_enabled);
        assert!(!m_busy.check_enabled);
        assert!(!m_busy.scan_enabled);
        for acc in &m_busy.accounts {
            assert!(!acc.toggle_enabled && !acc.move_up_enabled && !acc.move_down_enabled);
        }
        assert!(m_busy
            .usage_refresh
            .as_ref()
            .is_some_and(|(s, t)| s.contains("사용량 읽는 중") && *t == Tone::Busy));
        assert_eq!(busy_parts(&m_busy), vec!["usage_refresh"]);

        // Done (all succeeded) -> Good tone, button re-enabled.
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Done {
            accounts: sample_three_accounts(),
            total: 3,
            updated: 3,
            failed: 0,
        });
        let m_ok = card_model(&ui);
        assert!(m_ok.usage_refresh_enabled);
        assert_eq!(
            m_ok.usage_refresh,
            Some(("사용량 새로고침 완료 · 3/3개 갱신".to_string(), Tone::Good))
        );

        // Done (partial failure) -> Attention tone.
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Done {
            accounts: sample_three_accounts(),
            total: 3,
            updated: 2,
            failed: 1,
        });
        assert_eq!(
            card_model(&ui).usage_refresh,
            Some((
                "사용량 일부 갱신 · 성공 2/3 · 실패 1".to_string(),
                Tone::Attention
            ))
        );

        // Done (all failed) -> Bad tone.
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Done {
            accounts: sample_three_accounts(),
            total: 3,
            updated: 0,
            failed: 3,
        });
        assert_eq!(
            card_model(&ui).usage_refresh,
            Some(("사용량을 읽지 못함 · 실패 3/3개".to_string(), Tone::Bad))
        );

        // Unavailable -> Attention tone + shows install page button.
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Unavailable("EGO 없음".into()));
        let m_unavail = card_model(&ui);
        assert!(m_unavail.show_install);
        assert!(m_unavail
            .usage_refresh
            .as_ref()
            .is_some_and(|(s, t)| s.contains("EGO 브라우저가 필요합니다") && *t == Tone::Attention));

        // Failed -> Bad tone.
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Failed("시간 초과".into()));
        assert_eq!(
            card_model(&ui).usage_refresh,
            Some(("사용량 새로고침 실패 — 시간 초과".to_string(), Tone::Bad))
        );

        // Other busy actions also disable "사용량 새로고침".
        assert!(ui.begin_check());
        assert!(!card_model(&ui).usage_refresh_enabled);
        ui.apply_check(EgoCheckOutcome::Ready { models: 3 });
        assert!(card_model(&ui).usage_refresh_enabled);

        assert!(ui.begin_account_edit());
        assert!(!card_model(&ui).usage_refresh_enabled);
        ui.apply_account_edit(&Err("취소".into()));
        assert!(card_model(&ui).usage_refresh_enabled);

        let reg_seq = ui.begin_action(GeminiRegAction::Unregister).unwrap();
        assert!(!card_model(&ui).usage_refresh_enabled);
        let _ = ui.apply_action(reg_seq, &registered(true, false));
        assert!(card_model(&ui).usage_refresh_enabled);
    }

    #[test]
    fn ego_unavailable_clears_when_another_action_or_status_confirms_ego() {
        use crate::backend::GeminiUsageRefreshOutcome;

        // 1) usage_refresh Unavailable -> scan Done clears usage_refresh and show_install.
        let mut ui = with_registration(registered(true, false));
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Unavailable("EGO 없음".into()));
        assert!(card_model(&ui).show_install);
        assert!(card_model(&ui).usage_refresh.is_some());
        ui.apply_scan(GeminiAccountsScanOutcome::Done {
            accounts: sample_three_accounts(),
            ready: 1,
            needs_login: 1,
            failed: 1,
            registration: None,
            relay: None,
            setup: None,
        });
        let m = card_model(&ui);
        assert!(!m.show_install);
        assert_eq!(m.usage_refresh, None);

        // 2) scan Unavailable -> usage_refresh Done clears scan and show_install.
        let mut ui = with_registration(registered(true, false));
        ui.apply_scan(GeminiAccountsScanOutcome::Unavailable("EGO 없음".into()));
        assert!(card_model(&ui).show_install);
        assert!(card_model(&ui).scan.is_some());
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Done {
            accounts: sample_three_accounts(),
            total: 3,
            updated: 3,
            failed: 0,
        });
        let m = card_model(&ui);
        assert!(!m.show_install);
        assert_eq!(m.scan, None);

        // 3) usage_refresh Unavailable -> apply_check(Ready) clears usage_refresh and show_install.
        let mut ui = with_registration(registered(true, false));
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Unavailable("EGO 없음".into()));
        assert!(card_model(&ui).show_install);
        assert!(card_model(&ui).usage_refresh.is_some());
        ui.apply_check(EgoCheckOutcome::Ready { models: 3 });
        let m = card_model(&ui);
        assert!(!m.show_install);
        assert_eq!(m.usage_refresh, None);

        // 4) ego Unavailable -> scan Done / usage_refresh Done resets ego to NotChecked.
        let mut ui = with_registration(registered(true, false));
        ui.apply_check(EgoCheckOutcome::Unavailable("EGO 없음".into()));
        assert!(card_model(&ui).show_install);
        ui.apply_scan(GeminiAccountsScanOutcome::Done {
            accounts: sample_three_accounts(),
            ready: 1,
            needs_login: 0,
            failed: 0,
            registration: None,
            relay: None,
            setup: None,
        });
        assert!(!card_model(&ui).show_install);
        assert_eq!(ui.ego, EgoCheckState::NotChecked);

        ui.apply_check(EgoCheckOutcome::Unavailable("EGO 없음".into()));
        assert!(card_model(&ui).show_install);
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Done {
            accounts: sample_three_accounts(),
            total: 3,
            updated: 3,
            failed: 0,
        });
        assert!(!card_model(&ui).show_install);
        assert_eq!(ui.ego, EgoCheckState::NotChecked);

        // 5) apply_status(ego_installed: true) clears stale Unavailable across all three fields.
        let mut ui = with_registration(registered(true, false));
        ui.apply_check(EgoCheckOutcome::Unavailable("EGO 없음".into()));
        ui.apply_scan(GeminiAccountsScanOutcome::Unavailable("EGO 없음".into()));
        ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Unavailable("EGO 없음".into()));
        assert!(card_model(&ui).show_install);
        let seq = ui.begin_read().unwrap();
        ui.apply_status(
            seq,
            GeminiMcpStatusVm {
                registration: registered(true, false),
                ego_installed: true,
                accounts: Ok(sample_three_accounts()),
                relay: sample_relay(true, false, false),
                relay_default: RelaySessionState::default(),
            },
        );
        let m = card_model(&ui);
        assert!(!m.show_install);
        assert_eq!(ui.ego, EgoCheckState::NotChecked);
        assert_eq!(m.scan, None);
        assert_eq!(m.usage_refresh, None);

        // 6) Defensive card_model check: ego_installed == Some(true) never lights show_install.
        let mut stale_ui = with_registration(registered(true, false));
        stale_ui.ego_installed = Some(true);
        stale_ui.usage_refresh = GeminiUsageRefreshState::Unavailable("잔재".into());
        assert!(!card_model(&stale_ui).show_install);
    }

    #[test]
    fn locked_modes_and_budget_exhausted_hide_after_refill_time() {
        use teamproxy_core::gemini_mcp::{AccountUsage, DisabledModeInfo};

        let now_ms = 1_765_862_400_000i64;

        // 1) disabled_modes whose refill_at_ms <= now_ms are hidden.
        for expired_ts in [now_ms, now_ms - 1, now_ms - 60_000] {
            let mut acc = sample_account("P1", "만료모드", "u1…@example.com", AccountMode::Agent, 1);
            acc.usage = Some(AccountUsage {
                disabled_modes: vec![DisabledModeInfo {
                    mode_category: "MODE_CATEGORY_ULTRA".to_string(),
                    disabled_thinking_levels: vec!["THINKING_LEVEL_DEEP_THINK".to_string()],
                    hosts: vec!["agent".to_string()],
                    refill_at_ms: Some(expired_ts),
                }],
                fetched_at_ms: now_ms - 120_000,
                ..Default::default()
            });
            let row = account_row_model(&acc, 1, true, now_ms);
            assert_eq!(
                row.locked_modes_label, None,
                "refill_at_ms={expired_ts} <= now_ms={now_ms} must hide disabled_modes"
            );
        }

        // 2) budget_warning == Exhausted with refill_at_ms <= now_ms or None is hidden.
        for expired_refill in [Some(now_ms), Some(now_ms - 1), None] {
            let mut acc = sample_account("P2", "만료한도", "u2…@example.com", AccountMode::Chat, 1);
            acc.usage = Some(AccountUsage {
                budget_warning: BudgetWarningLevel::Exhausted,
                refill_at_ms: expired_refill,
                fetched_at_ms: now_ms - 120_000,
                ..Default::default()
            });
            let row = account_row_model(&acc, 1, true, now_ms);
            assert_eq!(
                row.locked_modes_label, None,
                "refill_at_ms={expired_refill:?} must hide exhausted label"
            );
        }

        // 3) budget_warning == Exhausted with future refill_at_ms shows "전체 한도 도달 · …".
        let mut active_acc = sample_account("P3", "진행중한도", "u3…@example.com", AccountMode::Chat, 1);
        active_acc.usage = Some(AccountUsage {
            budget_warning: BudgetWarningLevel::Exhausted,
            refill_at_ms: Some(now_ms + 90 * 60_000),
            fetched_at_ms: now_ms - 60_000,
            ..Default::default()
        });
        let row = account_row_model(&active_acc, 1, true, now_ms);
        let label = row
            .locked_modes_label
            .as_deref()
            .expect("future refill_at_ms must show exhausted label");
        assert!(label.starts_with("전체 한도 도달 · "), "{label}");
    }

    #[test]
    fn quota_limited_until_is_shown_alongside_disabled_modes_or_budget_exhausted() {
        use teamproxy_core::gemini_mcp::{AccountUsage, BudgetWarningLevel, DisabledModeInfo};
        let now_ms = 1_800_000_000_000i64;
        let refill_ms = now_ms + 90 * 60_000;
        let quota_until_ms = now_ms + 120 * 60_000;

        // 1) disabled_modes + quota_limited_until_ms must show BOTH (matching CLI usage.rs).
        let mut with_disabled = sample_account("P4", "잠김+한도", "u4…@example.com", AccountMode::Agent, 1);
        with_disabled.usage = Some(AccountUsage {
            disabled_modes: vec![DisabledModeInfo {
                mode_category: "MODE_CATEGORY_ULTRA".to_string(),
                disabled_thinking_levels: vec!["THINKING_LEVEL_DEEP_THINK".to_string()],
                hosts: vec!["agent".to_string()],
                refill_at_ms: Some(refill_ms),
            }],
            refill_at_ms: Some(refill_ms),
            quota_limited_until_ms: Some(quota_until_ms),
            quota_limited_scope: Some(QuotaScope::Agent),
            fetched_at_ms: now_ms - 60_000,
            ..Default::default()
        });
        let row1 = account_row_model(&with_disabled, 1, true, now_ms);
        let label1 = row1.locked_modes_label.as_deref().expect("label expected");
        assert!(label1.contains("잠긴 모드:"), "must keep disabled modes label: {label1}");
        assert!(label1.contains("한도 도달"), "must also show quota_limited_until_ms: {label1}");

        // 2) budget_exhausted + quota_limited_until_ms must show BOTH.
        let mut with_budget = sample_account("P5", "예산+한도", "u5…@example.com", AccountMode::Chat, 1);
        with_budget.usage = Some(AccountUsage {
            budget_warning: BudgetWarningLevel::Exhausted,
            refill_at_ms: Some(refill_ms),
            quota_limited_until_ms: Some(quota_until_ms),
            quota_limited_scope: Some(QuotaScope::Query),
            fetched_at_ms: now_ms - 60_000,
            ..Default::default()
        });
        let row2 = account_row_model(&with_budget, 1, true, now_ms);
        let label2 = row2.locked_modes_label.as_deref().expect("label expected");
        assert!(label2.contains("전체 한도 도달"), "must keep budget exhausted label: {label2}");
        assert!(
            label2.matches("한도 도달").count() >= 2,
            "must include quota_limited_until_ms alongside budget_exhausted: {label2}"
        );
    }

    #[test]
    fn status_tones_differ_between_themes_and_from_each_other() {
        for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
            let colors = [Tone::Neutral, Tone::Good, Tone::Attention, Tone::Bad, Tone::Busy]
                .map(|t| tone_color(mode, t));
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

        /// Counts `ProgressBar` leaf widgets rendered by `dashboard::gauge_widget`:
        /// `(measured_girth_8, unmeasured_girth_6)`.
        fn count_gauge_progress_bars(layout: Layout<'_>) -> (usize, usize) {
            let mut children = layout.children().peekable();
            if children.peek().is_none() {
                let b = layout.bounds();
                if b.width > 20.0 {
                    if (b.height - 8.0).abs() < 0.1 {
                        return (1, 0);
                    }
                    if (b.height - 6.0).abs() < 0.1 {
                        return (0, 1);
                    }
                }
                return (0, 0);
            }
            let mut measured = 0;
            let mut unmeasured = 0;
            for child in children {
                let (m, u) = count_gauge_progress_bars(child);
                measured += m;
                unmeasured += u;
            }
            (measured, unmeasured)
        }

        /// Verifies no two sibling bounds inside any parent node overlap in 2D.
        fn assert_no_sibling_overlap(layout: Layout<'_>, ctx: &str) {
            let children: Vec<Layout<'_>> = layout.children().collect();
            for i in 0..children.len() {
                let a = children[i].bounds();
                for child_b in &children[(i + 1)..] {
                    let b = child_b.bounds();
                    if a.width > 0.5 && a.height > 0.5 && b.width > 0.5 && b.height > 0.5 {
                        let overlap_x = a.x < b.x + b.width - 0.5 && b.x < a.x + a.width - 0.5;
                        let overlap_y = a.y < b.y + b.height - 0.5 && b.y < a.y + a.height - 0.5;
                        assert!(
                            !(overlap_x && overlap_y),
                            "{ctx}: overlapping siblings {a:?} and {b:?}"
                        );
                    }
                }
            }
            for child in children {
                assert_no_sibling_overlap(child, ctx);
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

        /// Rings in the laid-out card: the only square widgets of a ring's size (12 or 13 px).
        fn rings(all: &[Rectangle]) -> usize {
            all.iter()
                .filter(|b| b.width == b.height && (b.width == 12.0 || b.width == 13.0))
                .count()
        }

        /// 「등록 새로고침」 on a card that already knows its state, through the real `update`:
        /// the press shows the ring and 「확인 중…」 in that button (the read runs `agy` for the
        /// relay status, up to seconds), the known lines stay, and the result clears it; a second
        /// press while it runs starts nothing.
        #[test]
        fn recheck_press_spins_in_its_button_until_the_result_arrives() {
            let mut st = crate::state::AppState::initial();
            st.selected_pool = teamproxy_core::config::PoolKind::Agy;
            st.gemini_mcp = loaded(registered(true, false), sample_relay(true, true, true));
            let status = || GeminiMcpStatusVm {
                registration: registered(true, false),
                ego_installed: true,
                accounts: Ok(sample_three_accounts()),
                relay: sample_relay(true, true, true),
                relay_default: RelaySessionState::default(),
            };
            assert_eq!(rings(&lay_out(AppThemeMode::Dark, &st.gemini_mcp, 560.0)), 0);

            let _ = st.update(Message::GeminiMcpRecheck);
            let seq = st.gemini_mcp.seq;
            let m = card_model(&st.gemini_mcp);
            assert!(m.recheck_busy && !m.recheck_enabled);
            assert_eq!(m.registration, ("등록 상태: 등록됨".to_string(), Tone::Good));
            assert_eq!(rings(&lay_out(AppThemeMode::Dark, &st.gemini_mcp, 560.0)), 1);
            let _ = st.update(Message::GeminiMcpRecheck);
            assert_eq!(st.gemini_mcp.seq, seq, "no second read while one runs");

            let _ = st.update(Message::GeminiMcpStatusLoaded(seq, Box::new(status())));
            let m = card_model(&st.gemini_mcp);
            assert!(!m.recheck_busy && m.recheck_enabled);
            assert_eq!(rings(&lay_out(AppThemeMode::Dark, &st.gemini_mcp, 560.0)), 0);

            // A read error ends it too (the line reports the error, the button comes back).
            let _ = st.update(Message::GeminiMcpRecheck);
            let seq = st.gemini_mcp.seq;
            let mut failed = status();
            failed.registration = Err("읽기 실패".to_string());
            let _ = st.update(Message::GeminiMcpStatusLoaded(seq, Box::new(failed)));
            assert!(!card_model(&st.gemini_mcp).recheck_busy);
            assert_eq!(rings(&lay_out(AppThemeMode::Dark, &st.gemini_mcp, 560.0)), 0);
        }

        #[test]
        fn every_busy_state_lays_out_with_its_ring_and_the_ring_goes_away() {
            let base = || {
                let mut ui = GeminiMcpUi::default();
                let seq = ui.begin_read().unwrap();
                ui.apply_status(
                    seq,
                    GeminiMcpStatusVm {
                        registration: registered(true, false),
                        ego_installed: true,
                        accounts: Ok(sample_three_accounts()),
                        relay: sample_relay(true, true, true),
                        relay_default: RelaySessionState::default(),
                    },
                );
                ui
            };
            let idle = base();
            type Start = fn(&mut GeminiMcpUi);
            let starts: [(&str, Start); 9] = [
                ("register", |ui| assert!(ui.begin_action(GeminiRegAction::Register).is_some())),
                ("unregister", |ui| assert!(ui.begin_action(GeminiRegAction::Unregister).is_some())),
                ("ego check", |ui| assert!(ui.begin_check())),
                ("scan", |ui| assert!(ui.begin_scan())),
                ("usage refresh", |ui| assert!(ui.begin_usage_refresh())),
                ("account edit", |ui| assert!(ui.begin_account_edit())),
                ("relay install", |ui| assert!(ui.begin_relay_action(GeminiRelayAction::Install))),
                ("relay uninstall", |ui| assert!(ui.begin_relay_action(GeminiRelayAction::Uninstall))),
                ("always-relay", |ui| assert!(ui.begin_relay_default_edit())),
            ];
            for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
                for width in [560.0, 300.0] {
                    assert_eq!(rings(&lay_out(mode, &idle, width)), 0, "idle card has no ring");
                    for (name, start) in starts {
                        let mut ui = base();
                        start(&mut ui);
                        assert_eq!(busy_parts(&card_model(&ui)).len(), 1, "{name}");
                        let all = lay_out(mode, &ui, width);
                        assert_eq!(rings(&all), 1, "{name}: one ring next to its line");
                        for b in &all {
                            assert!(b.x + b.width <= width + 0.5, "{name} {width}: {b:?} overflows");
                        }
                    }
                }
            }
            // A re-read of a known state spins once, in the 「등록 새로고침」 button; the first,
            // still unknown read spins on its two 「확인 중」 lines (not in the button).
            let mut ui = base();
            assert!(ui.begin_read().is_some());
            assert_eq!(rings(&lay_out(AppThemeMode::Dark, &ui, 560.0)), 1);
            let mut ui = GeminiMcpUi::default();
            assert!(ui.begin_read().is_some());
            assert_eq!(rings(&lay_out(AppThemeMode::Dark, &ui, 560.0)), 2);
            // After the job ends the ring is gone from the laid-out card.
            let mut ui = base();
            assert!(ui.begin_account_edit());
            assert_eq!(rings(&lay_out(AppThemeMode::Dark, &ui, 560.0)), 1);
            ui.apply_account_edit(&Err("실패".to_string()));
            assert_eq!(rings(&lay_out(AppThemeMode::Dark, &ui, 560.0)), 0);
        }

        #[test]
        fn card_reuses_dashboard_gauge_widget_and_renders_without_overlap_or_overflow() {
            use crate::backend::GeminiUsageRefreshOutcome;
            use teamproxy_core::gemini_mcp::{
                AccountUsage, DisabledModeInfo, UsagePct, GEMINI_USAGE_STALE_MS,
            };

            // Verify production code calls `dashboard::gauge_widget` and never builds a duplicate
            // progress bar widget locally.
            let src = include_str!("gemini_mcp.rs");
            let prod = src
                .split("#[cfg(test)]")
                .next()
                .expect("views/gemini_mcp.rs should have a #[cfg(test)] section");
            assert!(
                prod.contains("crate::views::dashboard::gauge_widget"),
                "views/gemini_mcp.rs must reuse dashboard::gauge_widget"
            );
            assert!(
                !prod.contains("progress_bar("),
                "views/gemini_mcp.rs must not build its own progress_bar widget"
            );

            let now_ms = 1_765_862_400_000i64;
            let mut accounts = sample_three_accounts();
            accounts[0].usage = Some(AccountUsage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(3500),
                    remaining_credits: Some(650),
                    reset_at_ms: Some(now_ms + 3 * 3_600_000),
                }),
                weekly: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(1200),
                    remaining_credits: Some(22_000),
                    reset_at_ms: Some(now_ms + 5 * 86_400_000),
                }),
                daily_remaining: Some(25),
                disabled_modes: vec![DisabledModeInfo {
                    mode_category: "MODE_CATEGORY_ULTRA".to_string(),
                    disabled_thinking_levels: vec!["THINKING_LEVEL_DEEP_THINK".to_string()],
                    hosts: vec!["agent".to_string()],
                    refill_at_ms: Some(now_ms + 2 * 3_600_000),
                }],
                fetched_at_ms: now_ms - 60_000,
                ..Default::default()
            });
            accounts[1].usage = Some(AccountUsage {
                five_hour: Some(UsageWindow {
                    percent_used: UsagePct::from_bps(9850),
                    remaining_credits: Some(15),
                    reset_at_ms: Some(now_ms + 30 * 60_000),
                }),
                weekly: Some(UsageWindow {
                    percent_used: UsagePct::FULL,
                    remaining_credits: Some(0),
                    reset_at_ms: Some(now_ms + 2 * 86_400_000),
                }),
                fetched_at_ms: now_ms - GEMINI_USAGE_STALE_MS - 60_000,
                last_error: Some("사용량을 읽지 못함(응답 시간 초과)".to_string()),
                ..Default::default()
            });
            accounts[2].usage = Some(AccountUsage {
                last_error: Some("사용량을 읽지 못함(로그인 필요)".to_string()),
                ..Default::default()
            });

            let mut ui = with_registration(registered(true, false));
            ui.apply_usage_refresh(GeminiUsageRefreshOutcome::Done {
                accounts,
                total: 3,
                updated: 2,
                failed: 1,
            });

            let model = card_model_at(&ui, now_ms);
            assert_eq!(model.accounts.len(), 3);
            assert!(!model.accounts[0].usage_stale);
            assert!(model.accounts[1].usage_stale);
            assert!(model.accounts[2].usage_error.is_some());

            // Cover 920px and 1100px windows (both direct card widths and main-pane widths after
            // sidebar + page padding) plus compact 300px width, in both Light and Dark themes.
            for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
                for width in [300.0, 560.0, 628.0, 808.0, 920.0, 1100.0] {
                    let mut root: Element<'_, Message, iced::Theme, ()> =
                        render_card(mode, card_model_at(&ui, now_ms));
                    let mut tree = Tree::new(root.as_widget());
                    let node = root.as_widget_mut().layout(
                        &mut tree,
                        &(),
                        &Limits::new(Size::ZERO, Size::new(width, 4000.0)),
                    );
                    let layout = Layout::new(&node);

                    let (measured_bars, unmeasured_bars) = count_gauge_progress_bars(layout);
                    assert_eq!(
                        (measured_bars, unmeasured_bars),
                        (4, 2),
                        "{mode:?} width={width}: expected 4 measured + 2 unmeasured gauge bars"
                    );

                    let mut all = Vec::new();
                    bounds_all(layout, &mut all);
                    for b in &all {
                        assert!(
                            b.x + b.width <= width + 0.5,
                            "{mode:?} width={width}: {b:?} overflows"
                        );
                    }
                    assert_no_sibling_overlap(layout, &format!("{mode:?} width={width}"));
                }
            }
        }

        #[test]
        fn card_fits_a_narrow_main_area_in_both_themes() {
            // The window's minimum width (920) minus the sidebar and the page padding.
            let narrow = 560.0;
            for default_on in [false, true] {
                let mut ui = GeminiMcpUi::default();
                let seq = ui.begin_read().unwrap();
                ui.apply_status(
                    seq,
                    GeminiMcpStatusVm {
                        registration: registered(false, false),
                        ego_installed: true,
                        accounts: Ok(sample_three_accounts()),
                        relay: sample_relay_with_models(
                            true,
                            true,
                            true,
                            &[
                                "/gemini-web-auto",
                                "/gemini-web-carbon",
                                "/gemini-web-hydrogen",
                                "/gemini-web-neon",
                            ],
                        ),
                        relay_default: RelaySessionState {
                            enabled: default_on,
                            ..Default::default()
                        },
                    },
                );
                ui.apply_scan(GeminiAccountsScanOutcome::Done {
                    accounts: sample_three_accounts(),
                    ready: 1,
                    needs_login: 1,
                    failed: 1,
                    registration: Some(registered(true, false)),
                    relay: None,
                    setup: Some(crate::backend::GeminiScanSetupOutcome {
                        mcp: crate::backend::ScanMcpSetup::Registered,
                        relay: Some(ScanRelaySetup::Installed { model_commands: 4 }),
                    }),
                });
                ui.apply_check(EgoCheckOutcome::Unavailable("없음".to_string()));
                let model = card_model(&ui);
                assert!(model.show_install, "all top action buttons are shown");
                assert_eq!(model.accounts.len(), 3, "three account rows are shown");
                assert!(model.scan.is_some(), "scan summary line is shown");
                assert!(model.relay_hint.is_some(), "relay status and hint are shown");
                assert!(
                    model.relay_model_commands.is_some(),
                    "relay model shortcuts line is shown"
                );
                assert_eq!(model.relay_default_on, default_on);
                for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
                    for width in [narrow, 300.0] {
                        let all = lay_out(mode, &ui, width);
                        assert!(all.len() > 20);
                        for b in &all {
                            assert!(
                                b.x + b.width <= width + 0.5,
                                "{mode:?} default_on={default_on} {width}: {b:?} overflows"
                            );
                        }
                    }
                }
            }
        }
    }
}
