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
            text_muted: Color::from_rgb8(148, 163, 184), // slate-400
            text_dim: Color::from_rgb8(100, 116, 139),   // slate-500
            accent: Color::from_rgb8(59, 130, 246),      // blue-500
            accent_hover: Color::from_rgb8(96, 165, 250),
            accent_soft: Color::from_rgba8(59, 130, 246, 0.18),
            success: Color::from_rgb8(16, 185, 129),     // emerald-500
            success_soft: Color::from_rgba8(16, 185, 129, 0.16),
            warning: Color::from_rgb8(245, 158, 11),     // amber-500
            warning_soft: Color::from_rgba8(245, 158, 11, 0.18),
            danger: Color::from_rgb8(244, 63, 94),       // rose-500
            danger_soft: Color::from_rgba8(244, 63, 94, 0.18),
            track_bg: Color::from_rgb8(51, 65, 85),
            modal_backdrop: Color::from_rgba8(2, 6, 23, 0.72),
            input_bg: Color::from_rgb8(15, 23, 42),
            on_accent: Color::WHITE,
        },
        AppThemeMode::Light => PaletteColors {
            app_bg: Color::from_rgb8(241, 245, 249),     // slate-100
            sidebar_bg: Color::from_rgb8(255, 255, 255), // white
            card_bg: Color::from_rgb8(255, 255, 255),
            card_elevated: Color::from_rgb8(248, 250, 252),
            border: Color::from_rgb8(226, 232, 240),     // slate-200
            border_strong: Color::from_rgb8(203, 213, 225),
            text: Color::from_rgb8(15, 23, 42),          // slate-900
            text_muted: Color::from_rgb8(71, 85, 105),   // slate-600
            text_dim: Color::from_rgb8(100, 116, 139),   // slate-500
            accent: Color::from_rgb8(37, 99, 235),       // blue-600
            accent_hover: Color::from_rgb8(29, 78, 216),
            accent_soft: Color::from_rgba8(37, 99, 235, 0.12),
            success: Color::from_rgb8(5, 150, 105),      // emerald-600
            success_soft: Color::from_rgba8(5, 150, 105, 0.12),
            warning: Color::from_rgb8(217, 119, 6),      // amber-600
            warning_soft: Color::from_rgba8(217, 119, 6, 0.14),
            danger: Color::from_rgb8(225, 29, 72),       // rose-600
            danger_soft: Color::from_rgba8(225, 29, 72, 0.12),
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
            text_color: p.on_accent,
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
            text_color: Color::WHITE,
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
            button::Status::Hovered | button::Status::Pressed => (p.danger, Color::WHITE, p.danger),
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
