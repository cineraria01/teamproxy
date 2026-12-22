//! Main Dashboard view: pool header with server controls, "지금" key numbers (current account,
//! usable accounts, in-flight requests, host), a separate "누적 사용" card, and ordered account
//! cards with quota gauges. The three kinds of numbers (in-flight, quota gauges, cumulative)
//! are never mixed in one figure.

use crate::backend::{
    pool_display_label, subscription_end_badge, AccountCardVm, GaugeVm, PoolDetailSnapshot,
    PoolUsageSummary, UsageOrigin, UsageSource, UsageVm,
};
use crate::state::{
    pending_upgrade_notice, should_show_onboarding_banner, shows_inline_reauth,
    shows_remove_button, AppState, Message, NavTab, RenameAccountState,
};
use crate::theme::{self, AppThemeMode};
use crate::views::ime_input::ime_input;
use crate::views::install::cli_install_controls;
use crate::views::usage::{
    empty_accounts_message, fmt_compact, fmt_last_used, source_label, tokens_unreported_total,
};
use iced::widget::text::{IntoFragment, Wrapping};
use iced::widget::{
    button, column, container, progress_bar, row, space, text, text_input, Container,
};
use iced::{Alignment, Color, Element, Length};
use teamproxy_core::cli_tools::external_cli_for_pool;
use teamproxy_core::config::PoolKind;

pub fn view(state: &AppState) -> Element<'_, Message> {
    view_with_renderer(state)
}

/// State of a pool whose config file cannot be read and whose server does not answer.
pub(crate) const CONFIG_ERROR_LABEL: &str = "설정 파일 오류";

pub(crate) fn view_with_renderer<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let d = &state.detail;
    let busy = state.busy_action.is_some();

    let is_remote_client = state.is_remote_client();

    // ── Header: pool name, server state, controls ────────────────────────
    let (status_text, status_fg, status_bg) = if d.running {
        let label = if is_remote_client {
            "원격 연결됨".to_string()
        } else {
            match d.pid {
                Some(pid) => format!("실행 중 · PID {pid}"),
                None => "실행 중".to_string(),
            }
        };
        (label, p.success, p.success_soft)
    } else if d.config_error.is_some() {
        (CONFIG_ERROR_LABEL.to_string(), p.warning, p.warning_soft)
    } else {
        let label = if is_remote_client { "원격 연결 끊김" } else { "중지됨" };
        (label.to_string(), p.text_muted, p.card_elevated)
    };
    let status_badge = container(
        row![
            container(space().width(7).height(7))
                .width(7)
                .height(7)
                .style(theme::dot_style(if d.running { p.success } else { p.text_dim })),
            text(status_text).size(12).color(status_fg),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    )
    .padding([4, 10])
    .style(theme::badge_style(status_bg, status_fg));

    let port_chip = chip(
        if is_remote_client {
            "원격".to_string()
        } else {
            format!("포트 {}", d.port)
        },
        p.accent,
        p.accent_soft,
    );

    let mut title_row = row![
        text(format!("{} 풀", pool_display_label(d.pool)))
            .size(24)
            .color(p.text),
        port_chip,
        status_badge,
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    if d.pool == PoolKind::Codex && state.codex_dot.is_enabled() {
        title_row = title_row.push(chip("Dot 연동 사용 중 · Codex 미사용", p.success, p.success_soft));
    }
    if let Some(notice) = pending_upgrade_notice(d.running, d.pending_upgrade.as_deref()) {
        title_row = title_row.push(chip(notice, p.warning, p.warning_soft));
    }
    let title_row = title_row.wrap().vertical_spacing(6);

    let mut header = column![
        title_row,
        text(pool_service_caption(d.pool)).size(13).color(p.text_muted),
    ]
    .spacing(6)
    .width(Length::Fill);
    if let Some(ref url) = d.remote.client_url {
        let local_note = if d.local_running {
            format!(" · 로컬 :{} 실행 중", d.port)
        } else {
            String::new()
        };
        header = header.push(
            text(format!("원격 서버 {url}{local_note}"))
                .size(12)
                .color(p.text_muted)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }

    let server_btns: Element<'a, Message, iced::Theme, R> = if is_remote_client {
        let mut r = row![].spacing(8);
        if !d.accounts.is_empty() {
            r = r.push(button(text("원격 설정").size(13))
                .padding([7, 12])
                .style(theme::btn_secondary(mode))
                .on_press(Message::SelectNav(NavTab::Remote)));
        }
        if d.local_running {
            r = r
                .push(
                    button(text("로컬 재시작").size(13))
                        .padding([7, 12])
                        .style(theme::btn_secondary(mode))
                        .on_press_maybe((!busy).then_some(Message::RestartServer)),
                )
                .push(
                    button(text("로컬 중지").size(13))
                        .padding([7, 12])
                        .style(theme::btn_danger(mode))
                        .on_press_maybe((!busy).then_some(Message::StopServer)),
                );
        } else {
            r = r.push(
                button(text("로컬 서버 시작").size(13))
                    .padding([7, 12])
                    .style(theme::btn_success(mode))
                    .on_press_maybe((!busy).then_some(Message::StartServer)),
            );
        }
        r.into()
    } else if d.running {
        row![
            button(text("재시작").size(13))
                .padding([7, 12])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then_some(Message::RestartServer)),
            button(text("중지").size(13))
                .padding([7, 12])
                .style(theme::btn_danger(mode))
                .on_press_maybe((!busy).then_some(Message::StopServer)),
        ]
        .spacing(8)
        .into()
    } else {
        button(text("서버 시작").size(13))
            .padding([7, 14])
            .style(theme::btn_success(mode))
            .on_press_maybe((!busy).then_some(Message::StartServer))
            .into()
    };

    let toolbar = row![
        server_btns,
        space::horizontal(),
        button(text("사용량 새로고침").size(13))
            .padding([7, 12])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!busy).then_some(Message::ReloadPool)),
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .width(Length::Fill)
    .extend((!is_remote_client && !d.accounts.is_empty()).then(|| {
        button(text("+ 계정 추가").size(13))
            .padding([7, 14])
            .style(theme::btn_primary(mode))
            .on_press(Message::OpenAddAccountModal).into()
    }));

    let active_title = d
        .manual_account
        .as_deref()
        .or(d.active_account.as_deref())
        .unwrap_or("선택된 계정 없음");
    let mode_chip = if d.manual_account.is_some() {
        chip("수동 고정", p.warning, p.warning_soft)
    } else {
        chip("자동 선택", p.success, p.success_soft)
    };
    let mut current_col = column![
        row![kpi_label(mode, "현재 계정"), space::horizontal(), mode_chip]
            .spacing(6)
            .align_y(Alignment::Center),
        text(active_title)
            .size(18)
            .color(p.text)
            .wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(8);
    if d.manual_account.is_some() {
        current_col = current_col.push(
            button(text("자동으로 복귀").size(12))
                .padding([4, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then_some(Message::UseAuto)),
        );
    }
    current_col = current_col.push(
        text(if d.running {
            format!("터미널: {} run", d.pool.cli_name())
        } else {
            "서버를 시작하면 계정을 자동으로 고릅니다.".to_string()
        })
        .size(12)
        .color(p.text_dim),
    );
    let card_current = container(current_col)
        .width(Length::FillPortion(3))
        .padding(16)
        .style(theme::card_style(mode));

    let card_usable = kpi_card(
        mode,
        "사용 가능 계정",
        row![
            text(d.usable.to_string())
                .size(26)
                .color(if d.usable > 0 { p.success } else { p.warning }),
            text(format!("/ {}개", d.total)).size(14).color(p.text_muted),
        ]
        .spacing(6)
        .align_y(Alignment::End)
        .into(),
        "바로 쓸 수 있는 계정".to_string(),
    );

    let card_inflight = kpi_card(
        mode,
        "진행 중 요청",
        row![
            text(d.total_active_requests.to_string())
                .size(26)
                .color(if d.total_active_requests > 0 { p.accent } else { p.text }),
            text("건").size(14).color(p.text_muted),
        ]
        .spacing(4)
        .align_y(Alignment::End)
        .into(),
        "지금 처리 중인 요청".to_string(),
    );

    let cpu_str = d
        .host
        .cpu_percent
        .map(|c| format!("CPU {c:.0}%"))
        .unwrap_or_else(|| "CPU -".to_string());
    let mem_str = match d.host.mem_used_pct {
        Some(pct) => format!("RAM {:.0}% ({})", pct, d.host.mem_text),
        None => format!("RAM {}", d.host.mem_text),
    };
    let card_host = kpi_card(
        mode,
        "호스트",
        text(cpu_str).size(18).color(p.text).into(),
        mem_str,
    );

    let now_row = row![card_current, card_usable, card_inflight, card_host].spacing(12);

    // ── "누적" usage summary (separate from in-flight and quota) ─────────
    let usage = state
        .overviews
        .iter()
        .find(|o| o.pool == state.selected_pool)
        .map(|o| o.usage.clone())
        .unwrap_or_default();
    let cumulative = cumulative_card(mode, &usage);

    // ── Account cards ────────────────────────────────────────────────────
    let usable_accounts: Vec<&AccountCardVm> = d.accounts.iter().filter(|a| a.usable).collect();
    let unusable_accounts: Vec<&AccountCardVm> =
        d.accounts.iter().filter(|a| !a.usable).collect();

    let accounts_body: Element<'a, Message, iced::Theme, R> = if d.config_error.is_some() && d.accounts.is_empty() {
        container(
            column![
                text(empty_accounts_message(Some(UsageSource::ConfigUnreadable))).size(17).color(p.text),
                text("설정 파일을 고치면 이 화면이 저절로 다시 읽습니다. 파일은 건드리지 않았습니다.")
                    .size(13)
                    .color(p.text_muted),
            ]
            .spacing(10),
        )
        .width(Length::Fill)
        .padding(20)
        .style(theme::card_style(mode))
        .into()
    } else if d.accounts.is_empty() {
        let (hint, label, action) = empty_pool_action(d.pool, is_remote_client);
        let title = if is_remote_client && !d.running {
            empty_accounts_message(Some(UsageSource::RemoteOffline))
        } else if is_remote_client {
            "원격 풀에 등록된 계정이 없습니다."
        } else {
            "첫 계정을 연결하세요"
        };
        container(
            column![
                text(title).size(17).color(p.text),
                text(hint).size(13).color(p.text_muted),
                button(text(label).size(14))
                    .padding([9, 16])
                    .style(theme::btn_primary(mode))
                    .on_press(action),
            ].spacing(10),
        )
        .width(Length::Fill)
        .padding(20)
        .style(theme::card_style(mode))
        .into()
    } else {
        // Untyped parameter: one concrete borrow lifetime, so the card may borrow `state`.
        let card = |acct| {
            account_card(
                mode,
                d,
                acct,
                state.rename_edit.as_ref(),
                state.rename_focus_key.as_deref(),
                busy,
                is_remote_client,
            )
        };
        let mut list = column![section_header(
            mode,
            format!("사용 가능 계정 · {}개", usable_accounts.len()),
            "리셋이 가까운 순",
        )]
        .spacing(12);
        if usable_accounts.is_empty() {
            list = list.push(
                container(
                    text("지금 바로 쓸 수 있는 계정이 없습니다. 아래 계정이 초기화되기를 기다리거나 새 계정을 추가하세요.")
                        .size(13)
                        .color(p.text_muted),
                )
                .width(Length::Fill)
                .padding(16)
                .style(theme::card_style(mode)),
            );
        } else {
            for acct in usable_accounts {
                list = list.push(card(acct));
            }
        }
        if !unusable_accounts.is_empty() {
            list = list.push(
                container(section_header(
                    mode,
                    format!("사용 불가 계정 · {}개", unusable_accounts.len()),
                    "한도·오류·꺼짐 · 초기화가 빠른 순",
                ))
                .padding([8, 0]),
            );
            for acct in unusable_accounts {
                list = list.push(card(acct));
            }
        }
        list.into()
    };

    // ── Paths (reference only, kept at the bottom) ───────────────────────
    let paths = container(
        column![
            text(format!("설정 파일  {}", d.config_path))
                .size(11)
                .color(p.text_dim)
                .wrapping(Wrapping::WordOrGlyph),
            row![
                text(format!("서버 로그  {}", d.log_path))
                    .size(11)
                    .color(p.text_dim)
                    .wrapping(Wrapping::WordOrGlyph)
                    .width(Length::Fill),
                button(text("로그 경로 복사").size(11))
                    .padding([3, 8])
                    .style(theme::btn_secondary(mode))
                    .on_press(Message::CopyText(d.log_path.clone(), "서버 로그 경로를".to_string())),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding([10, 12])
    .style(theme::subtle_box_style(mode));

    let mut page = column![header].spacing(16).width(Length::Fill);
    let onboarding = cli_onboarding_banner(state);
    if d.accounts.is_empty() {
        page = page.push(accounts_body).extend(onboarding).push(toolbar).push(now_row).push(cumulative);
    } else {
        page = page.push(toolbar).extend(onboarding).push(now_row).push(cumulative).push(accounts_body);
    }
    if state.selected_pool == PoolKind::Codex {
        page = page.push(crate::views::dot_bridge::card(mode, &state.codex_dot, busy));
    }
    if state.selected_pool == PoolKind::Agy {
        page = page.push(crate::views::gemini_mcp::card(mode, &state.gemini_mcp));
    }
    page.push(paths).into()
}

pub(super) fn empty_pool_action(pool: PoolKind, remote: bool) -> (&'static str, &'static str, Message) {
    if remote {
        ("연결 상태를 확인하고 계정은 호스트에서 관리하세요.", "원격 설정 열기", Message::SelectNav(NavTab::Remote))
    } else if pool == PoolKind::Gateway {
        ("게이트웨이를 선택하고 API 키를 입력하세요.", "게이트웨이 키 추가", Message::OpenAddAccountModal)
    } else {
        ("브라우저로 로그인하거나 기존 CLI 계정을 가져오세요.", "계정 추가 / 로그인", Message::OpenAddAccountModal)
    }
}

/// Korean service line under the pool title (which provider/CLI this pool serves).
fn pool_service_caption(pool: PoolKind) -> &'static str {
    match pool {
        PoolKind::Anthropic => "클로드 · Claude Code 계정 풀",
        PoolKind::Codex => "코덱스 · ChatGPT Codex 계정 풀",
        PoolKind::Agy => "안티그래비티 · Google 계정 풀",
        PoolKind::Grok => "그록 · xAI 계정 풀",
        PoolKind::Cursor => "커서 · Cursor 에이전트 계정 풀",
        PoolKind::Gateway => "게이트웨이 · OpenRouter 등 API 키 풀",
    }
}

/// Small pill label (badge) with a tinted background.
fn chip<'a, R>(
    label: impl IntoFragment<'a>,
    fg: Color,
    bg: Color,
) -> Container<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    container(text(label).size(11).color(fg))
        .padding([3, 8])
        .style(theme::badge_style(bg, fg))
}

fn kpi_label<'a, R>(mode: AppThemeMode, label: &'a str) -> iced::widget::Text<'a, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    text(label).size(12).color(theme::palette(mode).text_muted)
}

fn kpi_card<'a, R>(
    mode: AppThemeMode,
    label: &'a str,
    value: Element<'a, Message, iced::Theme, R>,
    foot: String,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    container(
        column![
            kpi_label(mode, label),
            value,
            text(foot).size(11).color(p.text_dim),
        ]
        .spacing(8),
    )
    .width(Length::FillPortion(2))
    .padding(16)
    .style(theme::card_style(mode))
    .into()
}

fn section_header<'a, R>(
    mode: AppThemeMode,
    title: String,
    hint: &'a str,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    row![
        text(title).size(15).color(p.text),
        text(hint).size(12).color(p.text_dim),
    ]
    .spacing(10)
    .align_y(Alignment::Center)
    .wrap()
    .into()
}

/// Display strings of the dashboard's "누적 사용" card. Unknown numbers are "—", never 0.
#[derive(Debug, PartialEq, Eq)]
struct CumulativeFigures {
    requests: String,
    total_tokens: String,
    input_tokens: String,
    output_tokens: String,
    last_used: String,
    notes: Vec<String>,
}

fn cumulative_figures(u: &PoolUsageSummary) -> CumulativeFigures {
    const UNKNOWN: &str = "—";
    if !u.has_data() {
        // Only a source that knows the account list may say "none" (shared rule with the tab).
        let notes = if u.accounts_total == 0 {
            vec![empty_accounts_message(Some(u.source)).to_string()]
        } else {
            Vec::new()
        };
        return CumulativeFigures {
            requests: UNKNOWN.to_string(),
            total_tokens: UNKNOWN.to_string(),
            input_tokens: UNKNOWN.to_string(),
            output_tokens: UNKNOWN.to_string(),
            last_used: UNKNOWN.to_string(),
            notes,
        };
    }
    let total = u.total_tokens();
    // Requests served but no token known anywhere: the provider did not report, not "0".
    let tokens_missing = tokens_unreported_total(u.requests, total);
    let tok = |n: u64| {
        if tokens_missing {
            "미보고".to_string()
        } else {
            fmt_compact(n)
        }
    };
    let mut notes = Vec::new();
    if u.is_partial() {
        notes.push(format!(
            "계정 {}개 중 {}개만 집계",
            u.accounts_total, u.accounts_reported
        ));
    }
    if tokens_missing {
        notes.push("공급자가 토큰 수를 보내지 않아 요청 수만 셉니다".to_string());
    } else if u.accounts_tokens_unreported > 0 {
        notes.push(format!(
            "토큰 미보고 계정 {}개는 토큰 합계에서 빠짐",
            u.accounts_tokens_unreported
        ));
    }
    CumulativeFigures {
        requests: fmt_compact(u.requests),
        total_tokens: tok(total),
        input_tokens: tok(u.input_tokens),
        output_tokens: tok(u.output_tokens),
        last_used: fmt_last_used(u.last_used.as_deref()),
        notes,
    }
}

/// Badge colours of the usage source: live green, saved/partial amber, unknown neutral.
fn usage_source_colors(mode: AppThemeMode, u: &PoolUsageSummary) -> (Color, Color) {
    let p = theme::palette(mode);
    match u.source {
        // No counted account (empty pool or all usage missing): neutral, never "live" green.
        _ if !u.has_data() => (p.card_elevated, p.text_muted),
        UsageSource::Live if !u.is_partial() => (p.success_soft, p.success),
        UsageSource::Live | UsageSource::Saved => (p.warning_soft, p.warning),
        _ => (p.card_elevated, p.text_muted),
    }
}

fn cumulative_card<'a, R>(
    mode: AppThemeMode,
    u: &PoolUsageSummary,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    let f = cumulative_figures(u);
    let (src_bg, src_fg) = usage_source_colors(mode, u);
    let known = u.has_data();

    // `portion` keeps "MM-DD HH:mm" on one line at the 920px minimum window.
    let stat = |label: &'static str, value: String, unit: &'static str, big: bool, portion: u16| {
        let mut v = row![text(value)
            .size(if big { 22 } else { 16 })
            .color(if known { p.text } else { p.text_dim })
            .wrapping(Wrapping::WordOrGlyph)]
        .spacing(3)
        .align_y(Alignment::End);
        if known && !unit.is_empty() {
            v = v.push(text(unit).size(12).color(p.text_muted));
        }
        column![text(label).size(11).color(p.text_muted), v]
            .spacing(4)
            .width(Length::FillPortion(portion))
    };

    let mut col = column![
        row![
            text("누적 사용").size(15).color(p.text),
            chip(source_label(u), src_fg, src_bg),
            space::horizontal(),
            button(text("AI 사용량 자세히").size(12))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press(Message::SelectNav(NavTab::Usage)),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        row![
            stat("요청", f.requests, "건", true, 3),
            stat("총 토큰", f.total_tokens, "", true, 3),
            stat("입력", f.input_tokens, "", false, 2),
            stat("출력", f.output_tokens, "", false, 2),
            stat("마지막 사용", f.last_used, "", false, 3),
        ]
        .spacing(16)
        .align_y(Alignment::End),
    ]
    .spacing(12);
    for note in f.notes {
        col = col.push(text(note).size(12).color(p.warning));
    }
    col = col.push(
        text("프록시가 기록한 누적 값입니다. 진행 중 요청·한도 게이지와 별개이며, 토큰은 공급자가 보고한 값입니다.")
            .size(11)
            .color(p.text_dim),
    );

    container(col)
        .width(Length::Fill)
        .padding(16)
        .style(theme::card_style(mode))
        .into()
}

/// One small line of an account's cumulative usage. `None` = 미확인 (never "사용 없음").
fn account_usage_line(u: Option<&UsageVm>) -> String {
    let Some(u) = u else {
        return "누적 미확인".to_string();
    };
    let body = if u.requests == 0 && u.total_tokens() == 0 {
        "누적 사용 없음".to_string()
    } else {
        let tokens = if u.tokens_unreported() {
            "토큰 미보고".to_string()
        } else {
            format!("토큰 {}", fmt_compact(u.total_tokens()))
        };
        format!(
            "누적 요청 {}건 · {tokens} · 마지막 {}",
            fmt_compact(u.requests),
            fmt_last_used(u.last_used.as_deref())
        )
    };
    if u.origin == UsageOrigin::Saved {
        format!("{body} · 저장본")
    } else {
        body
    }
}

/// "<CLI>가 아직 설치되어 있지 않습니다" card above the summary cards; `None` (nothing rendered)
/// for Gateway, an installed CLI, or before the first detection.
fn cli_onboarding_banner<'a, R>(
    state: &'a AppState,
) -> Option<Element<'a, Message, iced::Theme, R>>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let pool = state.selected_pool;
    let vm = state.external_clis.get(&pool);
    let progress = state.cli_progress(pool);
    if !should_show_onboarding_banner(pool, vm, progress) {
        return None;
    }
    let spec = external_cli_for_pool(pool)?;
    let vm = vm?;
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let subtitle = if vm.required_for_login {
        "로그인과 터미널 실행을 위해 먼저 설치가 필요합니다."
    } else {
        "로그인 후 터미널에서 바로 실행하려면 설치를 권장합니다."
    };
    let card = container(
        column![
            text(format!("{}가 아직 설치되어 있지 않습니다", vm.display_name))
                .size(16)
                .color(p.text),
            text(subtitle).size(13).color(p.text_muted),
            text(format!("공식 출처: {}", vm.installer_url))
                .size(11)
                .color(p.text_dim),
            cli_install_controls(mode, spec, progress, "원클릭 설치"),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(18)
    .style(theme::alert_box_style(p.warning_soft, p.warning));
    Some(card.into())
}

/// Inline rename editor of an account card: name input · 저장 · 취소. Generic over the renderer
/// so tests can drive the real row headlessly.
pub(crate) fn rename_editor<'a, R>(
    mode: AppThemeMode,
    edit: &'a RenameAccountState,
    busy: bool,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    row![
        // Keeps a Hangul syllable still composing when 저장 is clicked or Enter pressed.
        ime_input(
            text_input("계정 이름", &edit.draft)
                .id(edit.input_id.clone())
                .size(14)
                .padding([4, 8])
                .width(Length::Fixed(220.0))
                .style(theme::input_style(mode))
                .on_input(Message::RenameAccountDraftChanged)
                .on_submit(Message::CommitRenameAccount)
        ),
        button(text("저장").size(12))
            .padding([5, 10])
            .style(theme::btn_primary(mode))
            .on_press_maybe((!busy).then_some(Message::CommitRenameAccount)),
        button(text("취소").size(12))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!busy).then_some(Message::CancelRenameAccount)),
    ]
    .spacing(6)
    .align_y(Alignment::Center)
    .width(Length::Fill)
    .into()
}

fn account_card<'a, R>(
    mode: AppThemeMode,
    d: &'a PoolDetailSnapshot,
    acct: &'a AccountCardVm,
    rename_edit: Option<&'a RenameAccountState>,
    rename_focus_key: Option<&'a str>,
    busy: bool,
    is_remote_client: bool,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    let server_running = d.running;
    let now = d.last_updated_ms;
    let active_rename = rename_edit.filter(|e| !is_remote_client && e.matches_card(d.pool, acct));

    // ── Line 1: name (or inline rename editor) · in-flight · status ──────
    let mut title_row = row![].spacing(8).align_y(Alignment::Center);
    if let Some(edit) = active_rename {
        title_row = title_row.push(rename_editor(mode, edit, busy));
    } else {
        // `Fill` so a long name wraps inside the card instead of pushing the badges out.
        title_row = title_row.push(
            text(&acct.name)
                .size(17)
                .color(p.text)
                .wrapping(Wrapping::WordOrGlyph)
                .width(Length::Fill),
        );
        if !is_remote_client {
            let card_key = if !acct.id.is_empty() {
                acct.id.as_str()
            } else {
                acct.name.as_str()
            };
            let is_kb_focused = rename_focus_key == Some(card_key);
            title_row = title_row.push(
                button(text("✎").size(13))
                    .padding([2, 6])
                    .style(move |t, s| {
                        if is_kb_focused {
                            theme::btn_primary(mode)(t, s)
                        } else {
                            theme::btn_secondary(mode)(t, s)
                        }
                    })
                    .on_press_maybe((!busy).then(|| Message::StartRenameAccount {
                        account_id: acct.id.clone(),
                        current_name: acct.name.clone(),
                    })),
            );
        }
    }
    if acct.active_requests > 0 {
        title_row = title_row.push(chip(
            format!("진행 중 {}건", acct.active_requests),
            p.accent,
            p.accent_soft,
        ));
    }
    let (st_bg, st_fg) =
        status_badge_colors(mode, &acct.status_code, acct.is_active, acct.is_manual);
    title_row = title_row.push(
        container(text(&acct.status_label).size(12).color(st_fg))
            .padding([3, 10])
            .style(theme::badge_style(st_bg, st_fg)),
    );

    // ── Line 2: order, plan, model, email and notices (wraps) ────────────
    let rank_chip = match acct.priority {
        Some(pr) => chip(format!("#{pr} 고정"), p.accent, p.accent_soft),
        None => chip(
            match acct.order {
                Some(ord) => format!("자동 {ord}순"),
                None => "자동".to_string(),
            },
            p.text_muted,
            p.card_elevated,
        ),
    };
    let mut meta_row = row![rank_chip].spacing(6).align_y(Alignment::Center);
    if let Some(ref gp) = acct.gateway_preset {
        let label = match gp.as_str() {
            "openrouter" => "OpenRouter",
            "opengateway" => "OpenGateway.ai",
            _ => "Custom",
        };
        meta_row = meta_row.push(chip(label, p.accent, p.accent_soft));
    } else if !acct.plan.is_empty() {
        meta_row = meta_row.push(chip(acct.plan.to_uppercase(), p.text_muted, p.card_elevated));
    }
    if let Some(ref dm) = acct.default_model {
        meta_row = meta_row.push(chip(dm.as_str(), p.text_muted, p.card_elevated));
    }
    if !acct.email_masked.is_empty() {
        meta_row = meta_row.push(text(&acct.email_masked).size(12).color(p.text_muted));
    } else if let Some(ref url) = acct.base_url {
        meta_row = meta_row.push(
            text(url)
                .size(12)
                .color(p.text_muted)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }
    if let Some(ref end) = acct.subscription_end {
        meta_row = meta_row.push(chip(subscription_end_badge(end, now), p.warning, p.warning_soft));
    }
    if acct.quota_stale {
        meta_row = meta_row.push(chip("사용량 오래됨", p.text_muted, p.card_elevated));
    }
    if let Some(credits) = acct.reset_credits {
        meta_row = meta_row.push(chip(format!("리셋 크레딧 {credits}"), p.accent, p.accent_soft));
    }

    // Keep `header` as a stable `Column` whether or not a validation error is shown so toggling
    // the error line never changes the widget tree shape and never drops `text_input` focus.
    let mut header = column![title_row].spacing(4);
    if let Some(err) = active_rename.and_then(|e| e.error.as_deref()) {
        header = header.push(text(err).size(12).color(p.danger));
    }
    header = header.push(meta_row.wrap().vertical_spacing(6));

    // ── Quota gauges ─────────────────────────────────────────────────────
    let mut gauges_row = row![].spacing(20);
    for g in &acct.gauges {
        gauges_row = gauges_row.push(gauge_widget(mode, g));
    }

    // ── Actions: use/toggle · priority · (right) reauth/remove ───────────
    let use_btn: Element<'a, Message, iced::Theme, R> = if acct.is_manual {
        button(text("자동으로").size(12))
            .padding([5, 12])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!busy && server_running).then_some(Message::UseAuto))
            .into()
    } else {
        button(text("바로 쓰기").size(12))
            .padding([5, 12])
            .style(theme::btn_primary(mode))
            .on_press_maybe(
                (!busy && server_running && acct.enabled && acct.usable)
                    .then(|| Message::UseAccount(acct.n, acct.name.clone())),
            )
            .into()
    };

    let toggle_btn = button(text(if acct.enabled { "끄기" } else { "켜기" }).size(12))
        .padding([5, 10])
        .style(theme::btn_secondary(mode))
        .on_press_maybe(
            (!busy).then(|| Message::ToggleAccountEnabled(acct.n, acct.name.clone(), !acct.enabled)),
        );

    let up_btn = button(text("▲").size(12))
        .padding([5, 9])
        .style(theme::btn_secondary(mode))
        .on_press_maybe((!busy).then(|| Message::MovePriorityUp(acct.n, acct.name.clone())));

    let down_btn = button(text("▼").size(12))
        .padding([5, 9])
        .style(theme::btn_secondary(mode))
        .on_press_maybe((!busy).then(|| Message::MovePriorityDown(acct.n, acct.name.clone())));

    let mut priority_group = row![up_btn, down_btn].spacing(4).align_y(Alignment::Center);
    if acct.priority.is_some() {
        priority_group = priority_group.push(
            button(text("순위 해제").size(12))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then(|| Message::ClearPriority(acct.n, acct.name.clone()))),
        );
    }

    let mut actions = row![
        row![use_btn, toggle_btn].spacing(6).align_y(Alignment::Center),
        priority_group,
        space::horizontal(),
    ]
    .spacing(14)
    .align_y(Alignment::Center);

    let mut danger_group = row![].spacing(6).align_y(Alignment::Center);
    // Re-authentication writes the local config, so it is unavailable for remote-pool accounts.
    if acct.can_reauth && !is_remote_client {
        danger_group = danger_group.push(
            button(text("재인증").size(12))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then(|| Message::OpenReauthModal(acct.name.clone()))),
        );
    }
    // A remote-client pool's accounts live in the remote config: removing one here would only
    // touch the local file (the server would reject or ignore it).
    if shows_remove_button(is_remote_client) {
        danger_group = danger_group.push(
            button(text("제거").size(12))
                .padding([5, 10])
                .style(theme::btn_danger(mode))
                .on_press_maybe(
                    (!busy).then(|| Message::RequestRemoveAccount(acct.n, acct.name.clone())),
                ),
        );
    }
    actions = actions.push(danger_group);

    let mut body = column![header].spacing(14);
    if !acct.gauges.is_empty() {
        body = body.push(gauges_row);
    }
    body = body.push(
        text(account_usage_line(acct.usage.as_ref()))
            .size(12)
            .color(p.text_dim),
    );
    if let Some(ref err) = acct.error_message {
        let mut banner = row![text(format!("오류: {err}"))
            .size(12)
            .color(p.danger)
            .width(Length::Fill)]
        .spacing(10)
        .align_y(Alignment::Center);
        if shows_inline_reauth(is_remote_client, acct) {
            banner = banner.push(
                button(text("지금 재인증").size(12))
                    .padding([5, 12])
                    .style(theme::btn_danger(mode))
                    .on_press_maybe((!busy).then(|| Message::OpenReauthModal(acct.name.clone()))),
            );
        }
        body = body.push(
            container(banner)
                .width(Length::Fill)
                .padding([8, 12])
                .style(theme::alert_box_style(p.danger_soft, p.danger)),
        );
    }
    body = body.push(actions);

    container(body)
        .width(Length::Fill)
        .padding(18)
        .style(theme::account_card_style(mode, acct.is_active || acct.is_manual))
        .into()
}

fn status_badge_colors(
    mode: AppThemeMode,
    status_code: &str,
    is_active: bool,
    is_manual: bool,
) -> (Color, Color) {
    let p = theme::palette(mode);
    if is_manual {
        (p.warning_soft, p.warning)
    } else if is_active {
        (p.success_soft, p.success)
    } else {
        match status_code {
            "active" | "busy" | "back" => (p.success_soft, p.success),
            "ready" | "ok" => (p.accent_soft, p.accent),
            "limit" | "limited" | "throttled" | "rate_limited" | "wait" | "cool" | "cooldown" => {
                (p.warning_soft, p.warning)
            }
            "err" | "error" | "auth" | "auth-revoked" | "reauth" | "expired" => {
                (p.danger_soft, p.danger)
            }
            _ => (p.card_elevated, p.text_dim),
        }
    }
}

pub(crate) fn format_gauge_pct(pct: f32) -> String {
    let clamped = if pct.is_finite() {
        pct.clamp(0.0, 100.0)
    } else {
        0.0
    };
    if (95.0..100.0).contains(&clamped) {
        let floored = ((clamped * 10.0).floor() / 10.0).min(99.9);
        format!("{floored:.1}%")
    } else {
        format!("{clamped:.0}%")
    }
}

pub(crate) fn gauge_widget<'a, R>(
    mode: AppThemeMode,
    g: &GaugeVm,
) -> Element<'a, Message, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    match g.percent {
        Some(pct) => {
            let color = theme::gauge_color(mode, pct);
            let bar = progress_bar(0.0..=100.0, pct)
                .length(Length::Fill)
                .girth(8)
                .style(theme::gauge_bar_style(mode, pct));

            let mut col = column![
                row![
                    text(g.label.clone()).size(12).color(p.text_muted),
                    space::horizontal(),
                    text(format_gauge_pct(pct)).size(13).color(color),
                ]
                .align_y(Alignment::Center),
                bar,
            ]
            .spacing(5)
            .width(Length::Fill);

            if !g.reset_text.is_empty() {
                col = col.push(text(g.reset_text.clone()).size(11).color(p.text_dim));
            }
            col.into()
        }
        None => {
            let note = g.note.as_deref().unwrap_or("데이터 없음");
            column![
                row![
                    text(g.label.clone()).size(12).color(p.text_muted),
                    space::horizontal(),
                    text(note.to_string()).size(11).color(p.text_dim),
                ]
                .align_y(Alignment::Center),
                progress_bar(0.0..=100.0, 0.0)
                    .length(Length::Fill)
                    .girth(6)
                    .style(theme::gauge_bar_style(mode, 0.0)),
            ]
            .spacing(5)
            .width(Length::Fill)
            .into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_pools_offer_only_supported_actions() {
        let (hint, _, action) = empty_pool_action(PoolKind::Gateway, false);
        assert!(hint.contains("API 키") && matches!(action, Message::OpenAddAccountModal));
        assert!(matches!(empty_pool_action(PoolKind::Codex, true).2, Message::SelectNav(NavTab::Remote)));
        assert!(matches!(empty_pool_action(PoolKind::Codex, false).2, Message::OpenAddAccountModal));
    }

    #[test]
    fn format_gauge_pct_preserves_boundary_tenths_with_floor() {
        assert_eq!(format_gauge_pct(98.82), "98.8%");
        assert_eq!(format_gauge_pct(99.03), "99.0%");
        assert_eq!(format_gauge_pct(99.99), "99.9%");
        assert_eq!(format_gauge_pct(95.0), "95.0%");
        assert_eq!(format_gauge_pct(50.4), "50%");
        assert_eq!(format_gauge_pct(0.0), "0%");
        assert_eq!(format_gauge_pct(100.0), "100%");
        assert_eq!(format_gauge_pct(105.0), "100%");
    }

    #[test]
    fn status_badge_colors_cover_active_and_limit_states() {
        let p = theme::palette(AppThemeMode::Dark);
        assert_eq!(
            status_badge_colors(AppThemeMode::Dark, "ready", true, false),
            (p.success_soft, p.success)
        );
        assert_eq!(
            status_badge_colors(AppThemeMode::Dark, "ready", true, true),
            (p.warning_soft, p.warning)
        );
        assert_eq!(
            status_badge_colors(AppThemeMode::Dark, "ready", false, false),
            (p.accent_soft, p.accent)
        );
        for code in ["limit", "wait", "cool", "limited", "cooldown"] {
            assert_eq!(
                status_badge_colors(AppThemeMode::Dark, code, false, false),
                (p.warning_soft, p.warning)
            );
        }
        assert_eq!(
            status_badge_colors(AppThemeMode::Dark, "error", false, false),
            (p.danger_soft, p.danger)
        );
        assert_eq!(
            status_badge_colors(AppThemeMode::Dark, "disabled", false, false),
            (p.card_elevated, p.text_dim)
        );
    }

    fn summary(source: UsageSource, total: usize, reported: usize) -> PoolUsageSummary {
        PoolUsageSummary {
            source,
            accounts_total: total,
            accounts_reported: reported,
            ..Default::default()
        }
    }

    #[test]
    fn cumulative_figures_show_unknown_as_dash_never_zero() {
        for source in [
            UsageSource::OldServer,
            UsageSource::NoSaved,
            UsageSource::RemoteOffline,
            UsageSource::Pending,
        ] {
            let f = cumulative_figures(&summary(source, 3, 0));
            assert_eq!(f.requests, "—", "{source:?}");
            assert_eq!(f.total_tokens, "—", "{source:?}");
            assert_eq!(f.last_used, "—", "{source:?}");
            assert!(f.notes.is_empty(), "{source:?}");
        }
        let empty = cumulative_figures(&summary(UsageSource::Live, 0, 0));
        assert_eq!(empty.requests, "—");
        assert_eq!(empty.notes, vec!["등록된 계정이 없습니다".to_string()]);
    }

    #[test]
    fn cumulative_figures_use_compact_numbers_and_flag_partial_and_unreported() {
        let mut u = summary(UsageSource::Live, 3, 3);
        u.requests = 12_345;
        u.input_tokens = 300_000_000;
        u.output_tokens = 45_000_000;
        u.last_used = None;
        let f = cumulative_figures(&u);
        assert_eq!(f.requests, "1.2만");
        assert_eq!(f.total_tokens, "3.4억");
        assert_eq!(f.input_tokens, "3억");
        assert_eq!(f.output_tokens, "4,500만");
        assert_eq!(f.last_used, "기록 없음");
        assert!(f.notes.is_empty());

        u.accounts_reported = 2;
        u.accounts_tokens_unreported = 1;
        let f = cumulative_figures(&u);
        assert_eq!(
            f.notes,
            vec![
                "계정 3개 중 2개만 집계".to_string(),
                "토큰 미보고 계정 1개는 토큰 합계에서 빠짐".to_string(),
            ]
        );

        // Requests served, no tokens reported at all: "미보고", not "0".
        let mut only_requests = summary(UsageSource::Saved, 1, 1);
        only_requests.requests = 7;
        only_requests.accounts_tokens_unreported = 1;
        let f = cumulative_figures(&only_requests);
        assert_eq!(f.requests, "7");
        assert_eq!(f.total_tokens, "미보고");
        assert_eq!(f.input_tokens, "미보고");
        assert_eq!(f.notes, vec!["공급자가 토큰 수를 보내지 않아 요청 수만 셉니다".to_string()]);

        // Requests > 0 with zero known tokens is "미보고" even without a per-account flag.
        let mut no_flag = summary(UsageSource::Live, 2, 2);
        no_flag.requests = 3;
        let f = cumulative_figures(&no_flag);
        assert_eq!(f.requests, "3");
        assert_eq!(f.total_tokens, "미보고");
        assert_eq!(f.output_tokens, "미보고");

        // Recorded but unused: a real 0.
        let unused = cumulative_figures(&summary(UsageSource::Live, 2, 2));
        assert_eq!((unused.requests.as_str(), unused.total_tokens.as_str()), ("0", "0"));
    }

    #[test]
    fn cumulative_figures_never_claim_no_accounts_while_unknown() {
        for source in [UsageSource::RemoteOffline, UsageSource::Pending] {
            let f = cumulative_figures(&summary(source, 0, 0));
            assert_eq!(f.requests, "—", "{source:?}");
            assert_eq!(f.total_tokens, "—", "{source:?}");
            assert!(
                f.notes.iter().all(|n| !n.contains("없습니다") && !n.contains("사용 없음")),
                "{source:?}: {:?}",
                f.notes
            );
        }
    }

    #[test]
    fn usage_source_colors_separate_live_saved_and_unknown() {
        let mode = AppThemeMode::Dark;
        let p = theme::palette(mode);
        assert_eq!(
            usage_source_colors(mode, &summary(UsageSource::Live, 2, 2)),
            (p.success_soft, p.success)
        );
        assert_eq!(
            usage_source_colors(mode, &summary(UsageSource::Live, 2, 1)),
            (p.warning_soft, p.warning)
        );
        assert_eq!(
            usage_source_colors(mode, &summary(UsageSource::Saved, 2, 2)),
            (p.warning_soft, p.warning)
        );
        assert_eq!(
            usage_source_colors(mode, &summary(UsageSource::OldServer, 2, 0)),
            (p.card_elevated, p.text_muted)
        );
        // Live/saved with no counted account (all usage null/invalid, or no accounts) is not green.
        for s in [
            summary(UsageSource::Live, 2, 0),
            summary(UsageSource::Live, 0, 0),
            summary(UsageSource::Saved, 1, 0),
        ] {
            assert_eq!(usage_source_colors(mode, &s), (p.card_elevated, p.text_muted));
        }
    }

    #[test]
    fn account_usage_line_distinguishes_unknown_unused_and_unreported() {
        assert_eq!(account_usage_line(None), "누적 미확인");
        assert_eq!(
            account_usage_line(Some(&UsageVm::default())),
            "누적 사용 없음"
        );
        let unreported = UsageVm {
            requests: 4,
            ..Default::default()
        };
        assert_eq!(
            account_usage_line(Some(&unreported)),
            "누적 요청 4건 · 토큰 미보고 · 마지막 기록 없음"
        );
        let saved = UsageVm {
            requests: 25_000,
            input_tokens: 9_000,
            output_tokens: 1_000,
            origin: UsageOrigin::Saved,
            ..Default::default()
        };
        assert_eq!(
            account_usage_line(Some(&saved)),
            "누적 요청 2.5만건 · 토큰 1만 · 마지막 기록 없음 · 저장본"
        );
    }
}
