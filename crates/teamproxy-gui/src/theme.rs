//! TeamProxy's look: the shared Suya colours, text sizes and sizes, as iced values.
//!
//! Source: `cineraria01/suya-apps` `packages/suya-ui/src/tokens.css` @
//! `a7afad9558c3438b0bdc90b76fb50c9924f1627d`, family `life` (연결·일상), and the part shapes of
//! `components.css` beside it. This app is iced, not React, so the values are carried over by
//! hand: change them there first, then here (with the new commit).

use iced::widget::{button, checkbox, container, progress_bar, rule, scrollable, text_input, toggler};
use iced::{Background, Border, Color, Font, Shadow, Theme, Vector};
use std::sync::OnceLock;

/// `--suya-size-title` / `-heading` / `-body` / `-small`. Nothing is drawn in any other size.
pub const TITLE: u32 = 28;
pub const HEADING: u32 = 17;
pub const BODY: u32 = 14;
pub const SMALL: u32 = 13;
#[cfg(test)]
pub const TEXT_SIZES: [u32; 4] = [TITLE, HEADING, BODY, SMALL];

/// `--suya-height-appbar`, and the side panel's width in `components.css`.
pub const APPBAR_HEIGHT: f32 = 52.0;
pub const PANEL_WIDTH: f32 = 300.0;
/// `--suya-height-button-large`.
pub const BUTTON_LARGE: f32 = 44.0;
/// `--suya-radius-button` / `--suya-radius-panel`.
const RADIUS_BUTTON: f32 = 8.0;
const RADIUS_PANEL: f32 = 12.0;

/// Any renderer the screens draw with: the real one, and the tests' own.
pub trait UiRenderer: iced::advanced::text::Renderer<Font = Font> {}
impl<T: iced::advanced::text::Renderer<Font = Font>> UiRenderer for T {}

static STRONG: OnceLock<Font> = OnceLock::new();

/// Finds the bold face of the app's font once, at start. A family without one keeps its regular
/// face: asking for a missing weight would draw the headings in some other family.
pub fn init_fonts(family: Option<&'static str>) {
    let Some(family) = family else { return };
    let mut system = iced::advanced::graphics::text::font_system()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let regular = Font::with_name(family);
    // Families name their bold differently: Nanum Gothic's says 600.
    use iced::font::Weight::{Bold, ExtraBold, Semibold};
    let strong = [(Bold, 700), (ExtraBold, 800), (Semibold, 600)].into_iter().find(|(_, weight)| {
        system.raw().db().faces().any(|face| {
            face.weight.0 == *weight && face.families.iter().any(|(name, _)| name == family)
        })
    });
    let _ = STRONG.set(strong.map_or(regular, |(weight, _)| Font { weight, ..regular }));
}

/// Font of titles, headings and names.
pub fn strong() -> Font {
    STRONG.get().copied().unwrap_or(Font::DEFAULT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppThemeMode {
    Dark,
    Light,
}

impl AppThemeMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    pub fn to_iced_theme(self) -> Theme {
        match self {
            Self::Dark => Theme::Dark,
            Self::Light => Theme::Light,
        }
    }

    /// What the theme button switches to.
    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "밝은 화면",
            Self::Light => "어두운 화면",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PaletteColors {
    /// `--suya-bg`
    pub app_bg: Color,
    /// `--suya-panel`: window head, side panel, cards.
    pub card_bg: Color,
    /// `--suya-raised`: buttons, badges, boxes inside a card.
    pub card_elevated: Color,
    /// `--suya-line`
    pub border: Color,
    pub text: Color,
    /// `--suya-text-sub`
    pub text_muted: Color,
    /// `--suya-text-faint`
    pub text_dim: Color,
    /// `--suya-signal`: text, lines and switches that carry the family colour.
    pub accent: Color,
    pub on_accent: Color,
    /// `--suya-fill`: the one filled button of a screen.
    pub fill: Color,
    pub on_fill: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    pub modal_backdrop: Color,
}

pub const fn palette(mode: AppThemeMode) -> PaletteColors {
    const YELLOW: Color = Color::from_rgb8(0xf2, 0xc0, 0x4e);
    const INK: Color = Color::from_rgb8(0x17, 0x18, 0x1a);
    // `.suya-palette-backdrop`
    const BACKDROP: Color = Color::from_rgba8(0, 0, 0, 0.5);
    match mode {
        AppThemeMode::Dark => PaletteColors {
            app_bg: Color::from_rgb8(0x12, 0x13, 0x15),
            card_bg: Color::from_rgb8(0x1a, 0x1b, 0x1e),
            card_elevated: Color::from_rgb8(0x25, 0x27, 0x2b),
            border: Color::from_rgb8(0x33, 0x36, 0x3b),
            text: Color::from_rgb8(0xf2, 0xf2, 0xf0),
            text_muted: Color::from_rgb8(0xb7, 0xb9, 0xbe),
            text_dim: Color::from_rgb8(0x96, 0x9a, 0xa1),
            accent: YELLOW,
            on_accent: INK,
            fill: YELLOW,
            on_fill: INK,
            success: Color::from_rgb8(0x7f, 0xd6, 0xa0),
            warning: YELLOW,
            danger: Color::from_rgb8(0xff, 0x6b, 0x6b),
            modal_backdrop: BACKDROP,
        },
        AppThemeMode::Light => PaletteColors {
            app_bg: Color::from_rgb8(0xf1, 0xf1, 0xee),
            card_bg: Color::WHITE,
            card_elevated: Color::from_rgb8(0xe9, 0xe9, 0xe5),
            border: Color::from_rgb8(0xd6, 0xd6, 0xd1),
            text: Color::from_rgb8(0x1a, 0x1b, 0x1d),
            text_muted: Color::from_rgb8(0x4f, 0x52, 0x58),
            text_dim: Color::from_rgb8(0x5f, 0x63, 0x6a),
            accent: Color::from_rgb8(0x7d, 0x52, 0x00),
            on_accent: Color::WHITE,
            fill: YELLOW,
            on_fill: INK,
            success: Color::from_rgb8(0x1b, 0x78, 0x44),
            warning: Color::from_rgb8(0x7d, 0x52, 0x00),
            danger: Color::from_rgb8(0xb3, 0x26, 0x1e),
            modal_backdrop: BACKDROP,
        },
    }
}

pub fn gauge_color(mode: AppThemeMode, pct: f32) -> Color {
    let p = palette(mode);
    if pct >= 90.0 {
        p.danger
    } else if pct >= 70.0 {
        p.warning
    } else {
        p.success
    }
}

const fn edge(color: Color, width: f32, radius: f32) -> Border {
    Border {
        color,
        width,
        radius: iced::border::Radius { top_left: radius, top_right: radius, bottom_right: radius, bottom_left: radius },
    }
}

fn surface(bg: Color, fg: Color, border: Border) -> container::Style {
    container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(fg),
        border,
        ..Default::default()
    }
}

const NO_EDGE: Border = edge(Color::TRANSPARENT, 0.0, 0.0);

pub fn app_bg_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| surface(p.app_bg, p.text, NO_EDGE)
}

/// Window head and side panel: flat panels, told apart from the page by a line beside them.
pub fn panel_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| surface(p.card_bg, p.text, NO_EDGE)
}

pub fn card_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    account_card_style(mode, false)
}

pub fn account_card_style(
    mode: AppThemeMode,
    highlighted: bool,
) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    let line = if highlighted { p.accent } else { p.border };
    move |_| surface(p.card_bg, p.text, edge(line, 1.0, RADIUS_PANEL))
}

pub fn subtle_box_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| surface(p.card_elevated, p.text, edge(p.border, 1.0, RADIUS_BUTTON))
}

/// Badge: the raised surface with the state's own colour as text, which the tokens keep readable.
pub fn badge_style(mode: AppThemeMode, fg: Color) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| surface(p.card_elevated, fg, edge(Color::TRANSPARENT, 0.0, RADIUS_BUTTON))
}

/// Full-width notice (error, warning, update ready): the badge surface with the state's line.
pub fn alert_box_style(mode: AppThemeMode, fg: Color) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| surface(p.card_elevated, fg, edge(fg, 1.0, RADIUS_BUTTON))
}

pub fn dot_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(color)),
        border: edge(Color::TRANSPARENT, 0.0, 999.0),
        ..Default::default()
    }
}

/// A stretch of a pool's next 24 hours (`views/forecast.rs` gives each outlook its own height).
pub fn outlook_style(
    mode: AppThemeMode,
    outlook: teamproxy_core::forecast::Outlook,
) -> impl Fn(&Theme) -> container::Style {
    use teamproxy_core::forecast::Outlook::{Available, Stopped, Tight, Unknown};
    let p = palette(mode);
    move |_| match outlook {
        Available | Tight => surface(p.accent, p.on_accent, edge(Color::TRANSPARENT, 0.0, 3.0)),
        Stopped => surface(p.card_elevated, p.text, edge(p.text_dim, 1.0, 3.0)),
        Unknown => surface(p.text_dim, p.text, NO_EDGE),
    }
}

pub fn modal_backdrop_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| surface(p.modal_backdrop, p.text, NO_EDGE)
}

pub fn modal_card_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| container::Style {
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.35),
            offset: Vector::new(0.0, 24.0),
            blur_radius: 64.0,
        },
        ..surface(p.card_bg, p.text, edge(p.border, 1.0, RADIUS_PANEL))
    }
}

pub fn divider_style(mode: AppThemeMode) -> impl Fn(&Theme) -> rule::Style {
    let p = palette(mode);
    move |_| rule::Style {
        color: p.border,
        radius: 0.0.into(),
        fill_mode: rule::FillMode::Full,
        snap: true,
    }
}

pub fn gauge_bar_style(mode: AppThemeMode, pct: f32) -> impl Fn(&Theme) -> progress_bar::Style {
    let p = palette(mode);
    let bar = gauge_color(mode, pct);
    move |_| progress_bar::Style {
        background: Background::Color(p.card_elevated),
        bar: Background::Color(bar),
        border: edge(Color::TRANSPARENT, 0.0, 4.0),
    }
}

fn button_look(bg: Color, fg: Color, border: Border) -> button::Style {
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: fg,
        border,
        ..Default::default()
    }
}

/// A normal button in `fg`. Hovering lights its line; a disabled one loses its surface and keeps
/// a readable label.
fn normal_button(p: PaletteColors, fg: Color, status: button::Status) -> button::Style {
    match status {
        button::Status::Disabled => {
            button_look(Color::TRANSPARENT, p.text_dim, edge(p.border, 1.0, RADIUS_BUTTON))
        }
        button::Status::Hovered | button::Status::Pressed => {
            button_look(p.card_elevated, fg, edge(p.text_dim, 1.0, RADIUS_BUTTON))
        }
        button::Status::Active => button_look(p.card_elevated, fg, edge(p.border, 1.0, RADIUS_BUTTON)),
    }
}

/// The filled button. A screen has at most one (`views/look_test.rs` counts them).
pub fn btn_primary(mode: AppThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| match status {
        button::Status::Disabled => normal_button(p, p.text_dim, status),
        button::Status::Hovered | button::Status::Pressed => {
            button_look(p.fill, p.on_fill, edge(p.text, 1.0, RADIUS_BUTTON))
        }
        button::Status::Active => button_look(p.fill, p.on_fill, edge(p.fill, 1.0, RADIUS_BUTTON)),
    }
}

pub fn btn_danger(mode: AppThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| normal_button(p, p.danger, status)
}

pub fn btn_secondary(mode: AppThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| normal_button(p, p.text, status)
}

/// A normal button the keyboard is on, or the chosen one of a set.
pub fn btn_choice(mode: AppThemeMode, chosen: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| {
        if chosen {
            button_look(p.card_elevated, p.text, edge(p.accent, 2.0, RADIUS_BUTTON))
        } else {
            normal_button(p, p.text_muted, status)
        }
    }
}

/// Window-head tabs and head buttons: no surface of their own.
pub fn btn_ghost(mode: AppThemeMode, current: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| {
        let fg = match status {
            button::Status::Disabled => p.text_dim,
            button::Status::Hovered | button::Status::Pressed => p.text,
            button::Status::Active if current => p.text,
            button::Status::Active => p.text_muted,
        };
        button_look(Color::TRANSPARENT, fg, NO_EDGE)
    }
}

/// A whole list line that can be chosen.
pub fn btn_row(mode: AppThemeMode, selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| {
        let bg = if selected {
            p.card_elevated
        } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
            p.card_bg
        } else {
            Color::TRANSPARENT
        };
        // On the light page the raised surface alone is too close to the page's own colour.
        let line = if selected { p.text_dim } else { Color::TRANSPARENT };
        button_look(bg, p.text, edge(line, 1.0, RADIUS_BUTTON))
    }
}

pub fn switch_style(mode: AppThemeMode) -> impl Fn(&Theme, toggler::Status) -> toggler::Style {
    let p = palette(mode);
    move |_, status| {
        let (on, off) = match status {
            toggler::Status::Active { is_toggled } | toggler::Status::Hovered { is_toggled } => {
                (is_toggled, p.text_dim)
            }
            toggler::Status::Disabled { is_toggled } => (is_toggled, p.border),
        };
        toggler::Style {
            background: Background::Color(if on { p.accent } else { off }),
            background_border_width: 0.0,
            background_border_color: Color::TRANSPARENT,
            foreground: Background::Color(if on { p.on_accent } else { p.card_bg }),
            foreground_border_width: 0.0,
            foreground_border_color: Color::TRANSPARENT,
            text_color: Some(p.text),
            border_radius: None,
            padding_ratio: 0.1,
        }
    }
}

pub fn checkbox_style(mode: AppThemeMode) -> impl Fn(&Theme, checkbox::Status) -> checkbox::Style {
    let p = palette(mode);
    move |_, status| {
        let (checkbox::Status::Active { is_checked }
        | checkbox::Status::Hovered { is_checked }
        | checkbox::Status::Disabled { is_checked }) = status;
        checkbox::Style {
            background: Background::Color(if is_checked { p.accent } else { p.app_bg }),
            icon_color: p.on_accent,
            border: edge(if is_checked { p.accent } else { p.text_dim }, 1.0, 4.0),
            text_color: Some(p.text),
        }
    }
}

pub fn input_style(mode: AppThemeMode) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
    let p = palette(mode);
    move |_, status| {
        let border = match status {
            text_input::Status::Focused { .. } => edge(p.accent, 2.0, RADIUS_BUTTON),
            text_input::Status::Hovered => edge(p.text_dim, 1.0, RADIUS_BUTTON),
            _ => edge(p.border, 1.0, RADIUS_BUTTON),
        };
        text_input::Style {
            background: Background::Color(p.app_bg),
            border,
            icon: p.text_muted,
            placeholder: p.text_dim,
            value: p.text,
            selection: p.border,
        }
    }
}

pub fn scrollable_style(
    mode: AppThemeMode,
) -> impl Fn(&Theme, scrollable::Status) -> scrollable::Style {
    let p = palette(mode);
    move |theme, status| {
        let mut base = scrollable::default(theme, status);
        let scroller_color = match status {
            scrollable::Status::Dragged { .. } => p.text_muted,
            scrollable::Status::Hovered {
                is_vertical_scrollbar_hovered: true,
                ..
            } => p.text_dim,
            _ => p.border,
        };
        let rail = scrollable::Rail {
            background: None,
            border: Border::default(),
            scroller: scrollable::Scroller {
                background: Background::Color(scroller_color),
                border: edge(Color::TRANSPARENT, 0.0, 4.0),
            },
        };
        base.vertical_rail = rail;
        base.horizontal_rail = rail;
        base.gap = None;
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The values of `tokens.css` themselves; what they look like together (contrast, sizes, one
    /// filled button) is checked on the drawn screens in `views/look_test.rs`.
    #[test]
    fn palette_and_sizes_are_the_shared_tokens() {
        assert_eq!(TEXT_SIZES, [28, 17, 14, 13]);
        let hex = |c: Color| {
            let [r, g, b, _] = c.into_rgba8();
            format!("{r:02x}{g:02x}{b:02x}")
        };
        let of = |mode| {
            let p = palette(mode);
            [
                p.app_bg, p.card_bg, p.card_elevated, p.border, p.text, p.text_muted, p.text_dim,
                p.success, p.danger, p.warning, p.accent, p.on_accent, p.fill, p.on_fill,
            ]
            .map(hex)
            .join(" ")
        };
        assert_eq!(
            of(AppThemeMode::Dark),
            "121315 1a1b1e 25272b 33363b f2f2f0 b7b9be 969aa1 7fd6a0 ff6b6b f2c04e f2c04e 17181a f2c04e 17181a"
        );
        assert_eq!(
            of(AppThemeMode::Light),
            "f1f1ee ffffff e9e9e5 d6d6d1 1a1b1d 4f5258 5f636a 1b7844 b3261e 7d5200 7d5200 ffffff f2c04e 17181a"
        );
    }

    /// States the drawn screens never show by themselves: the pointer over a button.
    #[test]
    fn a_hovered_button_keeps_its_label_colours() {
        for mode in [AppThemeMode::Dark, AppThemeMode::Light] {
            let theme = mode.to_iced_theme();
            let same = |a: button::Style, b: button::Style| {
                a.background == b.background && a.text_color == b.text_color
            };
            let (rest, over) = (button::Status::Active, button::Status::Hovered);
            assert!(same(btn_primary(mode)(&theme, rest), btn_primary(mode)(&theme, over)));
            assert!(same(btn_danger(mode)(&theme, rest), btn_danger(mode)(&theme, over)));
            assert!(same(btn_secondary(mode)(&theme, rest), btn_secondary(mode)(&theme, over)));
        }
    }
}
