//! Modals (Add Account / Direct Login, Confirmation Dialogs) and Toast Banner.

use crate::backend::{default_import_hint, pool_display_label};
use crate::state::{
    AddAccountModalState, AddAccountTab, AppState, ConfirmAction, LoginFlowState, LoginPreflight,
    Message, Toast, ACCOUNT_FIRST_FIELD, ACCOUNT_FORM_SCROLL,
};
use crate::theme::{self, AppThemeMode, UiRenderer};
use crate::views::{busy, heading, Ui};
use crate::views::install::cli_install_controls;
use teamproxy_core::cli_tools::{external_cli_for_pool, oauth_login_blocked_without_cli};
use iced::widget::{button, checkbox, column, container, opaque, row, rule, scrollable, space, text, text_input};
use iced::{Alignment, Element, Length};
use teamproxy_core::config::PoolKind;
use teamproxy_core::providers::gateway::GatewayPreset;

pub fn toast_banner<'a, R>(
    mode: AppThemeMode,
    toast: &'a Toast,
) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let p = theme::palette(mode);
    let fg = if toast.is_error { p.danger } else { p.success };
    container(
        row![
            text(&toast.message).size(theme::SMALL).color(fg).wrapping(text::Wrapping::WordOrGlyph).width(Length::Fill),
            button(text("닫기").size(theme::SMALL))
                .padding([3, 8])
                .style(theme::btn_secondary(mode))
                .on_press(Message::DismissToast),
        ]
        .spacing(12)
        .align_y(Alignment::Center),
    )
    .padding([10, 14])
    .max_width(550)
    .style(theme::alert_box_style(mode, fg))
    .into()
}

pub fn add_account_modal<'a, R: UiRenderer + 'a>(
    state: &'a AppState,
    modal: &'a AddAccountModalState,
) -> Ui<'a, R> {
    let mode = state.theme_mode;
    let busy = submit_busy_label(state);
    let is_waiting = matches!(modal.flow, LoginFlowState::Waiting { .. });

    let title = if modal.is_reauth {
        format!("{} · 계정 재인증", pool_display_label(modal.pool))
    } else {
        format!("{} · 계정 추가 / 로그인", pool_display_label(modal.pool))
    };

    let header = row![
        heading(mode, title),
        space::horizontal(),
        button(text("닫기").size(theme::SMALL))
            .padding([5, 10])
            .style(theme::btn_secondary(mode))
            .on_press(Message::CloseAddAccountModal),
    ]
    .align_y(Alignment::Center);

    let body = if modal.pool == PoolKind::Gateway {
        gateway_add_body(mode, modal, busy)
    } else {
        let can_switch_tab = can_switch_modal_tab(is_waiting, busy.is_some());
        let mut tabs = row![
            button(text("① 브라우저 로그인").size(theme::SMALL))
                .padding([7, 12])
                .style(theme::btn_choice(mode, modal.tab == AddAccountTab::Browser))
                .on_press_maybe(
                    can_switch_tab.then_some(Message::SetAddAccountTab(AddAccountTab::Browser)),
                ),
            button(text("② 기존 CLI 가져오기").size(theme::SMALL))
                .padding([7, 12])
                .style(theme::btn_choice(mode, modal.tab == AddAccountTab::Import))
                .on_press_maybe(
                    can_switch_tab.then_some(Message::SetAddAccountTab(AddAccountTab::Import)),
                ),
        ]
        .spacing(8);

        if modal.api_key_tab_available() {
            tabs = tabs.push(
                button(text("③ API 키 추가").size(theme::SMALL))
                    .padding([7, 12])
                    .style(theme::btn_choice(mode, modal.tab == AddAccountTab::ApiKey))
                    .on_press_maybe(
                        can_switch_tab.then_some(Message::SetAddAccountTab(AddAccountTab::ApiKey)),
                    ),
            );
        }

        let preflight = state
            .modal_login_preflight()
            .unwrap_or(LoginPreflight::NotNeeded);
        let login_allowed = preflight.login_allowed();
        let body: Ui<'a, R> = match modal.tab {
            AddAccountTab::Browser => browser_login_tab(mode, modal, login_allowed, busy.is_some()),
            AddAccountTab::Import => import_tab(mode, modal, busy),
            AddAccountTab::ApiKey if modal.api_key_tab_available() => {
                api_key_tab(mode, modal, busy)
            }
            AddAccountTab::ApiKey => browser_login_tab(mode, modal, login_allowed, busy.is_some()),
        };

        let mut col = column![].spacing(14);
        if let Some(card) = cli_preflight_card(state, modal, preflight) {
            col = col.push(card);
        }
        col.push(tabs).push(body).into()
    };

    let card = container(column![
        header,
        rule::horizontal(1).style(theme::divider_style(mode)),
        scrollable(container(body).padding(iced::Padding::new(0.0).right(12)).width(Length::Fill))
            .id(ACCOUNT_FORM_SCROLL)
            .style(theme::scrollable_style(mode)),
    ].spacing(14))
    .width(560)
    .padding(22)
    .style(theme::modal_card_style(mode));

    opaque(
        container(card)
            .padding(12)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .style(theme::modal_backdrop_style(mode)),
    )
}

/// Why a modal's submit button (가져오기 · API 키 · 게이트웨이 키) is disabled: the running
/// action's label — this modal's own submission ("… 추가 중...", `set_modal_busy`) or an action
/// started before the modal opened, whose end re-enables the button just the same. Shown with a
/// ring beside the button because the modal covers the main screen's busy strip. `None`: idle.
fn submit_busy_label(state: &AppState) -> Option<&str> {
    state.busy_action.as_deref()
}

/// Bottom row of a modal tab: [ring + running action] … [submit button].
fn submit_row<'a, R: UiRenderer + 'a>(
    mode: AppThemeMode,
    busy: Option<&'a str>,
    submit_button: impl Into<Ui<'a, R>>,
) -> Ui<'a, R> {
    let mut r = row![].spacing(10).align_y(Alignment::Center);
    if let Some(label) = busy {
        r = r.push(busy::inline(mode, label, theme::SMALL));
    }
    r.push(space::horizontal()).push(submit_button).into()
}

fn gateway_add_body<'a, R: UiRenderer + 'a>(
    mode: AppThemeMode,
    modal: &'a AddAccountModalState,
    busy: Option<&'a str>,
) -> Ui<'a, R> {
    let p = theme::palette(mode);
    let submit = busy.is_none().then_some(Message::SubmitGatewayAccount);
    let mut preset_row = row![].spacing(8);
    for preset in GatewayPreset::ALL {
        preset_row = preset_row.push(
            button(text(preset.display_name()).size(theme::SMALL))
                .padding([8, 12])
                .style(theme::btn_choice(mode, modal.gateway_preset == preset))
                .on_press(Message::SelectGatewayPreset(preset)),
        );
    }

    let url_placeholder = match modal.gateway_preset {
        GatewayPreset::OpenRouter => "https://openrouter.ai/api",
        GatewayPreset::OpenGateway => "https://apis.opengateway.ai",
        GatewayPreset::Custom => "예: https://api.deepseek.com 또는 http://127.0.0.1:11434/v1",
    };

    let mut col = column![
        text("프리셋 선택 (OpenAI · Anthropic 호환 게이트웨이)")
            .size(theme::SMALL)
            .color(p.text_muted),
        preset_row,
        text("Base URL").size(theme::SMALL).color(p.text_muted),
        text_input(url_placeholder, &modal.gateway_url)
            .id(ACCOUNT_FIRST_FIELD)
            .padding(10)
            .style(theme::input_style(mode))
            .on_input(Message::GatewayUrlChanged)
            .on_submit_maybe(submit.clone()),
        text("계정 이름 (비워 두면 자동 부여)").size(theme::SMALL).color(p.text_muted),
        text_input("예: openrouter-1", &modal.account_name)
            .padding(10)
            .style(theme::input_style(mode))
            .on_input(Message::AddModalNameChanged)
            .on_submit_maybe(submit.clone()),
        text("API 키").size(theme::SMALL).color(p.text_muted),
        row![
            text_input("sk-or-v1-... 또는 게이트웨이 키", &modal.api_key)
                .secure(!modal.show_api_key)
                .padding(10)
                .style(theme::input_style(mode))
                .on_input(Message::AddModalApiKeyChanged)
                .on_submit_maybe(submit.clone()),
            button(text(if modal.show_api_key { "숨기기" } else { "보기" }).size(theme::SMALL))
                .padding([10, 12])
                .style(theme::btn_secondary(mode))
                .on_press(Message::AddModalToggleShowApiKey),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
        text("기본 모델 (선택 사항)").size(theme::SMALL).color(p.text_muted),
        text_input("예: anthropic/claude-sonnet-4", &modal.gateway_model)
            .padding(10)
            .style(theme::input_style(mode))
            .on_input(Message::GatewayModelChanged)
            .on_submit_maybe(submit.clone()),
    ]
    .spacing(9);

    if let LoginFlowState::Error(ref err) = modal.flow {
        col = col.push(error_box(mode, format!("추가 오류: {err}")));
    }

    col = col.push(submit_row(
        mode,
        busy,
        button(text("게이트웨이 키 추가").size(theme::SMALL))
            .padding([9, 18])
            .style(theme::btn_primary(mode))
            .on_press_maybe(submit),
    ));
    col.into()
}

/// Squared error notice inside a modal (multi-line messages must not be clipped by a pill).
fn error_box<'a, R: UiRenderer + 'a>(mode: AppThemeMode, message: String) -> Ui<'a, R> {
    let p = theme::palette(mode);
    container(text(message).size(theme::SMALL).color(p.danger).wrapping(text::Wrapping::WordOrGlyph))
        .width(Length::Fill)
        .padding([8, 12])
        .style(theme::alert_box_style(mode, p.danger))
        .into()
}

fn can_switch_modal_tab(is_waiting: bool, busy: bool) -> bool {
    !is_waiting && !busy
}

fn can_start_browser_login(login_allowed: bool, busy: bool) -> bool {
    login_allowed && !busy
}

/// Enter in a field of the browser-login tab starts the login (or retries after an error);
/// while a login is already waiting or another submission is busy, it does nothing.
fn browser_login_submit(modal: &AddAccountModalState, busy: bool) -> Option<Message> {
    (!busy && !matches!(modal.flow, LoginFlowState::Waiting { .. }))
        .then_some(Message::StartBrowserLogin)
}

/// Preflight card at the top of the add-account modal when the pool's CLI is missing (or was
/// just installed from here). `None` when nothing needs saying.
fn cli_preflight_card<'a, R: UiRenderer + 'a>(
    state: &'a AppState,
    modal: &'a AddAccountModalState,
    preflight: LoginPreflight,
) -> Option<Ui<'a, R>> {
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    let spec = external_cli_for_pool(modal.pool)?;
    let progress = state.cli_progress(modal.pool);
    let required = matches!(
        preflight,
        LoginPreflight::Required | LoginPreflight::Installing { blocks_login: true }
    );
    let card: Ui<'a, R> = match preflight {
        LoginPreflight::NotNeeded => return None,
        LoginPreflight::JustInstalled { version } => {
            let label = match version {
                Some(v) => format!("설치 완료 ({v})"),
                None => "설치 완료".to_string(),
            };
            row![
                container(text(label).size(theme::SMALL).color(p.success))
                    .padding([4, 10])
                    .style(theme::badge_style(mode, p.success)),
                text(format!("{} 준비됨 · 바로 로그인할 수 있습니다.", spec.display_name))
                    .size(theme::SMALL)
                    .color(p.text_muted),
            ]
            .spacing(10)
            .align_y(Alignment::Center)
            .into()
        }
        LoginPreflight::Skipped => checkbox(true)
            .label("CLI 없이 계정만 먼저 등록하기 (설치 안내 숨김)")
            .on_toggle(Message::SetCliPreflightSkipped)
            .style(theme::checkbox_style(mode))
            .text_size(theme::BODY)
            .into(),
        LoginPreflight::Recommended { .. }
        | LoginPreflight::Required
        | LoginPreflight::Installing { .. } => {
            // The reason comes from the one rule the CLI `login` preflight shares.
            let blocked_reason =
                oauth_login_blocked_without_cli(modal.pool, state.agy_custom_oauth);
            let (title, body) = match blocked_reason.filter(|_| required) {
                Some(reason) => (
                    format!("{}가 먼저 필요합니다", spec.display_name),
                    format!(
                        "{reason} 설치가 끝나면 로그인 버튼이 바로 켜집니다. ② 기존 CLI 가져오기는 지금도 쓸 수 있습니다."
                    ),
                ),
                None => (
                    format!("{}가 아직 설치되어 있지 않습니다", spec.display_name),
                    "로그인 후 터미널에서 바로 실행하려면 CLI를 먼저 설치하는 것을 권장합니다."
                        .to_string(),
                ),
            };
            let mut col = column![
                text(title).size(theme::BODY).color(p.text),
                text(body).size(theme::SMALL).color(p.text_muted),
            ]
            .spacing(8);
            col = col.push(cli_install_controls(mode, spec, progress, "CLI 먼저 원클릭 설치"));
            if !required {
                col = col.push(
                    checkbox(false)
                        .label("CLI 없이 계정만 먼저 등록하기")
                        .on_toggle(Message::SetCliPreflightSkipped)
                        .style(theme::checkbox_style(mode))
                        .text_size(theme::BODY),
                );
            }
            col.into()
        }
    };
    Some(
        container(card)
            .width(Length::Fill)
            .padding([10, 14])
            .style(theme::subtle_box_style(mode))
            .into(),
    )
}

fn browser_login_tab<'a, R: UiRenderer + 'a>(
    mode: AppThemeMode,
    modal: &'a AddAccountModalState,
    login_allowed: bool,
    busy: bool,
) -> Ui<'a, R> {
    let p = theme::palette(mode);
    let can_start = can_start_browser_login(login_allowed, busy);
    let mut col = column![
        account_name_label(modal, "계정 이름 (비워 두면 자동 번호 부여)", p.text_muted),
        account_name_input(
            mode,
            modal,
            "예: claude-1",
            browser_login_submit(modal, busy),
        ),
    ]
    .spacing(10);

    if modal.pool == PoolKind::Codex {
        col = col.push(
            checkbox(modal.device_auth)
                .label("디바이스 코드 모드 (--device-auth · 원격/헤드리스 환경용)")
                .on_toggle(Message::AddModalDeviceAuthToggled)
                .style(theme::checkbox_style(mode))
                .text_size(theme::BODY),
        );
    }

    match &modal.flow {
        LoginFlowState::Idle => {
            col = col.push(
                text(if login_allowed {
                    "버튼을 누르면 기본 브라우저가 자동으로 열리고, 로그인 완료 시 설정 저장 및 실행 중 서버에 즉시 반영됩니다."
                } else {
                    "이 로그인은 CLI가 필요합니다. 위에서 CLI를 먼저 설치하면 버튼이 켜집니다 (② 기존 CLI 가져오기는 지금도 됩니다)."
                })
                .size(theme::SMALL)
                .color(if login_allowed { p.text_muted } else { p.warning }),
            );
            col = col.push(
                row![
                    space::horizontal(),
                    button(text("브라우저로 로그인 시작").size(theme::BODY))
                        .padding([10, 20])
                        .style(theme::btn_primary(mode))
                        .on_press_maybe(can_start.then_some(Message::StartBrowserLogin)),
                ]
                .align_y(Alignment::Center),
            );
        }
        LoginFlowState::Waiting {
            auth_url,
            user_code,
            supports_manual_code,
            status_text,
        } => {
            // The login is still running (browser, device code or pasted code pending).
            col = col.push(busy::strip(mode, status_text.as_str(), theme::SMALL));

            if let Some(code) = user_code {
                col = col.push(
                    container(
                        column![
                            text("인증 코드 (브라우저에 아래 코드를 입력하세요)")
                                .size(theme::SMALL)
                                .color(p.text_muted),
                            row![
                                text(code).size(theme::TITLE).color(p.text),
                                space::horizontal(),
                                button(text("코드 복사").size(theme::SMALL))
                                    .padding([8, 14])
                                    .style(theme::btn_secondary(mode))
                                    .on_press(Message::CopyText(
                                        code.clone(),
                                        "인증 코드를".to_string(),
                                    )),
                            ]
                            .align_y(Alignment::Center),
                        ]
                        .spacing(8),
                    )
                    .width(Length::Fill)
                    .padding(14)
                    .style(theme::alert_box_style(mode, p.accent)),
                );
            }

            if let Some(url) = auth_url {
                col = col.push(
                    row![
                        button(text("URL 다시 열기").size(theme::SMALL))
                            .padding([7, 14])
                            .style(theme::btn_primary(mode))
                            .on_press(Message::OpenUrl(url.clone())),
                        button(text("URL 복사").size(theme::SMALL))
                            .padding([7, 14])
                            .style(theme::btn_secondary(mode))
                            .on_press(Message::CopyText(
                                url.clone(),
                                "로그인 URL을".to_string(),
                            )),
                    ]
                    .spacing(8),
                );
            }

            if *supports_manual_code {
                col = col.push(rule::horizontal(1).style(theme::divider_style(mode)));
                col = col.push(
                    text("콜백이 자동으로 돌아오지 않는 경우, 브라우저에 표시된 인증 코드(또는 콜백 URL)를 붙여넣으세요:")
                        .size(theme::SMALL)
                        .color(p.text_muted),
                );
                col = col.push(
                    row![
                        text_input("인증 코드 또는 콜백 URL 붙여넣기", &modal.manual_code_input)
                            .padding(9)
                            .style(theme::input_style(mode))
                            .on_input(Message::AddModalManualCodeChanged)
                            .on_submit(Message::SubmitManualAuthCode),
                        button(text("제출").size(theme::SMALL))
                            .padding([9, 16])
                            .style(theme::btn_secondary(mode))
                            .on_press(Message::SubmitManualAuthCode),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                );
            }
        }
        LoginFlowState::Error(err) => {
            col = col.push(error_box(mode, format!("로그인 오류: {err}")));
            col = col.push(
                row![
                    space::horizontal(),
                    button(text("다시 시도").size(theme::SMALL))
                        .padding([9, 18])
                        .style(theme::btn_primary(mode))
                        .on_press_maybe(can_start.then_some(Message::StartBrowserLogin)),
                ],
            );
        }
    }

    col.into()
}

fn account_name_label<'a, R: UiRenderer + 'a>(
    modal: &AddAccountModalState,
    add_label: &'a str,
    color: iced::Color,
) -> Ui<'a, R> {
    let label = if modal.is_reauth {
        "재인증 대상 계정 (같은 계정으로 로그인해야 저장됩니다)"
    } else {
        add_label
    };
    text(label).size(theme::SMALL).color(color).into()
}

/// Account name field; locked (read-only) for a re-authentication, whose target is fixed.
/// `submit`: what Enter in the field does (the tab's primary action).
fn account_name_input<'a, R: UiRenderer + 'a>(
    mode: AppThemeMode,
    modal: &'a AddAccountModalState,
    placeholder: &'a str,
    submit: Option<Message>,
) -> Ui<'a, R> {
    let input = text_input(placeholder, &modal.account_name)
        .padding(10)
        .style(theme::input_style(mode))
        .on_submit_maybe(submit);
    if modal.is_reauth {
        input.into()
    } else {
        input.id(ACCOUNT_FIRST_FIELD).on_input(Message::AddModalNameChanged).into()
    }
}

fn import_tab<'a, R: UiRenderer + 'a>(
    mode: AppThemeMode,
    modal: &'a AddAccountModalState,
    busy: Option<&'a str>,
) -> Ui<'a, R> {
    let p = theme::palette(mode);
    let hint = default_import_hint(modal.pool);
    let submit = busy.is_none().then_some(Message::SubmitImportAccount);
    let mut col = column![
        text(format!("기본 가져오기 경로  {hint}"))
            .wrapping(text::Wrapping::WordOrGlyph)
            .size(theme::SMALL)
            .color(p.text_muted),
        account_name_label(modal, "계정 이름 (비워 두면 자동 부여)", p.text_muted),
        account_name_input(mode, modal, "예: claude-1", submit.clone()),
        text("직접 파일 경로 지정 (선택 사항 · --file)")
            .size(theme::SMALL)
            .color(p.text_muted),
        text_input("비워 두면 위 기본 경로/키체인에서 자동으로 읽습니다", &modal.import_file)
            .padding(10)
            .style(theme::input_style(mode))
            .on_input(Message::AddModalImportFileChanged)
            .on_submit_maybe(submit.clone()),
    ]
    .spacing(10);

    if let LoginFlowState::Error(ref err) = modal.flow {
        col = col.push(error_box(mode, format!("가져오기 오류: {err}")));
    }

    col = col.push(submit_row(
        mode,
        busy,
        button(text("기존 CLI 로그인 가져오기").size(theme::SMALL))
            .padding([9, 18])
            .style(theme::btn_primary(mode))
            .on_press_maybe(submit),
    ));
    col.into()
}

fn api_key_tab<'a, R: UiRenderer + 'a>(
    mode: AppThemeMode,
    modal: &'a AddAccountModalState,
    busy: Option<&'a str>,
) -> Ui<'a, R> {
    let p = theme::palette(mode);
    let submit = busy.is_none().then_some(Message::SubmitApiKeyAccount);
    let mut col = column![
        text("계정 이름").size(theme::SMALL).color(p.text_muted),
        text_input("예: claude-api-1", &modal.account_name)
            .padding(10)
            .style(theme::input_style(mode))
            .on_input(Message::AddModalNameChanged)
            .on_submit_maybe(submit.clone()),
        text("API 키").size(theme::SMALL).color(p.text_muted),
        row![
            text_input("sk-ant-...", &modal.api_key)
                .secure(!modal.show_api_key)
                .padding(10)
                .style(theme::input_style(mode))
                .on_input(Message::AddModalApiKeyChanged)
                .on_submit_maybe(submit.clone()),
            button(text(if modal.show_api_key { "숨기기" } else { "보기" }).size(theme::SMALL))
                .padding([10, 12])
                .style(theme::btn_secondary(mode))
                .on_press(Message::AddModalToggleShowApiKey),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    ]
    .spacing(10);

    if let LoginFlowState::Error(ref err) = modal.flow {
        col = col.push(error_box(mode, format!("추가 오류: {err}")));
    }

    col = col.push(submit_row(
        mode,
        busy,
        button(text("API 키 계정 추가").size(theme::SMALL))
            .padding([9, 18])
            .style(theme::btn_primary(mode))
            .on_press_maybe(submit),
    ));
    col.into()
}

pub fn confirm_modal<'a, R: UiRenderer + 'a>(
    mode: AppThemeMode,
    action: &'a ConfirmAction,
) -> Ui<'a, R> {
    let p = theme::palette(mode);
    let (title, body, confirm_label) = match action {
        ConfirmAction::RemoveAccount { name, .. } => (
            "계정 제거 확인",
            format!("계정 \"{name}\"을 정말 제거할까요?\n제거하면 설정에서 삭제되고 실행 중인 프록시에도 즉시 반영됩니다."),
            "제거하기",
        ),
        ConfirmAction::RotateByokKey { .. } => (
            "BYOK 고정 API 키 재발급",
            "새 고정 API 키를 발급하면 기존 키로 연결된 외부 AI 앱의 인증이 즉시 중단됩니다.\n계속 진행할까요?".to_string(),
            "새 키 발급",
        ),
        ConfirmAction::RotateSharedByokKey => (
            "전 풀 공통 BYOK 마스터 키 재발급",
            "6개 풀 전체에 즉시 적용되며 기존 마스터 키를 쓰던 외부 앱은 새 키로 교체해야 합니다.\n계속 진행할까요?".to_string(),
            "마스터 키 재발급",
        ),
        ConfirmAction::RotateRemoteToken { .. } => (
            "원격 접속 토큰 재발급",
            "원격 토큰을 새로 발급하면 기존 토큰을 쓰는 원격 클라이언트를 다시 연결해야 합니다.\n계속 진행할까요?".to_string(),
            "재발급",
        ),
        ConfirmAction::UninstallAll { purge } => (
            "CLI 링크 · 서비스 제거 확인",
            format!(
                "설치된 {}개 풀 CLI 심볼릭 링크와 OS 자동 시작 서비스를 모두 제거할까요?\n{}",
                PoolKind::ALL.len(),
                if *purge {
                    "(풀 설정 파일·서버 상태·쿼터 캐시도 함께 삭제되며 되돌릴 수 없습니다.)"
                } else {
                    "(계정 설정 파일은 그대로 유지됩니다.)"
                }
            ),
            "제거하기",
        ),
    };

    let card = container(
        column![
            heading(mode, title),
            scrollable(text(body).size(theme::SMALL).color(p.text_muted).wrapping(text::Wrapping::WordOrGlyph))
                .style(theme::scrollable_style(mode)),
            row![
                space::horizontal(),
                button(text("취소").size(theme::SMALL))
                    .padding([8, 16])
                    .style(theme::btn_secondary(mode))
                    .on_press(Message::ConfirmModalCancel),
                button(text(confirm_label).size(theme::SMALL))
                    .padding([8, 16])
                    .style(theme::btn_danger(mode))
                    .on_press(Message::ConfirmModalProceed),
            ]
            .spacing(10),
        ]
        .spacing(16),
    )
    .width(440)
    .padding(22)
    .style(theme::modal_card_style(mode));

    opaque(
        container(card)
            .padding(12)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .style(theme::modal_backdrop_style(mode)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_starts_a_browser_login_only_when_none_is_waiting() {
        let mut modal = AddAccountModalState::new(PoolKind::Anthropic, "claude-1".to_string(), 1);
        assert!(matches!(browser_login_submit(&modal, false), Some(Message::StartBrowserLogin)));
        assert!(browser_login_submit(&modal, true).is_none());
        modal.flow = LoginFlowState::Waiting {
            auth_url: None,
            user_code: None,
            supports_manual_code: true,
            status_text: String::new(),
        };
        assert!(browser_login_submit(&modal, false).is_none());
        modal.flow = LoginFlowState::Error("x".to_string());
        assert!(matches!(browser_login_submit(&modal, false), Some(Message::StartBrowserLogin)));
        assert!(browser_login_submit(&modal, true).is_none());
    }

    #[test]
    fn modal_tab_switch_and_browser_login_disable_while_busy() {
        assert!(can_switch_modal_tab(false, false));
        assert!(!can_switch_modal_tab(false, true));
        assert!(!can_switch_modal_tab(true, false));
        assert!(!can_switch_modal_tab(true, true));

        assert!(can_start_browser_login(true, false));
        assert!(!can_start_browser_login(true, true));
        assert!(!can_start_browser_login(false, false));
        assert!(!can_start_browser_login(false, true));
    }

    use crate::backend::LoginStreamEvent;
    use crate::views::install::tests::spinner_count;

    fn state_with_modal(pool: PoolKind, tab: AddAccountTab) -> AppState {
        let mut st = AppState::initial();
        let mut modal = AddAccountModalState::new(pool, "acct-1".to_string(), 1);
        modal.tab = tab;
        st.add_modal = Some(modal);
        st
    }

    fn modal_rings(st: &AppState) -> usize {
        let modal = st.add_modal.as_ref().expect("modal open");
        spinner_count(&add_account_modal::<iced::Renderer>(st, modal))
    }

    fn finish_submission(st: &mut AppState, res: Result<String, String>) {
        let seq = st.add_modal.as_ref().expect("modal open").seq;
        let _ = st.update(Message::LoginEvent(seq, LoginStreamEvent::Finished(res)));
    }

    #[test]
    fn login_waiting_badge_spins_until_the_login_ends() {
        let mut st = state_with_modal(PoolKind::Anthropic, AddAccountTab::Browser);
        assert_eq!(modal_rings(&st), 0, "idle");
        st.add_modal.as_mut().unwrap().flow = LoginFlowState::Waiting {
            auth_url: Some("https://example.invalid/auth".to_string()),
            user_code: Some("ABCD-1234".to_string()),
            supports_manual_code: true,
            status_text: "브라우저에서 로그인을 기다리는 중...".to_string(),
        };
        assert_eq!(modal_rings(&st), 1, "waiting");
        // Failure: error box, no ring.
        finish_submission(&mut st, Err("거부됨".to_string()));
        assert!(matches!(st.add_modal.as_ref().unwrap().flow, LoginFlowState::Error(_)));
        assert_eq!(modal_rings(&st), 0, "after error");
    }

    #[test]
    fn modal_submit_shows_its_running_action_beside_the_button() {
        let cases = [
            (PoolKind::Anthropic, AddAccountTab::Import, Message::SubmitImportAccount, "기존 CLI 로그인 가져오는 중..."),
            (PoolKind::Anthropic, AddAccountTab::ApiKey, Message::SubmitApiKeyAccount, "API 키 계정 추가 중..."),
            (PoolKind::Gateway, AddAccountTab::Browser, Message::SubmitGatewayAccount, "게이트웨이 키 추가 중..."),
        ];
        for (pool, tab, submit, label) in cases {
            // Failure keeps the modal open: the ring goes, the error shows.
            let mut st = state_with_modal(pool, tab);
            assert_eq!(submit_busy_label(&st), None);
            assert_eq!(modal_rings(&st), 0, "{label} idle");
            let _ = st.update(submit.clone());
            assert!(st.modal_busy_owned);
            assert_eq!(submit_busy_label(&st), Some(label));
            assert_eq!(modal_rings(&st), 1, "{label} running");
            finish_submission(&mut st, Err("실패".to_string()));
            assert_eq!(submit_busy_label(&st), None, "{label} failed");
            assert_eq!(modal_rings(&st), 0, "{label} failed");

            // Success closes the modal and releases the busy label with it.
            let mut st = state_with_modal(pool, tab);
            let _ = st.update(submit.clone());
            finish_submission(&mut st, Ok("추가됨".to_string()));
            assert!(st.add_modal.is_none() && st.busy_action.is_none(), "{label} ok");

            // Cancel (closing the modal mid-submission) releases it too.
            let mut st = state_with_modal(pool, tab);
            let _ = st.update(submit);
            let _ = st.update(Message::CloseAddAccountModal);
            assert!(st.add_modal.is_none() && st.busy_action.is_none(), "{label} closed");
        }
    }

    /// An action started before the modal opened keeps the submit button disabled; the modal
    /// says which one (the main screen's busy strip is under the backdrop).
    #[test]
    fn modal_explains_a_disabled_submit_during_another_action() {
        let mut st = state_with_modal(PoolKind::Anthropic, AddAccountTab::Import);
        st.busy_action = Some("서버 시작 중...".to_string());
        assert!(!st.modal_busy_owned);
        assert_eq!(submit_busy_label(&st), Some("서버 시작 중..."));
        assert_eq!(modal_rings(&st), 1);
        let _ = st.update(Message::ActionFinished(Ok("시작됨".to_string())));
        assert_eq!(submit_busy_label(&st), None);
        assert_eq!(modal_rings(&st), 0);
    }

    /// The confirm dialog closes on 진행 and the main screen's busy strip takes over.
    #[test]
    fn confirm_modal_hands_its_wait_to_the_main_busy_strip() {
        let mut st = AppState::initial();
        let action = ConfirmAction::UninstallAll { purge: false };
        assert_eq!(spinner_count(&confirm_modal::<iced::Renderer>(st.theme_mode, &action)), 0);
        st.confirm_modal = Some(action);
        let _ = st.update(Message::ConfirmModalProceed);
        assert!(st.confirm_modal.is_none());
        assert_eq!(st.busy_action.as_deref(), Some("CLI 및 서비스 제거 중..."));
    }
}
