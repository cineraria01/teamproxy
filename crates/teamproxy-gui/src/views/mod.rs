//! Root view composition for TeamProxy GUI.

pub mod busy;
pub mod byok;
pub mod dashboard;
pub mod forecast;
pub mod gemini_mcp;
pub mod ime_input;
pub mod install;
#[cfg(all(test, debug_assertions))]
mod look_test;
pub mod modals;
pub mod remote;
pub mod sidebar;
pub mod usage;

use crate::state::{AppState, Message, NavTab};
use crate::theme::{self, AppThemeMode, UiRenderer};
use iced::widget::text::{IntoFragment, Wrapping};
use iced::widget::{column, container, row, scrollable, stack, text, Text};
use iced::{Alignment, Element, Length};

/// Stable identifier for targeting the main content `Scrollable` in tests and
/// `operation::scrollable` calls (iced 0.14 `Tree::diff` matches state by tree position + `Tag`,
/// not by `Id`; scroll state preservation comes from keeping fixed tree slots in `compose_root`).
pub const MAIN_SCROLL_ID: iced::widget::Id = iced::widget::Id::new("teamproxy-main-scroll");

pub fn view(state: &AppState) -> Element<'_, Message> {
    view_with_renderer(state)
}

fn view_with_renderer<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let main_content = match state.nav_tab {
        NavTab::Dashboard => dashboard::view_with_renderer(state),
        NavTab::Usage => usage::view(state),
        NavTab::Byok => byok::view(state),
        NavTab::Remote => remote::view(state),
        NavTab::Install => install::view(state),
    };

    compose_root(
        state,
        install::update_banner(state),
        main_content,
        state.add_modal.as_ref().map(|m| modals::add_account_modal(state, m)),
        state.confirm_modal.as_ref().map(|c| modals::confirm_modal(state.theme_mode, c)),
    )
}

/// A piece of a screen, drawn by the app's renderer or by a test's.
type Ui<'a, R> = Element<'a, Message, iced::Theme, R>;

/// The one large line at the top of a page.
fn page_title<'a, R>(mode: AppThemeMode, title: impl IntoFragment<'a>) -> Text<'a, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    text(title)
        .size(theme::TITLE)
        .font(theme::strong())
        .color(theme::palette(mode).text)
        .wrapping(Wrapping::WordOrGlyph)
}

/// Page title with the line that explains the page.
fn page_head<'a, R>(mode: AppThemeMode, title: &'a str, note: &'a str) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let note = text(note).size(theme::BODY).color(theme::palette(mode).text_muted);
    column![page_title(mode, title), note.wrapping(Wrapping::WordOrGlyph)].spacing(4).into()
}

/// Heading of a card or a section.
fn heading<'a, R>(mode: AppThemeMode, title: impl IntoFragment<'a>) -> Text<'a, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    text(title)
        .size(theme::HEADING)
        .font(theme::strong())
        .color(theme::palette(mode).text)
        .wrapping(Wrapping::WordOrGlyph)
}

/// Zero-sized placeholder whose `size_hint` is `(Shrink, Shrink)` — never `is_void()` — so
/// `Column::push` and `Stack::push` always keep a fixed child slot. Keeps iced 0.14's positional
/// `Tree::diff` from shifting sibling indices (which resets `Scrollable` offsets and modal inputs)
/// while taking 0px of layout space and intercepting no pointer events.
fn empty_slot<'a, R>() -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    column![].into()
}

/// The running user action (`busy_action`: server start/stop, account switch, BYOK, remote,
/// CLI install, …) as a spinning strip pinned above the main scroll area, so it stays in view
/// on every tab, however far the page is scrolled, and after a confirm dialog closes. Every
/// button it blocks is disabled while it shows; it disappears when the action finishes.
fn busy_strip_slot<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    match state.busy_action.as_deref() {
        Some(label) => container(busy::strip(state.theme_mode, label, theme::SMALL))
            .padding(PINNED_PADDING)
            .width(Length::Fill)
            .into(),
        None => empty_slot(),
    }
}

/// Page padding, and the padding of what is pinned above the page.
const PAGE_PADDING: [u16; 2] = [24, 28];
const PINNED_PADDING: iced::Padding = iced::Padding { top: 12.0, right: 28.0, bottom: 0.0, left: 28.0 };

/// Why the selected pool's config file cannot be read, pinned like the busy strip: every tab shows
/// that pool, and none of what it then shows comes from its file.
fn config_error_slot<'a, R>(state: &'a AppState) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode = state.theme_mode;
    let p = theme::palette(mode);
    match state.detail.config_error.as_deref() {
        Some(why) => container(
            container(
                text(format!("{} · {why}", crate::backend::pool_display_label(state.detail.pool)))
                    .size(theme::SMALL)
                    .color(p.warning)
                    .wrapping(Wrapping::WordOrGlyph),
            )
            .width(Length::Fill)
            .padding([10, 12])
            .style(theme::alert_box_style(mode, p.warning)),
        )
        .padding(PINNED_PADDING)
        .width(Length::Fill)
        .into(),
        None => empty_slot(),
    }
}

fn compose_root<'a, R>(
    state: &'a AppState,
    update_banner: Option<Element<'a, Message, iced::Theme, R>>,
    main_content: Element<'a, Message, iced::Theme, R>,
    add_modal: Option<Element<'a, Message, iced::Theme, R>>,
    confirm_modal: Option<Element<'a, Message, iced::Theme, R>>,
) -> Element<'a, Message, iced::Theme, R>
where
    R: UiRenderer + 'a,
{
    let mode: AppThemeMode = state.theme_mode;

    let main_scroll = scrollable(container(main_content).padding(PAGE_PADDING).width(Length::Fill))
        .id(MAIN_SCROLL_ID)
        .direction(scrollable::Direction::Vertical(
            scrollable::Scrollbar::new()
                .width(5)
                .scroller_width(5)
                .margin(2),
        ))
        .style(theme::scrollable_style(mode))
        .width(Length::Fill)
        .height(Length::Fill);
    // "새 버전이 준비되었습니다" banner pinned at the top of the main area (does not scroll).
    // Always keep `[banner_slot, busy_slot, config_slot, main_scroll]` in fixed slots so
    // showing/hiding the banner, the busy strip or the config error never shifts `main_scroll` in iced's positional `Tree::diff`.
    let banner_slot = update_banner
        .map(|banner| container(banner).padding(PINNED_PADDING).into())
        .unwrap_or_else(empty_slot);
    let busy_slot = busy_strip_slot(state);
    let config_slot = config_error_slot(state);
    let main_column = column![banner_slot, busy_slot, config_slot, main_scroll]
        .width(Length::Fill)
        .height(Length::Fill);
    let main_pane = container(main_column)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::app_bg_style(mode));

    let base_layout: Element<'a, Message, iced::Theme, R> = column![
        sidebar::window_head(state),
        row![main_pane, sidebar::side_panel(state)].height(Length::Fill),
    ]
    .width(Length::Fill)
    .height(Length::Fill)
    .into();

    let toast_slot: Element<'a, Message, iced::Theme, R> = match state.toast {
        Some(ref toast) => container(modals::toast_banner(mode, toast))
            .width(Length::Fill)
            .height(Length::Fill)
            // Over the page, clear of the side panel and its button.
            .padding(iced::Padding::new(20.0).right(theme::PANEL_WIDTH + 20.0))
            .align_x(Alignment::End)
            .align_y(Alignment::End)
            .into(),
        None => empty_slot(),
    };
    let add_modal_slot = add_modal.unwrap_or_else(empty_slot);
    let confirm_modal_slot = confirm_modal.unwrap_or_else(empty_slot);

    // Fixed 4-layer stack keeps base layout at index 0 and each overlay at a stable index so a
    // toast appearing or expiring never resets an open modal's widget state.
    stack([base_layout, toast_slot, add_modal_slot, confirm_modal_slot])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use crate::backend::{
        AccountCardVm, DashboardSnapshot, GaugeVm, GeminiAccountsScanOutcome,
        GeminiMcpRegistration, GeminiMcpStatusVm, GeminiScanSetupOutcome, ScanMcpSetup,
        ScanRelaySetup,
    };
    use iced::advanced::clipboard;
    use iced::advanced::layout::{self, Layout};
    use iced::advanced::widget::operation::{self, Operation};
    use iced::advanced::widget::{Id, Tree};
    use iced::advanced::Shell;
    use iced::widget::text_input;
    use iced::{mouse, Event, Point, Rectangle, Size, Theme, Vector};
    use teamproxy_core::config::PoolKind;
    use teamproxy_core::gemini_mcp::registration::Registration;
    use teamproxy_core::gemini_mcp::{
        AccountHealth, AccountMode, AccountPublicView, RelaySessionState, RelayStatus,
    };
    use teamproxy_core::updater::UpdateStage;

    const WINDOW: Size = Size::new(1180.0, 640.0);

    #[tokio::test]
    async fn a_long_gateway_error_can_scroll_to_the_submit_button_at_minimum_size() {
        use iced::advanced::renderer::Headless;
        let renderer = iced::Renderer::new(iced::Font::DEFAULT, iced::Pixels(16.0), Some("tiny-skia"))
            .await.unwrap();
        let mut st = AppState::initial();
        st.selected_pool = PoolKind::Gateway;
        let _ = st.update(Message::OpenAddAccountModal);
        let seq = st.add_modal.as_ref().unwrap().seq;
        let on_error = st.update(Message::LoginEvent(seq,
            crate::backend::LoginStreamEvent::Finished(Err("설정 파일 저장 실패 ".repeat(80)))));
        assert_eq!(on_error.units(), 1, "bring the error and retry button into view");
        let mut ui = modals::add_account_modal(&st, st.add_modal.as_ref().unwrap());
        let mut tree = Tree::new(ui.as_widget());
        let size = Size::new(920.0 / 1.25, 620.0 / 1.25);
        let node = ui.as_widget_mut().layout(&mut tree, &renderer, &layout::Limits::new(Size::ZERO, size));
        let mut probe = ScrollProbe::default();
        ui.as_widget_mut().operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
        assert!(probe.found.iter().any(|s| s.id.as_ref() == Some(&crate::state::ACCOUNT_FORM_SCROLL)
            && s.content_bounds.height > s.bounds.height && s.bounds.height > 0.0
            && s.bounds.y + s.bounds.height <= size.height));
    }

    #[tokio::test]
    async fn install_actions_and_query_errors_are_readable_at_minimum_size() {
        use iced::advanced::renderer::Headless;
        let renderer = iced::Renderer::new(iced::Font::DEFAULT, iced::Pixels(16.0), Some("tiny-skia"))
            .await.unwrap();
        let mut st = AppState::initial();
        st.nav_tab = NavTab::Install;
        st.install_error = Some("조회 거부".to_string());
        st.install.bin_dir = "한글이포함된긴폴더".repeat(10);
        let mut ui = view(&st);
        let mut tree = Tree::new(ui.as_widget());
        let size = Size::new(920.0 / 1.25, 620.0 / 1.25);
        let node = ui.as_widget_mut().layout(&mut tree, &renderer, &layout::Limits::new(Size::ZERO, size));
        let mut probe = TextProbe::default();
        ui.as_widget_mut().operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
        assert!(probe.found.iter().any(|(text, _)| text.contains("조회 거부")));
        for label in ["설치 / 갱신", "다시 확인", "자동 업데이트 켜짐", "업데이트 확인"] {
            let (_, bounds) = probe.found.iter().find(|(t, _)| t == label).unwrap();
            assert!(bounds.width > 0.0 && bounds.x + bounds.width <= size.width
                && bounds.height <= 2.0 * 16.0, "{label}: {bounds:?}");
        }
    }

    #[derive(Default)]
    struct RootUi {
        tree: Option<Tree>,
    }

    #[derive(Debug, Clone)]
    struct ScrollInfo {
        id: Option<Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
    }

    #[derive(Default)]
    struct ScrollProbe {
        found: Vec<ScrollInfo>,
    }

    impl Operation for ScrollProbe {
        fn container(&mut self, _id: Option<&Id>, _bounds: Rectangle) {}

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn scrollable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            content_bounds: Rectangle,
            translation: Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            self.found.push(ScrollInfo {
                id: id.cloned(),
                bounds,
                content_bounds,
                translation,
            });
        }
    }

    impl RootUi {
        fn prepare_sized<M>(
            &mut self,
            root: &mut Element<'_, M, Theme, ()>,
            size: Size,
        ) -> (&mut Tree, layout::Node) {
            let tree = self.tree.get_or_insert_with(|| Tree::new(root.as_widget()));
            tree.diff(root.as_widget());
            let node = root
                .as_widget_mut()
                .layout(tree, &(), &layout::Limits::new(Size::ZERO, size));
            (tree, node)
        }

        fn prepare<M>(&mut self, root: &mut Element<'_, M, Theme, ()>) -> (&mut Tree, layout::Node) {
            self.prepare_sized(root, WINDOW)
        }

        fn probe_scrollables_sized<M>(
            &mut self,
            mut root: Element<'_, M, Theme, ()>,
            size: Size,
        ) -> Vec<ScrollInfo> {
            let (tree, node) = self.prepare_sized(&mut root, size);
            let mut probe = ScrollProbe::default();
            root.as_widget_mut()
                .operate(tree, Layout::new(&node), &(), &mut probe);
            probe.found
        }

        fn probe_scrollables<M>(&mut self, root: Element<'_, M, Theme, ()>) -> Vec<ScrollInfo> {
            self.probe_scrollables_sized(root, WINDOW)
        }

        fn send_event_sized<M>(
            &mut self,
            mut root: Element<'_, M, Theme, ()>,
            size: Size,
            event: Event,
            at: Point,
        ) -> Vec<M> {
            let (tree, node) = self.prepare_sized(&mut root, size);
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            root.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &(),
                &mut clipboard::Null,
                &mut shell,
                &Rectangle::with_size(size),
            );
            messages
        }

        fn wheel_scroll_sized<M>(
            &mut self,
            root: Element<'_, M, Theme, ()>,
            size: Size,
            at: Point,
            delta_y: f32,
        ) {
            let event = Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: 0.0, y: delta_y },
            });
            let _ = self.send_event_sized(root, size, event, at);
        }

        fn wheel_scroll<M>(
            &mut self,
            root: Element<'_, M, Theme, ()>,
            at: Point,
            delta_y: f32,
        ) {
            self.wheel_scroll_sized(root, WINDOW, at, delta_y);
        }

        fn operate<M, T>(
            &mut self,
            mut root: Element<'_, M, Theme, ()>,
            operation: &mut dyn Operation<T>,
        ) {
            let (tree, node) = self.prepare(&mut root);
            let mut boxed = operation::black_box(operation);
            root.as_widget_mut()
                .operate(tree, Layout::new(&node), &(), &mut boxed);
        }
    }

    fn sample_dashboard_account(n: usize, usable: bool) -> AccountCardVm {
        AccountCardVm {
            n,
            id: format!("acc_{n}"),
            name: format!("계정 {n}"),
            plan: "Pro".to_string(),
            email_masked: format!("u{n}…@example.com"),
            status_code: if usable { "ready" } else { "limit" }.to_string(),
            status_label: if usable { "대기" } else { "한도 도달" }.to_string(),
            order: Some(n),
            priority: None,
            enabled: true,
            usable,
            is_active: n == 1,
            is_manual: false,
            active_requests: 0,
            error_message: None,
            needs_reauth: false,
            quota_stale: false,
            subscription_end: None,
            gauges: vec![GaugeVm {
                label: "5시간".to_string(),
                percent: Some(35.0),
                reset_text: "2시간 뒤 초기화".to_string(),
                note: None,
            }],
            weekly_reset_ms: None,
            session_reset_ms: None,
            reset_credits: None,
            gateway_preset: None,
            base_url: None,
            default_model: None,
            can_reauth: true,
            usage: None,
        }
    }

    fn agy_state() -> AppState {
        let mut st = AppState::initial();
        st.selected_pool = PoolKind::Agy;
        st.nav_tab = NavTab::Dashboard;
        st.detail.pool = PoolKind::Agy;
        st.detail.running = true;
        st.detail.usable = 6;
        st.detail.total = 8;
        st.detail.accounts = (1..=6)
            .map(|n| sample_dashboard_account(n, true))
            .chain((7..=8).map(|n| sample_dashboard_account(n, false)))
            .collect();
        let seq = st.gemini_mcp.begin_read().unwrap();
        st.gemini_mcp.apply_status(
            seq,
            GeminiMcpStatusVm {
                registration: Ok(Some(Registration::Missing)),
                ego_installed: true,
                accounts: Ok(Vec::new()),
                relay: RelayStatus {
                    plugin_name: teamproxy_core::gemini_mcp::relay::PLUGIN_NAME.to_string(),
                    agy_available: true,
                    staged: false,
                    installed: false,
                    enabled: false,
                    detail: String::new(),
                    model_commands: Vec::new(),
                    status_error: None,
                },
                relay_default: RelaySessionState::default(),
            },
        );
        st
    }

    fn sample_accounts() -> Vec<AccountPublicView> {
        vec![
            AccountPublicView {
                n: 1,
                profile_id: "Profile 1".to_string(),
                profile_name: "메인".to_string(),
                masked_email: "al…@example.com".to_string(),
                mode: AccountMode::Agent,
                enabled: true,
                priority: 1,
                status: AccountHealth::Ready,
                status_reason: String::new(),
                model_count: 4,
                models: Vec::new(),
                last_checked_ms: 1_700_000_000_000,
                usage: None,
                auto_select_note: None,
            },
            AccountPublicView {
                n: 2,
                profile_id: "Profile 2".to_string(),
                profile_name: "보조".to_string(),
                masked_email: "be…@example.com".to_string(),
                mode: AccountMode::Chat,
                enabled: true,
                priority: 2,
                status: AccountHealth::Ready,
                status_reason: String::new(),
                model_count: 2,
                models: Vec::new(),
                last_checked_ms: 1_700_000_000_000,
                usage: None,
                auto_select_note: None,
            },
        ]
    }

    fn agy_root<'a>(
        st: &'a AppState,
        add_modal: Option<Element<'a, Message, Theme, ()>>,
    ) -> Element<'a, Message, Theme, ()> {
        // Real production dashboard (pool list, account cards, cumulative card, Gemini 웹 MCP
        // card, paths) inside the real root shell under iced's `()` null renderer.
        compose_root(
            st,
            install::update_banner(st),
            dashboard::view_with_renderer(st),
            add_modal,
            None,
        )
    }

    fn find_main_scroll(scrolls: &[ScrollInfo]) -> &ScrollInfo {
        scrolls
            .iter()
            .find(|s| s.id.as_ref() == Some(&MAIN_SCROLL_ID))
            .unwrap_or_else(|| {
                panic!(
                    "expected main scrollable with fixed Id {MAIN_SCROLL_ID:?}, found: {scrolls:?}"
                )
            })
    }

    /// Window head and the line under it.
    const HEAD: f32 = theme::APPBAR_HEIGHT + 1.0;

    /// Whether something laid out at `b` is in the side panel rather than on the page.
    fn beside(main: Rectangle, b: &Rectangle) -> bool {
        b.x >= main.x + main.width
    }

    #[test]
    fn main_scroll_has_fixed_id_and_survives_update_banner_toggle() {
        let mut st = agy_state();
        let mut ui = RootUi::default();

        let initial = ui.probe_scrollables(agy_root(&st, None));
        let main = find_main_scroll(&initial);
        assert!(
            (main.bounds.y - HEAD).abs() <= 0.5
                && (main.bounds.height + HEAD - WINDOW.height).abs() <= 0.5,
            "empty banner slot must take 0px height, got bounds={:?}",
            main.bounds
        );
        assert!(
            main.content_bounds.height > main.bounds.height,
            "content must overflow viewport to test scrolling"
        );
        let scroll_pt = Point::new(main.bounds.x + 120.0, main.bounds.y + 120.0);

        ui.wheel_scroll(agy_root(&st, None), scroll_pt, -420.0);
        let after_scroll = ui.probe_scrollables(agy_root(&st, None));
        let y_before = find_main_scroll(&after_scroll).translation.y;
        assert!(
            (y_before - 420.0).abs() <= 1.0,
            "expected scrolled offset ~420, got {y_before}"
        );

        // Update banner appears (None -> Some) while the user is scrolled down.
        st.self_update.stage = UpdateStage::Ready {
            version: "2.0.36".to_string(),
        };
        let with_banner = ui.probe_scrollables(agy_root(&st, None));
        let main_with_banner = find_main_scroll(&with_banner);
        assert!(
            main_with_banner.bounds.y > HEAD,
            "visible update banner must sit above the main scrollable"
        );
        let y_with_banner = main_with_banner.translation.y;
        assert!(
            (y_with_banner - y_before).abs() <= 1.0,
            "main scroll jumped when update banner appeared: before={y_before}, after={y_with_banner}"
        );

        // Deferring the update hides the banner (Some -> None); scroll must still hold.
        let _ = st.update(Message::DeferUpdate);
        let without_banner = ui.probe_scrollables(agy_root(&st, None));
        let main_after_hide = find_main_scroll(&without_banner);
        assert!(
            (main_after_hide.bounds.y - HEAD).abs() <= 0.5,
            "hidden banner slot must collapse back to 0px"
        );
        let y_after_hide = main_after_hide.translation.y;
        assert!(
            (y_after_hide - y_before).abs() <= 1.0,
            "main scroll jumped when update banner disappeared: before={y_before}, after={y_after_hide}"
        );
    }

    #[test]
    fn main_scroll_survives_gemini_card_actions_and_periodic_refresh() {
        let mut st = agy_state();
        let mut ui = RootUi::default();

        let initial = ui.probe_scrollables(agy_root(&st, None));
        let main = find_main_scroll(&initial);
        let scroll_pt = Point::new(main.bounds.x + 120.0, main.bounds.y + 120.0);
        ui.wheel_scroll(agy_root(&st, None), scroll_pt, -450.0);
        let y_target = find_main_scroll(&ui.probe_scrollables(agy_root(&st, None)))
            .translation
            .y;
        assert!((y_target - 450.0).abs() <= 1.0);

        let assert_kept = |ui: &mut RootUi, st: &AppState, step: &str| {
            let scrolls = ui.probe_scrollables(agy_root(st, None));
            let y = find_main_scroll(&scrolls).translation.y;
            assert!(
                (y - y_target).abs() <= 1.0,
                "main scroll jumped at `{step}`: expected {y_target}, got {y}"
            );
        };

        // 1. Scan start ("EGO에서 계정 찾기" -> Scanning line added, buttons disabled).
        assert!(st.gemini_mcp.begin_scan());
        assert_kept(&mut ui, &st, "scan start");

        // 2. Periodic 2s refresh tick + snapshot arrival while scan is running.
        let _ = st.update(Message::TickRefresh);
        assert_kept(&mut ui, &st, "tick refresh during scan");
        st.apply_snapshot(
            st.selected_seq + 1,
            DashboardSnapshot {
                overviews: st.overviews.clone(),
                detail: st.detail.clone(),
                shared_byok: st.shared_byok.clone(),
            },
        );
        assert_kept(&mut ui, &st, "snapshot loaded during scan");

        // 3. Scan finished (accounts populated, registration + relay installed, toast shown).
        let registered: GeminiMcpRegistration = Ok(Some(Registration::Registered {
            current: true,
            disabled: false,
        }));
        let installed_relay = RelayStatus {
            plugin_name: teamproxy_core::gemini_mcp::relay::PLUGIN_NAME.to_string(),
            agy_available: true,
            staged: true,
            installed: true,
            enabled: true,
            detail: String::new(),
            model_commands: vec!["/gemini-web-auto".to_string(), "/gemini-web-neon".to_string()],
            status_error: None,
        };
        let _ = st.update(Message::GeminiAccountsScanFinished(
            GeminiAccountsScanOutcome::Done {
                accounts: sample_accounts(),
                ready: 2,
                needs_login: 0,
                failed: 0,
                registration: Some(registered.clone()),
                relay: Some(Box::new(installed_relay.clone())),
                setup: Some(GeminiScanSetupOutcome {
                    mcp: ScanMcpSetup::Registered,
                    relay: Some(ScanRelaySetup::Installed { model_commands: 2 }),
                }),
            },
        ));
        assert!(st.toast.is_some());
        assert_kept(&mut ui, &st, "scan finished with toast");

        // 4. Toast auto-expires on a later periodic snapshot.
        if let Some(ref mut t) = st.toast {
            t.created_at_ms = 0;
        }
        st.apply_snapshot(
            st.selected_seq + 2,
            DashboardSnapshot {
                overviews: st.overviews.clone(),
                detail: st.detail.clone(),
                shared_byok: st.shared_byok.clone(),
            },
        );
        assert!(st.toast.is_none());
        assert_kept(&mut ui, &st, "toast expired on periodic refresh");

        // 5. MCP unregister -> register.
        let seq = st
            .gemini_mcp
            .begin_action(crate::state::GeminiRegAction::Unregister)
            .unwrap();
        assert_kept(&mut ui, &st, "mcp unregister start");
        let _ = st.update(Message::GeminiMcpActionFinished(
            seq,
            Ok(Some(Registration::Missing)),
        ));
        assert_kept(&mut ui, &st, "mcp unregister finished");
        let seq = st
            .gemini_mcp
            .begin_action(crate::state::GeminiRegAction::Register)
            .unwrap();
        assert_kept(&mut ui, &st, "mcp register start");
        let _ = st.update(Message::GeminiMcpActionFinished(seq, registered));
        assert_kept(&mut ui, &st, "mcp register finished");

        // 6. Relay uninstall -> install.
        assert!(st
            .gemini_mcp
            .begin_relay_action(crate::state::GeminiRelayAction::Uninstall));
        assert_kept(&mut ui, &st, "relay uninstall start");
        let _ = st.update(Message::GeminiRelayActionFinished(Ok(RelayStatus {
            installed: false,
            enabled: false,
            staged: false,
            model_commands: Vec::new(),
            ..installed_relay.clone()
        })));
        assert_kept(&mut ui, &st, "relay uninstall finished");
        assert!(st
            .gemini_mcp
            .begin_relay_action(crate::state::GeminiRelayAction::Install));
        assert_kept(&mut ui, &st, "relay install start");
        let _ = st.update(Message::GeminiRelayActionFinished(Ok(installed_relay)));
        assert_kept(&mut ui, &st, "relay install finished");

        // 7. Always-relay default toggle on -> off.
        assert!(st.gemini_mcp.begin_relay_default_edit());
        assert_kept(&mut ui, &st, "always-relay toggle start");
        let _ = st.update(Message::GeminiRelayDefaultFinished(Ok(RelaySessionState {
            enabled: true,
            ..Default::default()
        })));
        assert_kept(&mut ui, &st, "always-relay toggle on finished");
        assert!(st.gemini_mcp.begin_relay_default_edit());
        let _ = st.update(Message::GeminiRelayDefaultFinished(Ok(RelaySessionState {
            enabled: false,
            ..Default::default()
        })));
        assert_kept(&mut ui, &st, "always-relay toggle off finished");

        // 8. Sidebar busy_action badge and update banner toggle on/off while scrolled down.
        st.busy_action = Some("작업 처리 중...".to_string());
        assert_kept(&mut ui, &st, "busy_action shown");
        st.self_update.stage = UpdateStage::Ready {
            version: "2.0.36".to_string(),
        };
        assert_kept(&mut ui, &st, "update banner shown while busy");
        let _ = st.update(Message::DeferUpdate);
        st.busy_action = None;
        assert_kept(&mut ui, &st, "busy_action and banner cleared");
    }

    #[test]
    fn sidebar_scroll_has_fixed_id_and_survives_busy_action_and_refresh() {
        let mut st = agy_state();
        let mut ui = RootUi::default();
        // Compact window height so the panel's scrollable (between the window head and the panel's
        // fixed foot) overflows even under the `()` null text renderer, which measures text
        // height as 0, leaving only padding/spacing/rules.
        let compact = Size::new(960.0, 330.0);

        let initial = ui.probe_scrollables_sized(agy_root(&st, None), compact);
        let sidebar = initial
            .iter()
            .find(|s| s.id.as_ref() == Some(&sidebar::SIDEBAR_SCROLL_ID))
            .expect("sidebar scrollable must have fixed SIDEBAR_SCROLL_ID");
        assert!(
            sidebar.content_bounds.height > sidebar.bounds.height,
            "sidebar content must overflow compact viewport"
        );
        let pt = Point::new(sidebar.bounds.x + 40.0, sidebar.bounds.y + 10.0);
        ui.wheel_scroll_sized(agy_root(&st, None), compact, pt, -100.0);

        let read_sidebar_y = |ui: &mut RootUi, st: &AppState| -> f32 {
            ui.probe_scrollables_sized(agy_root(st, None), compact)
                .into_iter()
                .find(|s| s.id.as_ref() == Some(&sidebar::SIDEBAR_SCROLL_ID))
                .expect("sidebar scrollable missing")
                .translation
                .y
        };
        let y_before = read_sidebar_y(&mut ui, &st);
        assert!(y_before >= 40.0, "sidebar should have scrolled, got {y_before}");

        st.busy_action = Some("서버 재시작 중...".to_string());
        st.push_toast("완료", false);
        st.self_update.stage = UpdateStage::Ready {
            version: "2.0.36".to_string(),
        };
        assert!((read_sidebar_y(&mut ui, &st) - y_before).abs() <= 1.0);

        st.busy_action = None;
        st.toast = None;
        let _ = st.update(Message::DeferUpdate);
        assert!((read_sidebar_y(&mut ui, &st) - y_before).abs() <= 1.0);
    }

    #[test]
    fn empty_overlay_slots_do_not_intercept_base_clicks() {
        let st = agy_state();
        let mut ui = RootUi::default();
        let make_root = || {
            compose_root(
                &st,
                None,
                btn_content_tree(&st),
                None,
                None,
            )
        };
        // The 180x40 button sits at the page's top left corner, inside its padding.
        let [top, left] = PAGE_PADDING.map(f32::from);
        let click_at = Point::new(left + 90.0, HEAD + top + 20.0);
        let pressed = ui.send_event_sized(
            make_root(),
            WINDOW,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            click_at,
        );
        assert!(pressed.is_empty());
        let released = ui.send_event_sized(
            make_root(),
            WINDOW,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            click_at,
        );
        assert!(
            matches!(released.as_slice(), [Message::GeminiAccountsScan]),
            "empty overlay slots must let clicks reach base layout, got {released:?}"
        );
    }

    fn btn_content_tree<'a>(st: &'a AppState) -> Element<'a, Message, Theme, ()> {
        let _ = st;
        iced::widget::button("테스트 버튼")
            .width(Length::Fixed(180.0))
            .height(Length::Fixed(40.0))
            .on_press(Message::GeminiAccountsScan)
            .into()
    }

    #[test]
    fn toast_appearance_and_expiry_preserve_modal_widget_state() {
        let mut st = agy_state();
        let mut ui = RootUi::default();
        let input_id = Id::new("modal-test-input");

        let make_modal = || -> Option<Element<'_, Message, Theme, ()>> {
            Some(
                container(
                    text_input("placeholder", "hello")
                        .id(input_id.clone())
                        .on_input(Message::AddModalNameChanged),
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            )
        };

        // Focus the text input inside the open modal (no toast yet).
        let mut focus_op = operation::focusable::focus::<()>(input_id.clone());
        ui.operate(agy_root(&st, make_modal()), &mut focus_op);

        let is_focused = |ui: &mut RootUi, st: &AppState| -> bool {
            let mut probe = operation::focusable::is_focused(input_id.clone());
            ui.operate(agy_root(st, make_modal()), &mut probe);
            match probe.finish() {
                operation::Outcome::Some(v) => v,
                _ => false,
            }
        };
        assert!(is_focused(&mut ui, &st), "modal input should start focused");

        // A toast appears behind the modal -> modal index must not shift.
        st.push_toast("저장 완료", false);
        assert!(
            is_focused(&mut ui, &st),
            "modal input lost focus when toast appeared"
        );

        // Toast disappears -> modal index must still not shift.
        st.toast = None;
        assert!(
            is_focused(&mut ui, &st),
            "modal input lost focus when toast disappeared"
        );

        // Reverse order: toast is already visible before the modal opens, then toast expires while
        // the modal stays open -> modal keeps focus.
        st.push_toast("미리 떠 있는 토스트", false);
        let _ = ui.probe_scrollables(agy_root(&st, None));
        let mut refocus = operation::focusable::focus::<()>(input_id.clone());
        ui.operate(agy_root(&st, make_modal()), &mut refocus);
        assert!(is_focused(&mut ui, &st), "modal input should focus over existing toast");
        st.toast = None;
        assert!(
            is_focused(&mut ui, &st),
            "modal input lost focus when pre-existing toast disappeared"
        );
    }

    /// Every text widget the root lays out, with its bounds.
    #[derive(Default)]
    struct TextProbe {
        found: Vec<(String, Rectangle)>,
    }

    impl Operation for TextProbe {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
            self.found.push((text.to_string(), bounds));
        }
    }

    fn texts(ui: &mut RootUi, st: &AppState) -> Vec<(String, Rectangle)> {
        let mut probe = TextProbe::default();
        ui.operate(agy_root(st, None), &mut probe);
        probe.found
    }

    /// What one `RedrawRequested` frame asks of the window for the whole root.
    fn frame_request(ui: &mut RootUi, st: &AppState, now: std::time::Instant) -> iced::window::RedrawRequest {
        let mut root = agy_root(st, None);
        let (tree, node) = ui.prepare(&mut root);
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        root.as_widget_mut().update(
            tree,
            &Event::Window(iced::window::Event::RedrawRequested(now)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &(),
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(WINDOW),
        );
        shell.redraw_request()
    }

    /// Pressing a button that waits (here 「서버 시작」 through the real `update`) shows a spinning
    /// strip naming the job right away, pinned above the main scroll area (so it is in view however
    /// far the page is scrolled); it keeps itself animating, and goes away on success and on
    /// failure alike.
    #[test]
    fn busy_strip_shows_the_running_action_above_the_page_and_clears_when_it_ends() {
        let mut st = agy_state();
        st.detail.running = false;
        let mut ui = RootUi::default();
        let label = "서버 시작 중...";
        assert!(texts(&mut ui, &st).iter().all(|(t, _)| t != label));

        for outcome in [Ok("서버를 시작했습니다".to_string()), Err("시작 실패".to_string())] {
            let _ = st.update(Message::StartServer);
            let shown: Vec<Rectangle> = texts(&mut ui, &st)
                .into_iter()
                .filter(|(t, _)| t == label)
                .map(|(_, b)| b)
                .collect();
            let main = find_main_scroll(&ui.probe_scrollables(agy_root(&st, None))).bounds;
            let [strip] = shown[..] else { panic!("one strip, got {shown:?}") };
            assert!(
                strip.y < main.y && !beside(main, &strip),
                "strip must sit above (outside) the main scroll area: strip {strip:?}, main {main:?}"
            );
            let t0 = std::time::Instant::now();
            match frame_request(&mut ui, &st, t0) {
                iced::window::RedrawRequest::At(at) => assert!(at <= t0 + busy::STEP),
                other => panic!("the spinner must keep asking for frames, got {other:?}"),
            }

            let _ = st.update(Message::ActionFinished(outcome));
            assert!(st.busy_action.is_none());
            assert!(
                texts(&mut ui, &st).iter().all(|(t, _)| t != label),
                "strip must disappear once the action ends"
            );
        }
    }

    /// The side panel's update line spins only while a check the user started runs; the scheduled
    /// background check changes the line without animating anything, and an idle window asks
    /// for no frames at all.
    #[test]
    fn update_line_spins_only_for_a_user_started_check() {
        let mut st = agy_state();
        let mut ui = RootUi::default();
        let t0 = std::time::Instant::now();
        assert_eq!(frame_request(&mut ui, &st, t0), iced::window::RedrawRequest::Wait);

        st.self_update.stage = UpdateStage::Checking;
        st.self_update.check_is_auto = true;
        assert_eq!(frame_request(&mut ui, &st, t0), iced::window::RedrawRequest::Wait);

        st.self_update.check_is_auto = false;
        assert!(matches!(
            frame_request(&mut ui, &st, t0),
            iced::window::RedrawRequest::At(at) if at <= t0 + busy::STEP
        ));
        assert!(texts(&mut ui, &st).iter().any(|(t, _)| t == "확인 중..."));

        st.self_update.stage = UpdateStage::UpToDate { latest: "2.0.35".to_string() };
        assert_eq!(frame_request(&mut ui, &st, t0), iced::window::RedrawRequest::Wait);
    }

    /// The panel's foot does not scroll: a long update failure is cut there (the install tab has
    /// it whole) instead of pushing the chosen pool's server state out of view.
    #[test]
    fn a_long_update_failure_is_cut_in_the_side_panel() {
        let mut st = agy_state();
        let mut ui = RootUi::default();
        st.self_update.stage = UpdateStage::Failed {
            version: None,
            kind: teamproxy_core::updater::UpdateFailureKind::Other,
            message: "긴 실패 까닭 ".repeat(40),
        };
        let shown = texts(&mut ui, &st);
        let (line, _) = shown.iter().find(|(t, _)| t.starts_with("실패: ")).expect("update line");
        assert!(line.chars().count() <= 40 && line.ends_with('…'), "{line}");
    }

    /// A pool on another computer that does not answer is not called stopped in its row either.
    #[test]
    fn an_unreachable_remote_pool_row_says_so() {
        let mut st = agy_state();
        let ov = st.overviews.iter_mut().find(|o| o.pool == PoolKind::Agy).unwrap();
        ov.usage.source = crate::backend::UsageSource::RemoteOffline;
        let stopped = format!("중지됨 · 포트 {}", ov.port);
        let shown = texts(&mut RootUi::default(), &st);
        assert!(shown.iter().any(|(t, _)| t == "원격 연결 끊김"));
        assert!(shown.iter().all(|(t, _)| *t != stopped));
    }

    /// A confirmed action keeps showing after its confirm dialog closes.
    #[test]
    fn busy_strip_stays_after_the_confirm_dialog_closes() {
        let mut st = agy_state();
        let mut ui = RootUi::default();
        let _ = st.update(Message::RequestRemoveAccount(2, "계정 2".to_string()));
        assert!(st.confirm_modal.is_some());
        let _ = st.update(Message::ConfirmModalProceed);
        assert!(st.confirm_modal.is_none(), "the dialog closes on proceed");
        let label = "계정 \"계정 2\" 제거 중...";
        assert_eq!(st.busy_action.as_deref(), Some(label));
        let main = find_main_scroll(&ui.probe_scrollables(agy_root(&st, None))).bounds;
        assert!(texts(&mut ui, &st)
            .iter()
            .any(|(t, b)| t == label && b.x >= main.x && b.y < main.y));
        let _ = st.update(Message::ActionFinished(Ok("제거했습니다".to_string())));
        assert!(texts(&mut ui, &st).iter().all(|(t, _)| t != label));
    }

    /// A pool whose config file cannot be read says so on every tab; it is neither "중지됨" nor an
    /// empty pool waiting for its first account.
    #[test]
    fn an_unreadable_config_is_shown_instead_of_an_empty_stopped_pool() {
        let mut st = agy_state();
        let why = "설정 파일을 읽지 못했습니다(/x/teamagy.json): line 3";
        st.detail.running = false;
        st.detail.accounts.clear();
        st.detail.config_error = Some(why.to_string());
        let ov = st.overviews.iter_mut().find(|o| o.pool == PoolKind::Agy).unwrap();
        (ov.running, ov.total, ov.usable) = (false, 0, 0);
        ov.config_error = Some(why.to_string());
        ov.usage.source = crate::backend::UsageSource::ConfigUnreadable;
        let port = ov.port;

        let mut ui = RootUi::default();
        for tab in [NavTab::Dashboard, NavTab::Usage, NavTab::Byok, NavTab::Remote] {
            st.nav_tab = tab;
            assert!(texts(&mut ui, &st).iter().any(|(t, _)| t.contains(why)), "{tab:?}");
        }
        st.nav_tab = NavTab::Dashboard;
        let main = find_main_scroll(&ui.probe_scrollables(agy_root(&st, None))).bounds;
        let shown = texts(&mut ui, &st);
        for (place, side) in [("pool row", false), ("side panel", true)] {
            assert!(shown.iter().any(|(t, b)| t == "설정 파일 오류" && beside(main, b) == side), "{place}");
        }
        for wrong in [format!("중지됨 · 포트 {port}"), "첫 계정을 연결하세요".to_string()] {
            assert!(shown.iter().all(|(t, _)| *t != wrong), "{wrong}");
        }
        assert!(shown.iter().all(|(t, _)| t != "중지됨"), "side panel");
        // Its accounts are unknown, not zero, and starting the server would not pick one.
        (st.detail.usable, st.detail.total) = (0, 0);
        for (remote, state, hint) in [
            (false, "설정 파일 오류", "설정 파일을 고치면 저절로 다시 읽습니다"),
            (true, "원격 연결 끊김", "원격 서버가 답하면 다시 보입니다"),
        ] {
            if remote {
                st.detail.config_error = None;
                st.detail.remote.client_url = Some("https://host.example".to_string());
                let ov = st.overviews.iter_mut().find(|o| o.pool == PoolKind::Agy).unwrap();
                ov.config_error = None;
                ov.usage.source = crate::backend::UsageSource::RemoteOffline;
            }
            let shown = texts(&mut ui, &st);
            let panel = |want: &str| shown.iter().any(|(t, b)| t == want && beside(main, b));
            for want in [state, hint, "알 수 없음"] {
                assert!(panel(want), "{want}");
            }
            for wrong in ["중지됨", "0 / 0개", "아직 없음", "서버를 시작하면 계정을 자동으로 고릅니다"] {
                assert!(!panel(wrong), "{state}: {wrong}");
            }
            assert_eq!(usage::pool_row_state(&st.overviews[2]), usage::PoolRowState::Unknown);
        }
    }

    /// The accounts a pool's file names are known before its server is asked; which of them is in
    /// use is not.
    #[test]
    fn a_pool_not_asked_yet_shows_its_saved_accounts_but_none_in_use() {
        let mut st = agy_state();
        st.detail.running = false;
        let mut ui = RootUi::default();
        let main = find_main_scroll(&ui.probe_scrollables(agy_root(&st, None))).bounds;
        let shown = texts(&mut ui, &st);
        let panel = |want: &str| shown.iter().any(|(t, b)| t == want && beside(main, b));
        assert!(panel("확인 중") && panel("6 / 8개") && panel("—"));
        assert!(!panel("아직 없음"));
    }

    /// A server still running over a config that no longer reads has accounts nobody can see, not
    /// none: the pool list and the side panel say the same.
    #[test]
    fn a_running_pool_with_an_unreadable_config_has_unknown_accounts_on_both_sides() {
        let mut st = agy_state();
        let why = Some("설정 파일을 읽지 못했습니다(/x/teamagy.json): line 3".to_string());
        st.detail.accounts.clear();
        (st.detail.usable, st.detail.total) = (0, 0);
        st.detail.config_error = why.clone();
        let ov = st.overviews.iter_mut().find(|o| o.pool == PoolKind::Agy).unwrap();
        (ov.running, ov.usable, ov.total, ov.config_error) = (true, 0, 0, why);
        ov.usage.source = crate::backend::UsageSource::ConfigUnreadable;

        let mut ui = RootUi::default();
        let main = find_main_scroll(&ui.probe_scrollables(agy_root(&st, None))).bounds;
        let shown = texts(&mut ui, &st);
        let on = |side: bool, want: &str| shown.iter().any(|(t, b)| t == want && beside(main, b) == side);
        assert!(on(false, "실행 중") && on(true, "실행 중"));
        assert!(on(false, "계정 수를 알 수 없음") && on(true, "알 수 없음"));
        assert!(!on(true, "0 / 0개") && !on(true, "아직 없음"));
    }

    /// Right after the start nothing was asked yet: no part of the window calls a pool stopped or
    /// empty, whichever pool is chosen; the first answer then does.
    #[test]
    fn a_pool_not_asked_yet_is_being_checked_everywhere() {
        let mut st = AppState::initial();
        let mut ui = RootUi::default();
        let main = find_main_scroll(&ui.probe_scrollables(agy_root(&st, None))).bounds;
        let claims = [
            "중지됨",
            "0 / 0개",
            "아직 없음",
            "서버를 시작하면 계정을 자동으로 고릅니다",
            "첫 계정을 연결하세요",
        ];
        for pool in [PoolKind::Anthropic, PoolKind::Codex] {
            let _ = st.update(Message::SelectPool(pool));
            let shown = texts(&mut ui, &st);
            let checking = shown.iter().filter(|(t, b)| t == "확인 중" && beside(main, b)).count();
            assert_eq!(checking, 2, "{pool:?}: server state and account count");
            for claim in claims {
                assert!(shown.iter().all(|(t, _)| t != claim), "{pool:?}: {claim}");
            }
        }

        let ov = st.overviews.iter_mut().find(|o| o.pool == PoolKind::Codex).unwrap();
        ov.usage.source = crate::backend::UsageSource::NoSaved;
        let shown = texts(&mut ui, &st);
        for claim in claims {
            assert!(shown.iter().any(|(t, _)| t == claim), "{claim}");
        }
    }

    #[test]
    fn pending_upgrade_notice_shows_on_a_running_pool_row_and_the_side_panel_only() {
        let mut st = agy_state();
        let mut ui = RootUi::default();
        let expected = "새 판 v2.0.41 대기 · 재시작 필요";

        // Initially `pending_upgrade` is None: neither the pool row nor the side panel shows it.
        assert!(texts(&mut ui, &st).iter().all(|(t, _)| !t.contains("재시작 필요")));

        // Running pool with pendingUpgrade: shown on both.
        if let Some(ov) = st.overviews.iter_mut().find(|o| o.pool == PoolKind::Agy) {
            ov.running = true;
            ov.pending_upgrade = Some("2.0.41".to_string());
        }
        st.detail.running = true;
        st.detail.pending_upgrade = Some("2.0.41".to_string());

        let main = find_main_scroll(&ui.probe_scrollables(agy_root(&st, None))).bounds;
        let found: Vec<(String, Rectangle)> = texts(&mut ui, &st)
            .into_iter()
            .filter(|(t, _)| t.contains("2.0.41") && t.contains("대기") && t.contains("재시작 필요"))
            .collect();
        for (place, side) in [("pool row", false), ("side panel", true)] {
            assert!(
                found.iter().any(|(t, b)| t == expected && beside(main, b) == side),
                "{place} must show '{expected}': {found:?}"
            );
        }

        // Stopped pool must never show the notice even if a stale string were present.
        if let Some(ov) = st.overviews.iter_mut().find(|o| o.pool == PoolKind::Agy) {
            ov.running = false;
        }
        st.detail.running = false;
        assert!(
            texts(&mut ui, &st).iter().all(|(t, _)| !t.contains("재시작 필요")),
            "stopped pool must not display pending upgrade notice"
        );

        // Running again with `pending_upgrade = None`: notice disappears.
        if let Some(ov) = st.overviews.iter_mut().find(|o| o.pool == PoolKind::Agy) {
            ov.running = true;
            ov.pending_upgrade = None;
        }
        st.detail.running = true;
        st.detail.pending_upgrade = None;
        assert!(
            texts(&mut ui, &st).iter().all(|(t, _)| !t.contains("재시작 필요")),
            "running pool without pending upgrade must not display notice"
        );
    }
}
