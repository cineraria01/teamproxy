//! CLI multicall links, OS auto-start service installer, and quick command helper view.

use crate::backend::{log_tail, pool_display_label, ExternalCliStatusVm};
use crate::state::{
    AppState, CliInstallProgress, Message, CLI_LOG_PREVIEW_LINES, CLI_LOG_VIEWER_LINES,
};
use crate::theme::{self, AppThemeMode};
use teamproxy_core::cli_tools::{ExternalCliSpec, ALL_EXTERNAL_CLIS};
use iced::widget::{button, checkbox, column, container, row, rule, space, text};
use iced::{Alignment, Element, Length};

pub fn view(state: &AppState) -> Element<'_, Message> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let inst = &state.install;
    let busy = state.busy_action.is_some();

    let header = column![
        text("설치 · CLI 도구").size(22).color(p.text),
        text("터미널 명령어(teamclaude · teamcodex · teamagy · teamgrok · teambuild · teamgateway)와 OS 자동 시작 서비스를 한 번에 설치·해제합니다.")
            .size(13)
            .color(p.text_muted),
    ]
    .spacing(4);

    let bin_text = inst
        .teamproxy_bin
        .as_deref()
        .unwrap_or("감지되지 않음 (teamproxy 바이너리를 같은 폴더 또는 PATH에 두세요)");

    let action_card = container(
        column![
            text("원클릭 설치 및 자동 시작 서비스").size(16).color(p.text),
            text(format!("CLI 바이너리: {bin_text}")).size(12).color(p.text_muted),
            text(format!("링크 설치 폴더: {}", inst.bin_dir)).size(12).color(p.text_muted),
            text(format!("설정 폴더: {}", inst.config_dir)).size(12).color(p.text_muted),
            checkbox(state.install_with_service)
                .label("OS 자동 시작 백그라운드 서비스 함께 등록 (macOS launchd / Linux systemd / Windows 작업 스케줄러)")
                .on_toggle(Message::ToggleInstallWithService)
                .text_size(13),
            row![
                button(text("원클릭 설치 / 갱신").size(13))
                    .padding([9, 18])
                    .style(theme::btn_primary(mode))
                    .on_press_maybe((!busy).then_some(Message::RunInstall)),
                button(text("링크 · 서비스 제거").size(13))
                    .padding([9, 16])
                    .style(theme::btn_danger(mode))
                    .on_press_maybe((!busy).then_some(Message::RequestUninstall(false))),
            ]
            .spacing(10),
        ]
        .spacing(10),
    )
    .width(Length::Fill)
    .padding(20)
    .style(theme::card_style(mode));

    let mut status_list = column![text("6개 풀 설치 · 서비스 상태").size(15).color(p.text)].spacing(8);
    for ps in &inst.pools {
        let link_badge = if ps.link_installed {
            container(text(format!("{} 설치됨", ps.cli_name)).size(11).color(p.success))
                .padding([3, 8])
                .style(theme::badge_style(p.success_soft, p.success))
        } else {
            container(text(format!("{} 미설치", ps.cli_name)).size(11).color(p.text_dim))
                .padding([3, 8])
                .style(theme::badge_style(p.card_elevated, p.text_dim))
        };

        let svc_badge = if ps.service_running {
            container(text("서비스 실행 중").size(11).color(p.success))
                .padding([3, 8])
                .style(theme::badge_style(p.success_soft, p.success))
        } else if ps.service_installed {
            container(text("서비스 등록됨").size(11).color(p.accent))
                .padding([3, 8])
                .style(theme::badge_style(p.accent_soft, p.accent))
        } else {
            container(text("서비스 미등록").size(11).color(p.text_dim))
                .padding([3, 8])
                .style(theme::badge_style(p.card_elevated, p.text_dim))
        };

        let cfg_badge = if ps.config_exists {
            container(text("설정 있음").size(11).color(p.text_muted))
                .padding([3, 8])
                .style(theme::badge_style(p.card_elevated, p.text_muted))
        } else {
            container(text("설정 없음").size(11).color(p.text_dim))
                .padding([3, 8])
                .style(theme::badge_style(p.card_elevated, p.text_dim))
        };

        let mut name_col = column![
            text(pool_display_label(ps.pool)).size(13).color(p.text),
            text(&ps.service_label).size(11).color(p.text_dim),
            row![
                text(format!("서버 로그: {}", ps.log_path)).size(11).color(p.text_dim),
                button(text("로그 경로 복사").size(11))
                    .padding([2, 8])
                    .style(theme::btn_secondary(mode))
                    .on_press(Message::CopyText(
                        ps.log_path.clone(),
                        format!("{} 서버 로그 경로를", pool_display_label(ps.pool)),
                    )),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ]
        .spacing(2);
        // Legacy `com.hyeongsu.team*` services serve the same port as the new service; install
        // (with service) retires them first, so the user sees what will be cleaned up.
        for legacy in &ps.legacy_services {
            let state = if legacy.running {
                match legacy.pid {
                    Some(pid) => format!("실행 중 · PID {pid}"),
                    None => "실행 중".to_string(),
                }
            } else if legacy.loaded {
                "등록됨".to_string()
            } else {
                "정의 파일만 남음".to_string()
            };
            name_col = name_col.push(
                text(format!(
                    "레거시 서비스 {} ({state}) — 서비스 설치 시 정리(백업)됩니다",
                    legacy.label
                ))
                .size(11)
                .color(p.warning),
            );
        }

        let row_item = container(
            row![name_col, space::horizontal(), cfg_badge, link_badge, svc_badge]
                .spacing(8)
                .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([10, 14])
        .style(theme::subtle_box_style(mode));
        status_list = status_list.push(row_item);
    }

    let status_card = container(status_list)
        .width(Length::Fill)
        .padding(20)
        .style(theme::card_style(mode));

    let quick_cmds = [
        ("Claude Code 실행", "teamclaude run"),
        ("Codex 실행", "teamcodex run"),
        ("게이트웨이 환경변수 출력", "teamgateway env"),
        ("Claude 상태 JSON 조회", "teamclaude status --json"),
        ("BYOK 원클릭 켜기", "teamclaude byok on"),
        ("GUI 앱 실행", "teamproxy gui"),
    ];
    let mut cmd_col = column![text("자주 쓰는 외부 CLI 명령 복사").size(15).color(p.text)].spacing(8);
    for (desc, cmd) in quick_cmds {
        cmd_col = cmd_col.push(
            container(
                row![
                    column![
                        text(desc).size(12).color(p.text_muted),
                        text(cmd).size(13).color(p.text),
                    ]
                    .spacing(2),
                    space::horizontal(),
                    button(text("복사").size(12))
                        .padding([5, 12])
                        .style(theme::btn_secondary(mode))
                        .on_press(Message::CopyText(cmd.to_string(), format!("명령({cmd})을"))),
                ]
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([8, 12])
            .style(theme::subtle_box_style(mode)),
        );
    }

    let cmds_card = container(
        column![
            cmd_col,
            rule::horizontal(1).style(theme::divider_style(mode)),
            text("GUI와 CLI는 동일한 설정 파일 및 로컬 제어 API를 공유하므로 어디서 바꿔도 2초 안에 반영됩니다.")
                .size(11)
                .color(p.text_dim),
        ]
        .spacing(12),
    )
    .width(Length::Fill)
    .padding(20)
    .style(theme::card_style(mode));

    column![header, action_card, external_cli_card(state), status_card, cmds_card]
        .spacing(18)
        .width(Length::Fill)
        .into()
}

/// "외부 AI CLI 도구" card: the five pool CLIs with their detected state and one-click install.
fn external_cli_card(state: &AppState) -> Element<'_, Message> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);

    let header = row![
        column![
            text("외부 AI CLI 도구 (필요한 프로그램만 원클릭 설치)").size(16).color(p.text),
            text("각 풀이 실행하는 공식 CLI를 공식 설치 스크립트로 설치합니다. 쓰는 풀의 CLI만 설치하면 됩니다.")
                .size(12)
                .color(p.text_muted),
        ]
        .spacing(3),
        space::horizontal(),
        button(text(if state.external_cli_scan_in_flight { "확인 중..." } else { "상태 새로고침" }).size(12))
            .padding([6, 12])
            .style(theme::btn_secondary(mode))
            .on_press_maybe((!state.external_cli_scan_in_flight).then_some(Message::RefreshExternalClis)),
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    let mut col = column![header].spacing(8);
    for spec in &ALL_EXTERNAL_CLIS {
        let progress = state.cli_progress(spec.pool);
        col = col.push(external_cli_row(mode, spec, state.external_clis.get(&spec.pool), progress));
    }
    if state.external_clis.is_empty() && state.external_cli_scan_in_flight {
        col = col.push(text("CLI 설치 상태를 확인하는 중...").size(12).color(p.text_dim));
    }

    container(col)
        .width(Length::Fill)
        .padding(20)
        .style(theme::card_style(mode))
        .into()
}

fn external_cli_row<'a>(
    mode: AppThemeMode,
    spec: &'static ExternalCliSpec,
    vm: Option<&'a ExternalCliStatusVm>,
    progress: &'a CliInstallProgress,
) -> Element<'a, Message> {
    let p = theme::palette(mode);
    let installed = vm.is_some_and(|v| v.installed);

    let badge = if progress.is_running() {
        container(text("설치 중...").size(11).color(p.accent))
            .padding([3, 8])
            .style(theme::badge_style(p.accent_soft, p.accent))
    } else if installed {
        let label = match vm.and_then(|v| v.version.as_deref()) {
            Some(v) => format!("설치됨 · {v}"),
            None => "설치됨".to_string(),
        };
        container(text(label).size(11).color(p.success))
            .padding([3, 8])
            .style(theme::badge_style(p.success_soft, p.success))
    } else if vm.is_some() {
        container(text("미설치").size(11).color(p.warning))
            .padding([3, 8])
            .style(theme::badge_style(p.warning_soft, p.warning))
    } else {
        container(text("확인 전").size(11).color(p.text_dim))
            .padding([3, 8])
            .style(theme::badge_style(p.card_elevated, p.text_dim))
    };

    let detail_line = match vm.and_then(|v| v.bin_path.as_deref()).filter(|_| installed) {
        Some(path) => format!("감지 경로: {path}"),
        None => format!("공식 출처: {}", spec.installer_url()),
    };
    let mut name_col = column![
        text(spec.display_name).size(13).color(p.text),
        text(detail_line).size(11).color(p.text_dim),
    ]
    .spacing(2);
    if spec.required_for_login() {
        name_col = name_col.push(
            text("이 풀의 로그인에 필요합니다").size(11).color(p.text_muted),
        );
    }
    if let CliInstallProgress::Succeeded {
        path_hint: Some(hint),
        ..
    } = progress
    {
        name_col = name_col.push(text(hint.as_str()).size(11).color(p.warning));
    }

    let action: Element<'a, Message> = if progress.is_running() {
        button(text("취소").size(12))
            .padding([6, 12])
            .style(theme::btn_danger(mode))
            .on_press(Message::CancelCliInstall(spec.pool))
            .into()
    } else if installed {
        button(text("재설치/업데이트").size(12))
            .padding([6, 12])
            .style(theme::btn_secondary(mode))
            .on_press(Message::StartCliInstall(spec.pool))
            .into()
    } else {
        // Not detected yet: an install might clobber a CLI that is already there.
        button(text("원클릭 설치").size(12))
            .padding([6, 12])
            .style(theme::btn_primary(mode))
            .on_press_maybe(vm.is_some().then_some(Message::StartCliInstall(spec.pool)))
            .into()
    };

    let mut body = column![
        row![name_col, space::horizontal(), badge, action]
            .spacing(8)
            .align_y(Alignment::Center),
    ]
    .spacing(8);

    match progress {
        CliInstallProgress::Running { logs, .. } => {
            body = body.push(log_viewer(mode, logs, CLI_LOG_VIEWER_LINES));
        }
        CliInstallProgress::Failed { error, logs } => {
            body = body.push(failure_actions(mode, spec, error));
            if !logs.is_empty() {
                body = body.push(log_viewer(mode, logs, CLI_LOG_VIEWER_LINES));
            }
        }
        CliInstallProgress::Idle | CliInstallProgress::Succeeded { .. } => {}
    }

    container(body)
        .width(Length::Fill)
        .padding([10, 14])
        .style(theme::subtle_box_style(mode))
        .into()
}

/// The last `max_lines` (already redacted) install output lines.
pub fn log_viewer<'a>(mode: AppThemeMode, logs: &'a [String], max_lines: usize) -> Element<'a, Message> {
    let p = theme::palette(mode);
    let tail = log_tail(logs, max_lines);
    let mut col = column![].spacing(1);
    if tail.is_empty() {
        col = col.push(text("설치 프로그램 출력을 기다리는 중...").size(11).color(p.text_dim));
    }
    for line in tail {
        col = col.push(text(line.as_str()).size(11).color(p.text_muted));
    }
    container(col)
        .width(Length::Fill)
        .padding([8, 12])
        .style(theme::code_box_style(mode))
        .into()
}

/// Error summary + "다시 시도" + "수동 명령 복사" after a failed install.
pub fn failure_actions<'a>(
    mode: AppThemeMode,
    spec: &'static ExternalCliSpec,
    error: &'a str,
) -> Element<'a, Message> {
    let p = theme::palette(mode);
    let cmd = spec.manual_install_command();
    column![
        container(text(format!("설치 오류: {error}")).size(12).color(p.danger))
            .width(Length::Fill)
            .padding([8, 12])
            .style(theme::alert_box_style(p.danger_soft, p.danger)),
        row![
            button(text("다시 시도").size(12))
                .padding([6, 12])
                .style(theme::btn_primary(mode))
                .on_press(Message::StartCliInstall(spec.pool)),
            button(text("수동 명령 복사").size(12))
                .padding([6, 12])
                .style(theme::btn_secondary(mode))
                .on_press(Message::CopyText(cmd, format!("{} 설치 명령을", spec.display_name))),
            text(format!("다른 방법: {}", spec.manual_fallback_hint()))
                .size(11)
                .color(p.text_dim),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    ]
    .spacing(8)
    .into()
}

/// One-click install controls shared by the dashboard card and the login modal: the primary
/// install button, or progress + log preview + cancel while running, or the failure actions.
pub fn cli_install_controls<'a>(
    mode: AppThemeMode,
    spec: &'static ExternalCliSpec,
    progress: &'a CliInstallProgress,
    install_label: &'a str,
) -> Element<'a, Message> {
    let p = theme::palette(mode);
    match progress {
        CliInstallProgress::Running { logs, .. } => column![
            row![
                container(text("설치 중...").size(12).color(p.accent))
                    .padding([4, 10])
                    .style(theme::badge_style(p.accent_soft, p.accent)),
                space::horizontal(),
                button(text("취소").size(12))
                    .padding([6, 12])
                    .style(theme::btn_danger(mode))
                    .on_press(Message::CancelCliInstall(spec.pool)),
            ]
            .align_y(Alignment::Center),
            log_viewer(mode, logs, CLI_LOG_PREVIEW_LINES),
        ]
        .spacing(8)
        .into(),
        CliInstallProgress::Failed { error, .. } => failure_actions(mode, spec, error),
        CliInstallProgress::Idle | CliInstallProgress::Succeeded { .. } => row![
            button(text(install_label).size(13))
                .padding([9, 18])
                .style(theme::btn_primary(mode))
                .on_press(Message::StartCliInstall(spec.pool)),
        ]
        .into(),
    }
}
