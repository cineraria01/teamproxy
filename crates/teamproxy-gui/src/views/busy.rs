//! "처리 중" indicator shared by every screen: a small rotating dot ring next to a Korean label
//! that says which job is running.
//!
//! The ring animates itself from the window's frame clock (`RedrawRequested`), so it needs no
//! app message, no subscription and no state of its own in [`crate::state::AppState`]: it spins
//! exactly while it is in the view tree and costs nothing once the job ends and it is gone. It
//! never shows a percentage or a timer — it only says "this is still running"; real progress
//! (bytes, installer output) stays in the views that already show it.

use crate::state::SelfUpdateUi;
use crate::theme::{self, AppThemeMode};
use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{tree, Tree, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::widget::text::Wrapping;
use iced::widget::{container, row, text};
use iced::{
    mouse, window, Alignment, Background, Border, Color, Element, Event, Length, Rectangle, Size,
};
use std::time::{Duration, Instant};
use teamproxy_core::updater::UpdateStage;

/// Dots on the ring.
pub(crate) const DOTS: usize = 8;
/// Time the bright head spends on one dot (one turn = `DOTS * STEP`).
pub(crate) const STEP: Duration = Duration::from_millis(100);

/// Which dot is the bright head `elapsed` after the ring appeared.
pub(crate) fn head_dot(elapsed: Duration) -> usize {
    ((elapsed.as_millis() / STEP.as_millis()) % DOTS as u128) as usize
}

/// Opacity of dot `i` when `head` is the bright one: a fading tail behind the head.
pub(crate) fn dot_alpha(i: usize, head: usize) -> f32 {
    let behind = (head + DOTS - i) % DOTS;
    1.0 - behind as f32 * (0.8 / (DOTS - 1) as f32)
}

/// When the ring next needs a frame: the start of the next step.
pub(crate) fn next_frame_at(started: Instant, now: Instant) -> Instant {
    let elapsed = now.saturating_duration_since(started);
    let step = STEP.as_millis();
    let next = (elapsed.as_millis() / step + 1) * step;
    started + Duration::from_millis(next as u64)
}

/// A self-update step the user started (「확인」·「업데이트 확인」, or the install it led to) is
/// running. The scheduled background check/install (`*_is_auto`) only updates its status line:
/// nobody is waiting on it, so it gets no spinner.
pub(crate) fn user_update_running(su: &SelfUpdateUi) -> bool {
    match su.stage {
        UpdateStage::Checking => !su.check_is_auto,
        _ if su.is_installing() => !su.install_is_auto,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy)]
struct SpinnerState {
    started: Option<Instant>,
    now: Option<Instant>,
}

/// The rotating ring. Use [`spinner`] to build one.
pub struct Spinner {
    size: f32,
    color: Color,
}

/// A rotating ring `size` px wide in `color`.
pub fn spinner(size: f32, color: Color) -> Spinner {
    Spinner { size, color }
}

impl<M, R> Widget<M, iced::Theme, R> for Spinner
where
    R: renderer::Renderer,
{
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(self.size), Length::Fixed(self.size))
    }

    fn layout(&mut self, _tree: &mut Tree, _renderer: &R, limits: &layout::Limits) -> layout::Node {
        layout::Node::new(limits.resolve(self.size, self.size, Size::new(self.size, self.size)))
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<SpinnerState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(SpinnerState { started: None, now: None })
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _renderer: &R,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        _viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let st = tree.state.downcast_mut::<SpinnerState>();
            let started = *st.started.get_or_insert(*now);
            st.now = Some(*now);
            shell.request_redraw_at(next_frame_at(started, *now));
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut R,
        _theme: &iced::Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let st = tree.state.downcast_ref::<SpinnerState>();
        let head = match (st.started, st.now) {
            (Some(s), Some(n)) => head_dot(n.saturating_duration_since(s)),
            _ => 0,
        };
        let b = layout.bounds();
        let dot = (self.size * 0.24).max(2.0);
        let radius = (self.size - dot) / 2.0;
        let (cx, cy) = (b.center_x(), b.center_y());
        for i in 0..DOTS {
            let angle = i as f32 * std::f32::consts::TAU / DOTS as f32 - std::f32::consts::FRAC_PI_2;
            let x = cx + radius * angle.cos() - dot / 2.0;
            let y = cy + radius * angle.sin() - dot / 2.0;
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle { x, y, width: dot, height: dot },
                    border: Border { radius: (dot / 2.0).into(), ..Border::default() },
                    ..renderer::Quad::default()
                },
                Background::Color(Color { a: self.color.a * dot_alpha(i, head), ..self.color }),
            );
        }
    }
}

impl<'a, M: 'a, R> From<Spinner> for Element<'a, M, iced::Theme, R>
where
    R: renderer::Renderer + 'a,
{
    fn from(s: Spinner) -> Self {
        Element::new(s)
    }
}

/// Ring + label in one line, muted text: for a status line inside a card.
pub fn inline<'a, M: 'a, R>(mode: AppThemeMode, label: impl text::IntoFragment<'a>, size: u32) -> Element<'a, M, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    row![
        spinner(size as f32, p.accent),
        text(label).size(size).color(p.accent).wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(6)
    .align_y(Alignment::Center)
    .into()
}

/// Ring + label in the accent badge: the "지금 이 작업 중" strip.
pub fn strip<'a, M: 'a, R>(mode: AppThemeMode, label: impl text::IntoFragment<'a>, size: u32) -> Element<'a, M, iced::Theme, R>
where
    R: iced::advanced::text::Renderer + 'a,
{
    let p = theme::palette(mode);
    container(inline(mode, label, size))
        .width(Length::Fill)
        .padding([6, 12])
        .style(theme::badge_style(p.accent_soft, p.accent))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::advanced::clipboard;
    use iced::Point;

    #[test]
    fn head_walks_every_dot_and_wraps() {
        let seen: Vec<usize> = (0..DOTS as u32 + 1).map(|k| head_dot(STEP * k)).collect();
        assert_eq!(seen, vec![0, 1, 2, 3, 4, 5, 6, 7, 0]);
        assert_eq!(head_dot(STEP / 2), 0);
    }

    #[test]
    fn head_is_brightest_and_tail_fades() {
        assert_eq!(dot_alpha(3, 3), 1.0);
        assert!(dot_alpha(2, 3) > dot_alpha(1, 3));
        assert!(dot_alpha(4, 3) < dot_alpha(2, 3), "the dot after the head is the dimmest");
        assert!((0..DOTS).all(|i| dot_alpha(i, 0) >= 0.2 - f32::EPSILON));
    }

    #[test]
    fn only_a_user_started_update_step_spins() {
        let mut su = SelfUpdateUi::default();
        assert!(!user_update_running(&su), "idle");
        su.stage = UpdateStage::Checking;
        assert!(user_update_running(&su), "manual check");
        su.check_is_auto = true;
        assert!(!user_update_running(&su), "scheduled check");
        for stage in [
            UpdateStage::Downloading { version: "2.0.36".into(), received: 10, total: Some(100) },
            UpdateStage::Verifying { version: "2.0.36".into() },
            UpdateStage::Applying { version: "2.0.36".into() },
        ] {
            su.stage = stage;
            su.install_is_auto = false;
            assert!(user_update_running(&su), "manual install {:?}", su.stage);
            su.install_is_auto = true;
            assert!(!user_update_running(&su), "background install {:?}", su.stage);
        }
        su.install_is_auto = false;
        for done in [
            UpdateStage::Ready { version: "2.0.36".into() },
            UpdateStage::UpToDate { latest: "2.0.35".into() },
            UpdateStage::Available { version: "2.0.36".into() },
            UpdateStage::Failed {
                version: None,
                kind: teamproxy_core::updater::UpdateFailureKind::Network,
                message: "x".into(),
            },
        ] {
            su.stage = done;
            assert!(!user_update_running(&su), "finished {:?}", su.stage);
        }
    }

    #[test]
    fn next_frame_is_the_next_step_boundary() {
        let t0 = Instant::now();
        assert_eq!(next_frame_at(t0, t0), t0 + STEP);
        assert_eq!(next_frame_at(t0, t0 + STEP / 3), t0 + STEP);
        assert_eq!(next_frame_at(t0, t0 + STEP), t0 + STEP * 2);
    }

    /// The ring keeps asking for frames by itself on every redraw, so it spins without any
    /// app subscription, and ignores every other event.
    #[test]
    fn ring_requests_its_own_next_frame_on_redraw() {
        let mut el: Element<'_, (), iced::Theme, ()> = spinner(14.0, Color::BLACK).into();
        let mut tree = Tree::new(el.as_widget());
        let node = el
            .as_widget_mut()
            .layout(&mut tree, &(), &layout::Limits::new(Size::ZERO, Size::new(100.0, 100.0)));
        assert_eq!(node.size(), Size::new(14.0, 14.0));
        let t0 = Instant::now();
        let mut send = |tree: &mut Tree, ev: Event| {
            let mut msgs = Vec::new();
            let mut shell = Shell::new(&mut msgs);
            el.as_widget_mut().update(
                tree,
                &ev,
                Layout::new(&node),
                mouse::Cursor::Available(Point::ORIGIN),
                &(),
                &mut clipboard::Null,
                &mut shell,
                &Rectangle::with_size(Size::new(100.0, 100.0)),
            );
            let request = shell.redraw_request();
            assert!(msgs.is_empty());
            request
        };
        let other = Event::Mouse(mouse::Event::CursorMoved { position: Point::ORIGIN });
        assert_eq!(send(&mut tree, other), window::RedrawRequest::Wait);
        let first = send(&mut tree, Event::Window(window::Event::RedrawRequested(t0)));
        assert_eq!(first, window::RedrawRequest::At(t0 + STEP));
        let later = send(&mut tree, Event::Window(window::Event::RedrawRequested(t0 + STEP * 3)));
        assert_eq!(later, window::RedrawRequest::At(t0 + STEP * 4));
        let st = tree.state.downcast_ref::<SpinnerState>();
        assert_eq!(st.started, Some(t0), "the ring's clock starts at its first frame");
    }
}
