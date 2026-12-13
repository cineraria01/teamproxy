//! Modern Korean-first Dark Slate & Light visual themes for TeamProxy GUI.

use iced::widget::{button, container, progress_bar, rule, scrollable, text_input};
use iced::{Background, Border, Color, Shadow, Theme, Vector};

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

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "라이트",
            Self::Light => "다크",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PaletteColors {
    pub app_bg: Color,
    pub sidebar_bg: Color,
    pub card_bg: Color,
    pub card_elevated: Color,
    pub border: Color,
    pub border_strong: Color,
    pub text: Color,
    pub text_muted: Color,
    pub text_dim: Color,
    pub accent: Color,
    pub accent_hover: Color,
    pub accent_soft: Color,
    pub success: Color,
    pub success_soft: Color,
    pub warning: Color,
    pub warning_soft: Color,
    pub danger: Color,
    pub danger_soft: Color,
    pub track_bg: Color,
    pub modal_backdrop: Color,
    pub input_bg: Color,
    pub on_accent: Color,
}

/// Every text/status colour is chosen to read at WCAG AA body contrast (>= 4.5:1) on every
/// surface it is drawn on, including its own `*_soft` badge tint (see the tests below).
/// Filled buttons (`accent`, `success`, `danger` backgrounds) carry `on_accent` labels: dark
/// labels on the light dark-mode fills, white labels on the deep light-mode fills.
pub fn palette(mode: AppThemeMode) -> PaletteColors {
    match mode {
        AppThemeMode::Dark => PaletteColors {
            app_bg: Color::from_rgb8(15, 23, 42),        // slate-900
            sidebar_bg: Color::from_rgb8(11, 17, 32),    // slate-950
            card_bg: Color::from_rgb8(30, 41, 59),       // slate-800
            card_elevated: Color::from_rgb8(38, 52, 74), // slate-750
            border: Color::from_rgb8(51, 65, 85),        // slate-700
            border_strong: Color::from_rgb8(71, 85, 105),
            text: Color::from_rgb8(248, 250, 252),       // slate-50
            text_muted: Color::from_rgb8(203, 213, 225), // slate-300
            text_dim: Color::from_rgb8(148, 163, 184),   // slate-400
            accent: Color::from_rgb8(96, 165, 250),      // blue-400
            accent_hover: Color::from_rgb8(147, 197, 253), // blue-300
            accent_soft: Color::from_rgba8(96, 165, 250, 0.12),
            success: Color::from_rgb8(52, 211, 153),     // emerald-400
            success_soft: Color::from_rgba8(52, 211, 153, 0.12),
            warning: Color::from_rgb8(251, 191, 36),     // amber-400
            warning_soft: Color::from_rgba8(251, 191, 36, 0.12),
            danger: Color::from_rgb8(251, 113, 133),     // rose-400
            danger_soft: Color::from_rgba8(251, 113, 133, 0.12),
            track_bg: Color::from_rgb8(51, 65, 85),
            modal_backdrop: Color::from_rgba8(2, 6, 23, 0.72),
            input_bg: Color::from_rgb8(15, 23, 42),
            on_accent: Color::from_rgb8(15, 23, 42),     // slate-900 on the light fills
        },
        AppThemeMode::Light => PaletteColors {
            app_bg: Color::from_rgb8(241, 245, 249),     // slate-100
            sidebar_bg: Color::from_rgb8(255, 255, 255), // white
            card_bg: Color::from_rgb8(255, 255, 255),
            card_elevated: Color::from_rgb8(248, 250, 252),
            border: Color::from_rgb8(226, 232, 240),     // slate-200
            border_strong: Color::from_rgb8(203, 213, 225),
            text: Color::from_rgb8(15, 23, 42),          // slate-900
            text_muted: Color::from_rgb8(51, 65, 85),    // slate-700
            text_dim: Color::from_rgb8(90, 104, 125),    // between slate-500 and -600
            accent: Color::from_rgb8(29, 78, 216),       // blue-700
            accent_hover: Color::from_rgb8(30, 64, 175), // blue-800
            accent_soft: Color::from_rgba8(29, 78, 216, 0.10),
            success: Color::from_rgb8(6, 95, 70),        // emerald-800
            success_soft: Color::from_rgba8(6, 95, 70, 0.10),
            warning: Color::from_rgb8(146, 64, 14),      // amber-800
            warning_soft: Color::from_rgba8(146, 64, 14, 0.10),
            danger: Color::from_rgb8(190, 18, 60),       // rose-700
            danger_soft: Color::from_rgba8(190, 18, 60, 0.10),
            track_bg: Color::from_rgb8(226, 232, 240),
            modal_backdrop: Color::from_rgba8(15, 23, 42, 0.50),
            input_bg: Color::from_rgb8(248, 250, 252),
            on_accent: Color::WHITE,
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

pub fn app_bg_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| container::Style {
        background: Some(Background::Color(p.app_bg)),
        text_color: Some(p.text),
        ..Default::default()
    }
}

pub fn sidebar_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| container::Style {
        background: Some(Background::Color(p.sidebar_bg)),
        text_color: Some(p.text),
        border: Border {
            color: p.border,
            width: 1.0,
            radius: 0.0.into(),
        },
        ..Default::default()
    }
}

pub fn card_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| container::Style {
        background: Some(Background::Color(p.card_bg)),
        text_color: Some(p.text),
        border: Border {
            color: p.border,
            width: 1.0,
            radius: 12.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if mode == AppThemeMode::Dark { 0.18 } else { 0.05 }),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 8.0,
        },
        ..Default::default()
    }
}

pub fn account_card_style(
    mode: AppThemeMode,
    highlighted: bool,
) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| container::Style {
        background: Some(Background::Color(p.card_bg)),
        text_color: Some(p.text),
        border: Border {
            color: if highlighted { p.accent } else { p.border },
            width: if highlighted { 1.5 } else { 1.0 },
            radius: 12.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(
                0.0,
                0.0,
                0.0,
                if mode == AppThemeMode::Dark {
                    if highlighted { 0.22 } else { 0.18 }
                } else if highlighted {
                    0.07
                } else {
                    0.05
                },
            ),
            offset: Vector::new(0.0, if highlighted { 3.0 } else { 2.0 }),
            blur_radius: if highlighted { 10.0 } else { 8.0 },
        },
        ..Default::default()
    }
}

pub fn subtle_box_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| container::Style {
        background: Some(Background::Color(p.card_elevated)),
        text_color: Some(p.text),
        border: Border {
            color: p.border,
            width: 1.0,
            radius: 8.0.into(),
        },
        ..Default::default()
    }
}

pub fn badge_style(bg: Color, fg: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(fg),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

/// Full-width notice box (error banner, warnings): a squared box, not a pill — a pill radius on
/// a multi-line message clips its corners.
pub const ALERT_BOX_RADIUS: f32 = 8.0;

pub fn alert_box_style(bg: Color, fg: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(fg),
        border: Border {
            color: Color { a: 0.45, ..fg },
            width: 1.0,
            radius: ALERT_BOX_RADIUS.into(),
        },
        ..Default::default()
    }
}

pub fn dot_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(color)),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

pub fn modal_backdrop_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| container::Style {
        background: Some(Background::Color(p.modal_backdrop)),
        ..Default::default()
    }
}

pub fn modal_card_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| container::Style {
        background: Some(Background::Color(p.card_bg)),
        text_color: Some(p.text),
        border: Border {
            color: p.border_strong,
            width: 1.0,
            radius: 14.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.45),
            offset: Vector::new(0.0, 10.0),
            blur_radius: 28.0,
        },
        ..Default::default()
    }
}

pub fn toast_style(mode: AppThemeMode, is_error: bool) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    let (bg, border, fg) = if is_error {
        (p.danger_soft, p.danger, p.danger)
    } else {
        (p.success_soft, p.success, p.success)
    };
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(fg),
        border: Border {
            color: border,
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    }
}

pub fn code_box_style(mode: AppThemeMode) -> impl Fn(&Theme) -> container::Style {
    let p = palette(mode);
    move |_| container::Style {
        background: Some(Background::Color(p.accent_soft)),
        text_color: Some(p.text),
        border: Border {
            color: p.accent,
            width: 1.5,
            radius: 10.0.into(),
        },
        ..Default::default()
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
        background: Background::Color(p.track_bg),
        bar: Background::Color(bar),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 4.0.into(),
        },
    }
}

pub fn btn_primary(mode: AppThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| {
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => p.accent_hover,
            button::Status::Disabled => p.border,
            button::Status::Active => p.accent,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if matches!(status, button::Status::Disabled) {
                p.text_dim
            } else {
                p.on_accent
            },
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_success(mode: AppThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| {
        let bg = match status {
            button::Status::Disabled => p.border,
            button::Status::Hovered | button::Status::Pressed => Color { a: 0.88, ..p.success },
            button::Status::Active => p.success,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if matches!(status, button::Status::Disabled) {
                p.text_dim
            } else {
                p.on_accent
            },
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_danger(mode: AppThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| {
        let (bg, fg, border_c) = match status {
            button::Status::Hovered | button::Status::Pressed => (p.danger, p.on_accent, p.danger),
            button::Status::Disabled => (p.track_bg, p.text_dim, p.border),
            button::Status::Active => (p.danger_soft, p.danger, p.danger),
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_c,
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_secondary(mode: AppThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| {
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => p.border,
            button::Status::Disabled => p.app_bg,
            button::Status::Active => p.card_elevated,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if matches!(status, button::Status::Disabled) {
                p.text_dim
            } else {
                p.text
            },
            border: Border {
                color: p.border,
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_sidebar_item(
    mode: AppThemeMode,
    selected: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| {
        let (bg, border_c) = if selected {
            (p.accent_soft, p.accent)
        } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
            (p.card_elevated, p.border)
        } else {
            (Color::TRANSPARENT, Color::TRANSPARENT)
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if selected { p.text } else { p.text_muted },
            border: Border {
                color: border_c,
                width: 1.0,
                radius: 10.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_tab(mode: AppThemeMode, active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    let p = palette(mode);
    move |_, status| {
        let (bg, fg, border_c) = if active {
            (p.accent, p.on_accent, p.accent)
        } else if matches!(status, button::Status::Hovered) {
            (p.card_elevated, p.text, p.border_strong)
        } else {
            (Color::TRANSPARENT, p.text_muted, p.border)
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_c,
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn input_style(mode: AppThemeMode) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
    let p = palette(mode);
    move |_, status| {
        let border_c = match status {
            text_input::Status::Focused { .. } => p.accent,
            text_input::Status::Hovered => p.border_strong,
            _ => p.border,
        };
        text_input::Style {
            background: Background::Color(p.input_bg),
            border: Border {
                color: border_c,
                width: 1.0,
                radius: 8.0.into(),
            },
            icon: p.text_muted,
            placeholder: p.text_dim,
            value: p.text,
            selection: p.accent_soft,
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
            } => p.border_strong,
            _ => p.border,
        };
        let rail = scrollable::Rail {
            background: None,
            border: Border::default(),
            scroller: scrollable::Scroller {
                background: Background::Color(scroller_color),
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: 4.0.into(),
                },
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

    const MODES: [AppThemeMode; 2] = [AppThemeMode::Dark, AppThemeMode::Light];
    const AA_BODY: f32 = 4.5;

    /// WCAG 2.x relative luminance of an opaque colour.
    fn luminance(c: Color) -> f32 {
        let lin = |v: f32| {
            if v <= 0.040_45 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
    }

    /// A translucent colour painted over an opaque one.
    fn over(top: Color, below: Color) -> Color {
        let mix = |t: f32, b: f32| t * top.a + b * (1.0 - top.a);
        Color::from_rgb(mix(top.r, below.r), mix(top.g, below.g), mix(top.b, below.b))
    }

    fn contrast(fg: Color, bg: Color) -> f32 {
        let (a, b) = (luminance(fg), luminance(bg));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn button_colors(style: button::Style) -> (Color, Color) {
        match style.background {
            Some(Background::Color(bg)) => (style.text_color, bg),
            other => panic!("filled button without a colour background: {other:?}"),
        }
    }

    #[test]
    fn contrast_helper_matches_known_wcag_values() {
        assert!((contrast(Color::BLACK, Color::WHITE) - 21.0).abs() < 0.01);
        assert!((contrast(Color::WHITE, Color::WHITE) - 1.0).abs() < 0.001);
    }

    #[test]
    fn body_text_reads_at_aa_on_every_surface() {
        for mode in MODES {
            let p = palette(mode);
            for (fg_name, fg) in [("text", p.text), ("text_muted", p.text_muted), ("text_dim", p.text_dim)] {
                for (bg_name, bg) in [
                    ("app_bg", p.app_bg),
                    ("sidebar_bg", p.sidebar_bg),
                    ("card_bg", p.card_bg),
                    ("card_elevated", p.card_elevated),
                    ("input_bg", p.input_bg),
                ] {
                    let c = contrast(fg, bg);
                    assert!(c >= AA_BODY, "{mode:?} {fg_name} on {bg_name}: {c:.2}");
                }
            }
        }
    }

    #[test]
    fn status_colours_read_at_aa_on_cards_and_their_own_badge_tint() {
        for mode in MODES {
            let p = palette(mode);
            for (name, fg, soft) in [
                ("accent", p.accent, p.accent_soft),
                ("success", p.success, p.success_soft),
                ("warning", p.warning, p.warning_soft),
                ("danger", p.danger, p.danger_soft),
            ] {
                for (bg_name, bg) in [
                    ("app_bg", p.app_bg),
                    ("card_bg", p.card_bg),
                    ("card_elevated", p.card_elevated),
                    ("soft over card_bg", over(soft, p.card_bg)),
                    ("soft over app_bg", over(soft, p.app_bg)),
                ] {
                    let c = contrast(fg, bg);
                    assert!(c >= AA_BODY, "{mode:?} {name} on {bg_name}: {c:.2}");
                }
            }
        }
    }

    #[test]
    fn filled_button_labels_read_at_aa() {
        for mode in MODES {
            let theme = mode.to_iced_theme();
            for (name, style) in [
                ("primary", btn_primary(mode)(&theme, button::Status::Active)),
                ("primary hover", btn_primary(mode)(&theme, button::Status::Hovered)),
                ("success", btn_success(mode)(&theme, button::Status::Active)),
                ("danger hover", btn_danger(mode)(&theme, button::Status::Hovered)),
                ("tab active", btn_tab(mode, true)(&theme, button::Status::Active)),
            ] {
                let (fg, bg) = button_colors(style);
                let c = contrast(fg, bg);
                assert!(c >= AA_BODY, "{mode:?} {name} button label: {c:.2}");
            }
        }
    }
}
