//! CLI multicall links, OS auto-start service installer, and quick command helper view.

use crate::backend::pool_display_label;
use crate::state::{AppState, Message};
use crate::theme;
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

    column![header, action_card, status_card, cmds_card]
        .spacing(18)
        .width(Length::Fill)
        .into()
}
