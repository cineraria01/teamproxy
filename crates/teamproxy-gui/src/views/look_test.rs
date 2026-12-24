//! What the screens really draw: a renderer that records every quad and text on its way to the
//! software renderer, so the design rules (token sizes only, AA contrast on the surface actually
//! under the text, one filled button per screen) are checked on the drawn page, not on the source.
//! `TEAMPROXY_GUI_SHOTS=<dir>` also writes each screen as PNGs: 1280×800 dark and light, and the
//! smallest window.

use super::*;
use crate::backend::{AccountCardVm, GaugeVm, UsageOrigin, UsageSource, UsageVm};
use crate::state::{AddAccountModalState, ConfirmAction};
use iced::advanced::renderer::{self, Headless, Quad};
use iced::advanced::text::{self as core_text, Paragraph as _};
use iced::advanced::widget::Tree;
use iced::advanced::{clipboard, image, layout, Layout, Renderer as _, Shell};
use iced::{
    mouse, window, Background, Color, Event, Font, Pixels, Point, Rectangle, Size, Theme,
    Transformation,
};
use teamproxy_core::config::PoolKind;

type Inner = iced::Renderer;
type Root<'a> = Element<'a, Message, Theme, Recorder>;

const SHOT: Size = Size::new(1280.0, 800.0);
/// Tall enough that nothing on a page is scrolled out of what is checked.
const WHOLE_PAGE: Size = Size::new(1280.0, 6000.0);

pub(super) struct Recorder {
    inner: Inner,
    fills: Vec<(Rectangle, Color)>,
    texts: Vec<DrawnText>,
}

struct DrawnText {
    size: f32,
    color: Color,
    under: Color,
    at: Point,
}

fn over(top: Color, below: Color) -> Color {
    let mix = |t: f32, b: f32| t * top.a + b * (1.0 - top.a);
    Color::from_rgb(mix(top.r, below.r), mix(top.g, below.g), mix(top.b, below.b))
}

impl Recorder {
    fn new() -> Self {
        let family = teamproxy_platform::find_system_cjk_font().map(|f| f.family);
        theme::init_fonts(family);
        let font = family.map(Font::with_name).unwrap_or(Font::DEFAULT);
        let inner = Inner::new(font, Pixels(theme::BODY as f32), Some("tiny-skia"));
        Self {
            inner: futures_util::FutureExt::now_or_never(inner).flatten().expect("software renderer"),
            fills: Vec::new(),
            texts: Vec::new(),
        }
    }

    fn text_at(&mut self, size: Pixels, color: Color, at: Point) {
        let under = self
            .fills
            .iter()
            .filter(|(b, _)| b.contains(at))
            .fold(Color::BLACK, |below, (_, c)| over(*c, below));
        self.texts.push(DrawnText { size: size.0, color, under, at });
    }

    /// Draws the page as a window's first frame does. The returned tree owns the text the
    /// software renderer paints: keep it until the picture is taken.
    #[must_use]
    fn draw(&mut self, mut root: Root<'_>, size: Size, mode: AppThemeMode) -> Tree {
        let page = Rectangle::with_size(size);
        self.inner.reset(page);
        self.fills.clear();
        self.texts.clear();
        let mut tree = Tree::new(root.as_widget());
        let node = root.as_widget_mut().layout(&mut tree, self, &layout::Limits::new(Size::ZERO, size));
        // Buttons and fields learn whether they are enabled from the frame event.
        root.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(std::time::Instant::now())),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            self,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &page,
        );
        root.as_widget().draw(
            &tree,
            self,
            &mode.to_iced_theme(),
            &renderer::Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &page,
        );
        tree
    }
}

impl renderer::Renderer for Recorder {
    fn start_layer(&mut self, bounds: Rectangle) {
        self.inner.start_layer(bounds);
    }
    fn end_layer(&mut self) {
        self.inner.end_layer();
    }
    fn start_transformation(&mut self, t: Transformation) {
        self.inner.start_transformation(t);
    }
    fn end_transformation(&mut self) {
        self.inner.end_transformation();
    }
    fn fill_quad(&mut self, quad: Quad, background: impl Into<Background>) {
        let background = background.into();
        if let Background::Color(c) = background {
            self.fills.push((quad.bounds, c));
        }
        self.inner.fill_quad(quad, background);
    }
    fn reset(&mut self, bounds: Rectangle) {
        self.inner.reset(bounds);
    }
    fn allocate_image(
        &mut self,
        handle: &image::Handle,
        callback: impl FnOnce(Result<image::Allocation, image::Error>) + Send + 'static,
    ) {
        self.inner.allocate_image(handle, callback);
    }
}

impl core_text::Renderer for Recorder {
    type Font = Font;
    type Paragraph = <Inner as core_text::Renderer>::Paragraph;
    type Editor = <Inner as core_text::Renderer>::Editor;
    const ICON_FONT: Font = <Inner as core_text::Renderer>::ICON_FONT;
    const CHECKMARK_ICON: char = <Inner as core_text::Renderer>::CHECKMARK_ICON;
    const ARROW_DOWN_ICON: char = <Inner as core_text::Renderer>::ARROW_DOWN_ICON;
    const SCROLL_UP_ICON: char = <Inner as core_text::Renderer>::SCROLL_UP_ICON;
    const SCROLL_DOWN_ICON: char = <Inner as core_text::Renderer>::SCROLL_DOWN_ICON;
    const SCROLL_LEFT_ICON: char = <Inner as core_text::Renderer>::SCROLL_LEFT_ICON;
    const SCROLL_RIGHT_ICON: char = <Inner as core_text::Renderer>::SCROLL_RIGHT_ICON;
    const ICED_LOGO: char = <Inner as core_text::Renderer>::ICED_LOGO;

    fn default_font(&self) -> Font {
        self.inner.default_font()
    }
    fn default_size(&self) -> Pixels {
        self.inner.default_size()
    }
    fn fill_paragraph(&mut self, p: &Self::Paragraph, at: Point, color: Color, clip: Rectangle) {
        if p.min_width() > 0.0 {
            // `at` is the anchor of the alignment: step from it into the text itself.
            let dx = match p.align_x() {
                core_text::Alignment::Right => -1.0,
                core_text::Alignment::Center => 0.0,
                _ => 1.0,
            };
            let dy = match p.align_y() {
                iced::alignment::Vertical::Top => p.size().0 / 2.0,
                iced::alignment::Vertical::Center => 0.0,
                iced::alignment::Vertical::Bottom => -p.size().0 / 2.0,
            };
            self.text_at(p.size(), color, Point::new(at.x + dx, at.y + dy));
        }
        self.inner.fill_paragraph(p, at, color, clip);
    }
    fn fill_editor(&mut self, e: &Self::Editor, at: Point, color: Color, clip: Rectangle) {
        self.inner.fill_editor(e, at, color, clip);
    }
    fn fill_text(&mut self, t: core_text::Text, at: Point, color: Color, clip: Rectangle) {
        self.inner.fill_text(t, at, color, clip);
    }
}

fn account(n: usize, status: (&str, &str), used: [f32; 2]) -> AccountCardVm {
    let gauge = |label: &str, pct, reset: &str| GaugeVm {
        label: label.to_string(),
        percent: Some(pct),
        reset_text: reset.to_string(),
        note: None,
    };
    AccountCardVm {
        n,
        id: format!("acc_{n}"),
        name: format!("계정 {n}"),
        plan: "pro".to_string(),
        email_masked: format!("u{n}…@example.com"),
        status_code: status.0.to_string(),
        status_label: status.1.to_string(),
        order: Some(n),
        priority: (n == 2).then_some(1),
        enabled: status.0 != "disabled",
        usable: status.0 == "ready",
        is_active: n == 1,
        is_manual: false,
        active_requests: u64::from(n == 1),
        error_message: (status.0 == "error").then(|| "로그인이 풀렸습니다".to_string()),
        needs_reauth: status.0 == "error",
        quota_stale: n == 3,
        subscription_end: None,
        gauges: vec![
            gauge("5시간(Ses)", used[0], "2시간 뒤 초기화"),
            gauge("주간(Wk)", used[1], "3일 뒤 초기화"),
        ],
        weekly_reset_ms: None,
        session_reset_ms: None,
        reset_credits: (n == 1).then_some(2),
        gateway_preset: None,
        base_url: None,
        default_model: None,
        can_reauth: true,
        usage: (n != 4).then(|| UsageVm {
            requests: 1200 * n as u64,
            input_tokens: 5_400_000,
            output_tokens: 320_000,
            last_used: None,
            origin: UsageOrigin::Live,
        }),
    }
}

/// Six pools the way a working machine has them; every name and number is made up.
pub(super) fn sample_state() -> AppState {
    let mut st = AppState::initial();
    st.selected_pool = PoolKind::Codex;
    let shape = [(true, 5, 5), (true, 3, 4), (true, 3, 3), (false, 2, 2), (true, 1, 2), (true, 1, 1)];
    for (i, (ov, (running, usable, total))) in st.overviews.iter_mut().zip(shape).enumerate() {
        (ov.running, ov.usable, ov.total) = (running, usable, total);
        ov.active_account = running.then(|| "계정 1".to_string());
        ov.usage.source = if running { UsageSource::Live } else { UsageSource::Saved };
        (ov.usage.accounts_total, ov.usage.accounts_reported) = (total, total);
        ov.usage.requests = 4_200 / (i as u64 + 1);
        ov.usage.input_tokens = 61_000_000 / (i as u64 + 1);
        ov.usage.output_tokens = 2_400_000 / (i as u64 + 1);
    }
    st.overviews[4].pending_upgrade = Some("9.9.9".to_string());
    let d = &mut st.detail;
    (d.pool, d.port) = (PoolKind::Codex, PoolKind::Codex.default_port());
    (d.running, d.local_running, d.pid) = (true, true, Some(4242));
    (d.usable, d.total, d.total_active_requests) = (3, 4, 1);
    d.active_account = Some("계정 1".to_string());
    (d.host.cpu_percent, d.host.mem_used_pct) = (Some(12.0), Some(41.0));
    d.host.mem_text = "13.1/32.0 GB".to_string();
    d.config_path = "/tmp/example/teamcodex.json".to_string();
    d.log_path = "/tmp/example/teamcodex.log".to_string();
    d.accounts = vec![
        account(1, ("ready", "사용 중"), [35.0, 62.0]),
        account(2, ("ready", "대기"), [74.0, 40.0]),
        account(3, ("ready", "대기"), [0.0, 12.0]),
        account(4, ("error", "로그인 필요"), [96.5, 100.0]),
    ];
    use teamproxy_core::forecast::{Forecast, Outlook::*, Score, Span};
    let now = teamproxy_core::config::now_ms();
    let mut day = |pool, cuts: &[(teamproxy_core::forecast::Outlook, i64)]| {
        let mut from = now;
        let spans = cuts.iter().map(|&(outlook, minutes)| {
            let span = Span { outlook, from, to: from + minutes * 60_000 };
            from = span.to;
            span
        });
        st.outlook.forecasts.insert(pool, Forecast { spans: spans.collect(), learning: false });
    };
    day(PoolKind::Anthropic, &[(Available, 1440)]);
    day(PoolKind::Codex, &[(Available, 245), (Tight, 95), (Stopped, 80), (Available, 1020)]);
    day(PoolKind::Agy, &[(Available, 720), (Tight, 180), (Available, 540)]);
    day(PoolKind::Cursor, &[(Available, 400), (Unknown, 1040)]);
    day(PoolKind::Gateway, &[(Unknown, 1440)]);
    (st.outlook.before_stop, st.outlook.on_resume) = (true, true);
    st.outlook.score = Score { checked: 168, right: 151, stops: 12, stops_seen: 10 };
    let out = |n, name, why| crate::outlook::account_trouble(PoolKind::Codex, (n, name), why, true, false);
    st.overviews[1].troubles = vec![out(4, "계정 4", "auth-revoked"), out(5, "계정 5", "subscription-ended")];
    let failed = serde_json::json!({ "modelFailures": [{ "model": "example-model-1", "count": 2,
        "lastAt": "2026-12-25T06:12:00.000Z", "suggested": "example-model-2" }] });
    st.overviews[0].troubles =
        crate::outlook::troubles_from_status(PoolKind::Anthropic, &failed, now, false);
    st
}

fn screens() -> Vec<(&'static str, AppState)> {
    let on = |tab| {
        let mut st = sample_state();
        st.nav_tab = tab;
        st
    };
    let mut out = vec![
        ("dashboard", on(NavTab::Dashboard)),
        ("usage", on(NavTab::Usage)),
        ("byok-off", on(NavTab::Byok)),
        ("remote-off", on(NavTab::Remote)),
        ("install", on(NavTab::Install)),
    ];
    // Right after the start: nothing foreseen, nothing broken.
    let mut calm = on(NavTab::Dashboard);
    calm.outlook = Default::default();
    calm.overviews.iter_mut().for_each(|o| o.troubles.clear());
    out.push(("no-forecast-yet", calm));
    // The very first moment: no pool has been asked yet.
    out.push(("just-started", AppState::initial()));
    let mut byok = on(NavTab::Byok);
    byok.detail.byok.enabled = true;
    byok.detail.byok.has_key = true;
    byok.detail.byok.api_key = "byok-example".to_string();
    byok.detail.byok.base_url = "http://127.0.0.1:3457/byok".to_string();
    (byok.shared_byok.basic_auth_enabled, byok.shared_byok.username) = (true, "example".to_string());
    out.push(("byok-on", byok));
    let mut shared = on(NavTab::Remote);
    shared.detail.remote.enabled = true;
    out.push(("remote-on", shared));
    let mut client = on(NavTab::Dashboard);
    client.detail.remote.client_url = Some("https://host.example.ts.net:8457".to_string());
    out.push(("remote-client", client));
    let mut empty = on(NavTab::Dashboard);
    empty.detail.accounts.clear();
    (empty.detail.running, empty.detail.usable, empty.detail.total) = (false, 0, 0);
    let ov = &mut empty.overviews[1];
    (ov.running, ov.usable, ov.total) = (false, 0, 0);
    ov.usage = crate::backend::PoolUsageSummary { source: UsageSource::NoSaved, ..Default::default() };
    empty.busy_action = Some("서버 시작 중...".to_string());
    empty.push_toast("저장했습니다", false);
    empty.self_update.stage = teamproxy_core::updater::UpdateStage::Ready { version: "9.9.9".to_string() };
    out.push(("empty-pool", empty));
    let mut broken = on(NavTab::Dashboard);
    for (i, source) in [(1, UsageSource::ConfigUnreadable), (4, UsageSource::RemoteOffline)] {
        let ov = &mut broken.overviews[i];
        (ov.running, ov.usable, ov.total) = (false, 0, 0);
        ov.usage = crate::backend::PoolUsageSummary { source, ..Default::default() };
    }
    let why = Some("설정 파일을 읽지 못했습니다(/tmp/example/teamcodex.json): line 3".to_string());
    broken.overviews[1].config_error = why.clone();
    (broken.detail.running, broken.detail.config_error) = (false, why);
    broken.detail.accounts.clear();
    (broken.detail.usable, broken.detail.total, broken.detail.total_active_requests) = (0, 0, 0);
    broken.detail.active_account = None;
    broken.self_update.stage = teamproxy_core::updater::UpdateStage::Failed {
        version: None,
        kind: teamproxy_core::updater::UpdateFailureKind::Network,
        message: "긴 실패 까닭 ".repeat(40),
    };
    // The same file breaking under a server that keeps running.
    let mut still_up = on(NavTab::Dashboard);
    still_up.overviews[1] = broken.overviews[1].clone();
    still_up.overviews[1].running = true;
    still_up.detail = broken.detail.clone();
    still_up.detail.running = true;
    out.push(("unreadable-config-running", still_up));
    out.push(("unreadable-config", broken));
    let mut agy = on(NavTab::Dashboard);
    agy.selected_pool = PoolKind::Agy;
    agy.detail.pool = PoolKind::Agy;
    out.push(("antigravity", agy));
    let mut add = on(NavTab::Dashboard);
    add.add_modal = Some(AddAccountModalState::new(PoolKind::Codex, String::new(), 1));
    out.push(("add-account", add));
    let mut confirm = on(NavTab::Dashboard);
    confirm.confirm_modal = Some(ConfirmAction::UninstallAll { purge: true });
    out.push(("confirm", confirm));
    out
}

fn luminance(c: Color) -> f32 {
    let lin = |v: f32| if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
}

fn contrast(a: Color, b: Color) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Filled buttons on the page itself, or on the dialog when one covers the page.
fn filled_buttons(r: &Recorder, mode: AppThemeMode) -> usize {
    let p = theme::palette(mode);
    let cover = r.fills.iter().rposition(|(_, c)| *c == p.modal_backdrop).unwrap_or(0);
    // A gauge or a switch may carry the same yellow; a button is at least this tall.
    r.fills[cover..].iter().filter(|(b, c)| *c == p.fill && b.height >= 28.0).count()
}

#[test]
fn every_screen_keeps_the_token_sizes_contrast_and_one_filled_button() {
    let mut r = Recorder::new();
    let mut wrong = Vec::new();
    for (name, mut st) in screens() {
        for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
            st.theme_mode = mode;
            let _tree = r.draw(view_with_renderer(&st), WHOLE_PAGE, mode);
            assert!(r.texts.len() > 10, "{name}: nothing drawn");
            for t in &r.texts {
                if !theme::TEXT_SIZES.iter().any(|s| *s as f32 == t.size) {
                    wrong.push(format!("{name} {mode:?}: {}px at {:?}", t.size, t.at));
                }
                let c = contrast(over(t.color, t.under), t.under);
                if c < 4.5 {
                    wrong.push(format!("{name} {mode:?}: contrast {c:.2} at {:?}", t.at));
                }
            }
            // Sharing already on, a removal to confirm, a config to repair: no filled button.
            let none = matches!(name, "remote-on" | "confirm" | "unreadable-config" | "unreadable-config-running");
            let expected = usize::from(!none);
            let filled = filled_buttons(&r, mode);
            if filled != expected {
                wrong.push(format!("{name} {mode:?}: {filled} filled buttons, not {expected}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{} problems:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn screens_are_written_as_pictures_when_asked() {
    let Some(dir) = std::env::var_os("TEAMPROXY_GUI_SHOTS").map(std::path::PathBuf::from) else {
        return;
    };
    let mut r = Recorder::new();
    for (name, mut st) in screens() {
        for (suffix, mode, page) in [
            ("dark", AppThemeMode::Dark, SHOT),
            ("light", AppThemeMode::Light, SHOT),
            ("smallest", AppThemeMode::Dark, crate::main_window_settings().min_size.unwrap()),
        ] {
            st.theme_mode = mode;
            let _tree = r.draw(view_with_renderer(&st), page, mode);
            let size = Size::new(page.width as u32, page.height as u32);
            let rgba = r.inner.screenshot(size, 1.0, theme::palette(mode).app_bg);
            let file = std::fs::File::create(dir.join(format!("{name}-{suffix}.png"))).unwrap();
            let mut png = png::Encoder::new(file, size.width, size.height);
            png.set_color(png::ColorType::Rgba);
            png.write_header().unwrap().write_image_data(&rgba).unwrap();
        }
    }
}
