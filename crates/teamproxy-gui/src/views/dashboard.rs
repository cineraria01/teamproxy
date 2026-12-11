//! Main Dashboard view: server control toolbar, summary cards, and ordered account cards with quota gauges.

use crate::backend::{
    pool_display_label, subscription_end_badge, AccountCardVm, GaugeVm, PoolDetailSnapshot,
};
use crate::state::{
    should_show_onboarding_banner, shows_inline_reauth, shows_remove_button, AppState, Message,
    RenameAccountState,
};
use crate::theme::{self, AppThemeMode};
use crate::views::install::cli_install_controls;
use teamproxy_core::cli_tools::external_cli_for_pool;
use iced::widget::{button, column, container, progress_bar, row, space, text, text_input};
use iced::{Alignment, Color, Element, Length};

pub fn view(state: &AppState) -> Element<'_, Message> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let d = &state.detail;
    let busy = state.busy_action.is_some();

    let is_remote_client = d.remote.client_url.as_deref().is_some_and(|u| !u.is_empty());

    // ── Top Toolbar ──────────────────────────────────────────────────────
    let status_badge = if d.running {
        container(
            row![
                container(space().width(7).height(7))
                    .width(7)
                    .height(7)
                    .style(theme::dot_style(p.success)),
                text(if is_remote_client {
                    "원격 연결됨".to_string()
                } else {
                    match d.pid {
                        Some(pid) => format!("실행 중 (PID {pid})"),
                        None => "실행 중".to_string(),
                    }
                })
                .size(12)
                .color(p.success),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([4, 10])
        .style(theme::badge_style(p.success_soft, p.success))
    } else {
        container(
            row![
                container(space().width(7).height(7))
                    .width(7)
                    .height(7)
                    .style(theme::dot_style(p.text_dim)),
                text(if is_remote_client {
                    "원격 연결 끊김"
                } else {
                    "중지됨"
                })
                .size(12)
                .color(p.text_muted),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([4, 10])
        .style(theme::badge_style(p.card_elevated, p.text_muted))
    };

    let server_btns: Element<'_, Message> = if is_remote_client {
        let mut r = row![
            button(text("원격 설정").size(13))
                .padding([7, 12])
                .style(theme::btn_secondary(mode))
                .on_press(Message::SelectNav(crate::state::NavTab::Remote)),
        ]
        .spacing(8);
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

    let subtitle_text = if let Some(ref url) = d.remote.client_url {
        let local_note = if d.local_running {
            format!(" · 로컬 :{} 실행 중", d.port)
        } else {
            String::new()
        };
        format!("원격 서버: {url}{local_note} · 설정 파일: {}", d.config_path)
    } else {
        format!("설정 파일: {}", d.config_path)
    };

    let toolbar = column![
        row![
            text(format!("{} 풀", pool_display_label(d.pool)))
                .size(22)
                .color(p.text),
            container(
                text(if is_remote_client {
                    "원격".to_string()
                } else {
                    format!(":{}", d.port)
                })
                .size(12)
                .color(p.accent)
            )
            .padding([3, 8])
            .style(theme::badge_style(p.accent_soft, p.accent)),
            status_badge,
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        text(subtitle_text).size(11).color(p.text_dim),
        row![
            text(format!("서버 로그: {}", d.log_path)).size(11).color(p.text_dim),
            button(text("로그 경로 복사").size(11))
                .padding([3, 8])
                .style(theme::btn_secondary(mode))
                .on_press(Message::CopyText(d.log_path.clone(), "서버 로그 경로를".to_string())),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
        row![
            server_btns,
            space::horizontal(),
            button(text("사용량 새로고침").size(13))
                .padding([7, 12])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then_some(Message::ReloadPool)),
            // Remote-client pools hold no local accounts: adding one here would write a local
            // config entry the remote pool never sees.
            button(text("+ 계정 추가 / 로그인").size(13))
                .padding([7, 14])
                .style(theme::btn_primary(mode))
                .on_press_maybe((!is_remote_client).then_some(Message::OpenAddAccountModal)),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .width(Length::Fill),
    ]
    .spacing(8)
    .width(Length::Fill);

    // ── Summary Cards Row ────────────────────────────────────────────────
    let active_title = d
        .manual_account
        .as_deref()
        .or(d.active_account.as_deref())
        .unwrap_or("선택된 계정 없음");
    let mode_badge: Element<'_, Message> = if d.manual_account.is_some() {
        row![
            container(text("수동 고정").size(11).color(p.warning))
                .padding([2, 8])
                .style(theme::badge_style(p.warning_soft, p.warning)),
            button(text("자동으로 복귀").size(11))
                .padding([3, 8])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then_some(Message::UseAuto)),
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        .into()
    } else {
        container(text("자동 선택").size(11).color(p.success))
            .padding([2, 8])
            .style(theme::badge_style(p.success_soft, p.success))
            .into()
    };

    let card_active = container(
        column![
            row![
                text("현재 활성 계정").size(12).color(p.text_muted),
                space::horizontal(),
                mode_badge,
            ]
            .align_y(Alignment::Center),
            text(active_title).size(18).color(p.text),
            text(if d.running {
                format!("CLI 명령: {} run", d.pool.cli_name())
            } else {
                "서버를 시작하면 자동으로 계정을 선택합니다.".to_string()
            })
            .size(11)
            .color(p.text_dim),
        ]
        .spacing(6),
    )
    .width(Length::FillPortion(2))
    .padding(16)
    .style(theme::card_style(mode));

    let card_accounts = container(
        column![
            text("가용 계정").size(12).color(p.text_muted),
            row![
                text(format!("{}", d.usable)).size(22).color(if d.usable > 0 {
                    p.success
                } else {
                    p.warning
                }),
                text(format!(" / {}개", d.total))
                    .size(14)
                    .color(p.text_muted),
            ]
            .align_y(Alignment::End),
            text(format!("진행 중 요청 {}건", d.total_active_requests))
                .size(11)
                .color(p.text_dim),
        ]
        .spacing(6),
    )
    .width(Length::FillPortion(1))
    .padding(16)
    .style(theme::card_style(mode));

    let cpu_str = d
        .host
        .cpu_percent
        .map(|c| format!("CPU {c:.1}%"))
        .unwrap_or_else(|| "CPU -".to_string());
    let mem_str = match d.host.mem_used_pct {
        Some(pct) => format!("RAM {:.0}% ({})", pct, d.host.mem_text),
        None => format!("RAM {}", d.host.mem_text),
    };
    let card_host = container(
        column![
            text("호스트 상태").size(12).color(p.text_muted),
            text(cpu_str).size(18).color(p.text),
            text(mem_str).size(11).color(p.text_dim),
        ]
        .spacing(6),
    )
    .width(Length::FillPortion(1))
    .padding(16)
    .style(theme::card_style(mode));

    let summary_row = row![card_active, card_accounts, card_host].spacing(12);

    // ── Account Cards List ───────────────────────────────────────────────
    let usable_accounts: Vec<&AccountCardVm> =
        d.accounts.iter().filter(|a| a.usable).collect();
    let unusable_accounts: Vec<&AccountCardVm> =
        d.accounts.iter().filter(|a| !a.usable).collect();

    let section_header = column![
        text(format!(
            "사용 가능 계정 ({}개 · 리셋 시간 임박 순)",
            usable_accounts.len()
        ))
        .size(15)
        .color(p.text),
        text("사용 가능한 계정이 리셋 시간 순으로 위에 표시되고, 한도·오류·꺼짐 계정은 아래로 내려갑니다.")
            .size(11)
            .color(p.text_dim),
    ]
    .spacing(3)
    .width(Length::Fill);

    let accounts_body: Element<'_, Message> = if d.accounts.is_empty() {
        container(
            column![
                text("아직 등록된 계정이 없습니다.")
                    .size(17)
                    .color(p.text),
                text("오른쪽 상단 버튼이나 아래 버튼을 눌러 브라우저 로그인 또는 기존 CLI 계정 가져오기로 바로 시작하세요.")
                    .size(13)
                    .color(p.text_muted),
                button(text("+ 첫 계정 추가 / 로그인").size(14))
                    .padding([10, 18])
                    .style(theme::btn_primary(mode))
                    .on_press_maybe((!is_remote_client).then_some(Message::OpenAddAccountModal)),
            ]
            .spacing(12)
            .align_x(Alignment::Center),
        )
        .width(Length::Fill)
        .padding(36)
        .align_x(Alignment::Center)
        .style(theme::card_style(mode))
        .into()
    } else {
        let mut list = column![].spacing(12);
        if usable_accounts.is_empty() {
            list = list.push(
                container(
                    text("현재 바로 사용할 수 있는 계정이 없습니다. 아래 계정들이 초기화되기를 기다리거나 새 계정을 추가하세요.")
                        .size(13)
                        .color(p.text_muted),
                )
                .width(Length::Fill)
                .padding(16)
                .style(theme::card_style(mode)),
            );
        } else {
            for acct in &usable_accounts {
                list = list.push(account_card(
                    mode,
                    d,
                    acct,
                    state.rename_edit.as_ref(),
                    state.rename_focus_key.as_deref(),
                    busy,
                    is_remote_client,
                ));
            }
        }
        if !unusable_accounts.is_empty() {
            let unavail_header = container(
                column![
                    text(format!(
                        "사용 불가 계정 ({}개 · 한도·제한·오류·꺼짐)",
                        unusable_accounts.len()
                    ))
                    .size(14)
                    .color(p.text_muted),
                    text("초기화가 빠른 순서대로 표시됩니다")
                        .size(11)
                        .color(p.text_dim),
                ]
                .spacing(2),
            )
            .width(Length::Fill)
            .padding([10, 0]);
            list = list.push(unavail_header);
            for acct in &unusable_accounts {
                list = list.push(account_card(
                    mode,
                    d,
                    acct,
                    state.rename_edit.as_ref(),
                    state.rename_focus_key.as_deref(),
                    busy,
                    is_remote_client,
                ));
            }
        }
        list.into()
    };

    let mut page = column![toolbar].spacing(18).width(Length::Fill);
    if let Some(banner) = cli_onboarding_banner(state) {
        page = page.push(banner);
    }
    page.push(summary_row)
        .push(section_header)
        .push(accounts_body)
        .into()
}

/// "<CLI>가 아직 설치되어 있지 않습니다" card above the summary cards; `None` (nothing rendered)
/// for Gateway, an installed CLI, or before the first detection.
fn cli_onboarding_banner(state: &AppState) -> Option<Element<'_, Message>> {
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

fn account_card<'a>(
    mode: AppThemeMode,
    d: &'a PoolDetailSnapshot,
    acct: &'a AccountCardVm,
    rename_edit: Option<&'a RenameAccountState>,
    rename_focus_key: Option<&'a str>,
    busy: bool,
    is_remote_client: bool,
) -> Element<'a, Message> {
    let p = theme::palette(mode);
    let server_running = d.running;
    let now = d.last_updated_ms;
    let active_rename = rename_edit.filter(|e| !is_remote_client && e.matches_card(d.pool, acct));

    let rank_badge = match acct.priority {
        Some(pr) => container(text(format!("#{pr} 고정")).size(11).color(p.accent))
            .padding([3, 8])
            .style(theme::badge_style(p.accent_soft, p.accent)),
        None => container(
            text(match acct.order {
                Some(ord) => format!("자동 {ord}순"),
                None => "자동".to_string(),
            })
            .size(11)
            .color(p.text_muted),
        )
        .padding([3, 8])
        .style(theme::badge_style(p.card_elevated, p.text_muted)),
    };

    let (st_bg, st_fg) =
        status_badge_colors(mode, &acct.status_code, acct.is_active, acct.is_manual);
    let status_badge = container(text(&acct.status_label).size(11).color(st_fg))
        .padding([3, 9])
        .style(theme::badge_style(st_bg, st_fg));

    let mut meta_row = row![rank_badge].spacing(8).align_y(Alignment::Center);
    if let Some(edit) = active_rename {
        let edit_controls = row![
            text_input("계정 이름", &edit.draft)
                .id(edit.input_id.clone())
                .size(14)
                .padding([4, 8])
                .width(Length::Fixed(220.0))
                .style(theme::input_style(mode))
                .on_input(Message::RenameAccountDraftChanged)
                .on_submit(Message::CommitRenameAccount),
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
        .align_y(Alignment::Center);
        meta_row = meta_row.push(edit_controls);
    } else {
        meta_row = meta_row.push(text(&acct.name).size(16).color(p.text));
        if !is_remote_client {
            let card_key = if !acct.id.is_empty() {
                acct.id.as_str()
            } else {
                acct.name.as_str()
            };
            let is_kb_focused = rename_focus_key == Some(card_key);
            meta_row = meta_row.push(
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

    if let Some(ref gp) = acct.gateway_preset {
        let label = match gp.as_str() {
            "openrouter" => "OpenRouter",
            "opengateway" => "OpenGateway.ai",
            _ => "Custom",
        };
        meta_row = meta_row.push(
            container(text(label).size(10).color(p.accent))
                .padding([2, 7])
                .style(theme::badge_style(p.accent_soft, p.accent)),
        );
    } else if !acct.plan.is_empty() {
        meta_row = meta_row.push(
            container(text(acct.plan.to_uppercase()).size(10).color(p.text_muted))
                .padding([2, 7])
                .style(theme::badge_style(p.card_elevated, p.text_muted)),
        );
    }
    if let Some(ref dm) = acct.default_model {
        meta_row = meta_row.push(
            container(text(dm).size(10).color(p.text_muted))
                .padding([2, 7])
                .style(theme::badge_style(p.card_elevated, p.text_muted)),
        );
    }
    if !acct.email_masked.is_empty() {
        meta_row = meta_row.push(text(&acct.email_masked).size(12).color(p.text_muted));
    } else if let Some(ref url) = acct.base_url {
        meta_row = meta_row.push(text(url).size(11).color(p.text_muted));
    }
    meta_row = meta_row.push(space::horizontal());

    if let Some(ref end) = acct.subscription_end {
        meta_row = meta_row.push(
            container(text(subscription_end_badge(end, now)).size(11).color(p.warning))
                .padding([3, 8])
                .style(theme::badge_style(p.warning_soft, p.warning)),
        );
    }
    if acct.quota_stale {
        meta_row = meta_row.push(
            container(text("사용량 오래됨").size(11).color(p.text_muted))
                .padding([3, 8])
                .style(theme::badge_style(p.card_elevated, p.text_muted)),
        );
    }
    if let Some(credits) = acct.reset_credits {
        meta_row = meta_row.push(
            container(text(format!("리셋 크레딧 {credits}")).size(11).color(p.accent))
                .padding([3, 8])
                .style(theme::badge_style(p.accent_soft, p.accent)),
        );
    }
    if acct.active_requests > 0 {
        meta_row = meta_row.push(
            container(
                text(format!("요청 {}건", acct.active_requests))
                    .size(11)
                    .color(p.accent),
            )
            .padding([3, 8])
            .style(theme::badge_style(p.accent_soft, p.accent)),
        );
    }
    meta_row = meta_row.push(status_badge);

    // ── Quota Gauges Row ─────────────────────────────────────────────────
    let mut gauges_row = row![].spacing(16);
    for g in &acct.gauges {
        gauges_row = gauges_row.push(gauge_widget(mode, g));
    }

    // ── Action Buttons Row ───────────────────────────────────────────────
    let use_btn: Element<'a, Message> = if acct.is_manual {
        button(text("자동으로").size(12))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!busy && server_running).then_some(Message::UseAuto))
            .into()
    } else {
        button(text("바로 쓰기").size(12))
            .padding([5, 10])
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

    let mut actions = row![use_btn, toggle_btn, up_btn, down_btn]
        .spacing(6)
        .align_y(Alignment::Center);

    if acct.priority.is_some() {
        actions = actions.push(
            button(text("순위 해제").size(12))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then(|| Message::ClearPriority(acct.n, acct.name.clone()))),
        );
    }

    actions = actions.push(space::horizontal());

    // Re-authentication writes the local config, so it is unavailable for remote-pool accounts.
    if acct.can_reauth && !is_remote_client {
        actions = actions.push(
            button(text("재인증").size(12))
                .padding([5, 10])
                .style(theme::btn_secondary(mode))
                .on_press_maybe((!busy).then(|| Message::OpenReauthModal(acct.name.clone()))),
        );
    }

    // A remote-client pool's accounts live in the remote config: removing one here would only
    // touch the local file (the server would reject or ignore it).
    if shows_remove_button(is_remote_client) {
        actions = actions.push(
            button(text("제거").size(12))
                .padding([5, 10])
                .style(theme::btn_danger(mode))
                .on_press_maybe(
                    (!busy).then(|| Message::RequestRemoveAccount(acct.n, acct.name.clone())),
                ),
        );
    }

    // Keep `header` as a stable `Column` whether or not a validation error is shown so toggling
    // the error line never changes the widget tree shape and never drops `text_input` focus.
    let mut header = column![meta_row].spacing(4);
    if let Some(err) = active_rename.and_then(|e| e.error.as_deref()) {
        header = header.push(text(err).size(12).color(p.danger));
    }
    let mut body = column![header].spacing(12);
    if !acct.gauges.is_empty() {
        body = body.push(gauges_row);
    }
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
        .padding(16)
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

fn gauge_widget<'a>(mode: AppThemeMode, g: &'a GaugeVm) -> Element<'a, Message> {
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
                    text(&g.label).size(12).color(p.text_muted),
                    space::horizontal(),
                    text(format_gauge_pct(pct)).size(12).color(color),
                ]
                .align_y(Alignment::Center),
                bar,
            ]
            .spacing(5)
            .width(Length::Fill);

            if !g.reset_text.is_empty() {
                col = col.push(text(&g.reset_text).size(11).color(p.text_dim));
            }
            col.into()
        }
        None => {
            let note = g.note.as_deref().unwrap_or("데이터 없음");
            column![
                row![
                    text(&g.label).size(12).color(p.text_muted),
                    space::horizontal(),
                    text(note).size(11).color(p.text_dim),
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
}
