//! A `text_input` that keeps an unfinished IME composition when the user leaves the field.
//!
//! iced 0.14 keeps the composing text (e.g. the last Hangul syllable) only inside the input's own
//! state and reports it through `on_input` when the IME commits it. A click outside the field
//! unfocuses the input first, so the commit that arrives afterwards is dropped (on macOS the IME
//! is even told to discard it) and a button pressed by that click — 저장 — acts on the text
//! without the last syllable. This wrapper commits the composing text through the input itself,
//! at its real cursor or selection, before such a click or Enter reaches it.

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{tree, Operation, Tree, Widget};
use iced::advanced::{input_method, overlay, renderer, text, Clipboard, Shell};
use iced::widget::text_input::{self, TextInput};
use iced::{keyboard, mouse, touch, Element, Event, Length, Rectangle, Size, Vector};

pub struct ImeInput<'a, Message, Theme, Renderer> {
    /// Always a [`TextInput`] (see [`ime_input`]): its tree state is read as one.
    input: Element<'a, Message, Theme, Renderer>,
}

/// Wraps `input` so leaving it with a click or Enter keeps the IME composition in its value.
pub fn ime_input<'a, Message, Theme, Renderer>(
    input: TextInput<'a, Message, Theme, Renderer>,
) -> ImeInput<'a, Message, Theme, Renderer>
where
    Message: Clone + 'a,
    Theme: text_input::Catalog + 'a,
    Renderer: text::Renderer + 'a,
{
    ImeInput { input: input.into() }
}

/// `.0`: the composing text the IME showed last while the input had focus. `.1`: what the
/// wrapper committed on its behalf while the field stayed focused (Enter) — the IME's own
/// commit of that same composition follows on some platforms and must not be added again.
#[derive(Default)]
struct Composing(Option<String>, Option<String>);

fn input_focused<Renderer: text::Renderer>(input_tree: &Tree) -> bool {
    input_tree
        .state
        .downcast_ref::<text_input::State<Renderer::Paragraph>>()
        .is_focused()
}

/// Events that end editing: a press outside the field (it unfocuses the input) or Enter (submit).
/// Escape is not one of them: cancelling drops the draft anyway.
fn ends_editing(event: &Event, layout: Layout<'_>, cursor: mouse::Cursor) -> bool {
    match event {
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
        | Event::Touch(touch::Event::FingerPressed { .. }) => !cursor.is_over(layout.bounds()),
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            ..
        }) => true,
        _ => false,
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer> for ImeInput<'_, Message, Theme, Renderer>
where
    Renderer: text::Renderer,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Composing>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Composing::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.input)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.input));
    }

    fn size(&self) -> Size<Length> {
        self.input.as_widget().size()
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        self.input
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.input
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let pending = if input_focused::<Renderer>(&tree.children[0]) && ends_editing(event, layout, cursor) {
            tree.state.downcast_mut::<Composing>().0.take()
        } else {
            None
        };
        if let Some(content) = pending {
            // A separate shell: the input captures its commit, and a captured press would never
            // reach the 저장 button beside it. Only the messages and redraw/layout requests move on.
            let mut messages = Vec::new();
            let mut local = Shell::new(&mut messages);
            // The empty preedit first, as an IME commit does: the input keeps showing its preedit
            // until told otherwise, so a field left open (a rejected name) would draw it twice.
            for ime in [
                input_method::Event::Preedit(String::new(), None),
                input_method::Event::Commit(content.clone()),
            ] {
                self.input.as_widget_mut().update(
                    &mut tree.children[0],
                    &Event::InputMethod(ime),
                    layout,
                    cursor,
                    renderer,
                    clipboard,
                    &mut local,
                    viewport,
                );
            }
            shell.request_redraw_at(local.redraw_request());
            if local.is_layout_invalid() {
                shell.invalidate_layout();
            }
            if local.are_widgets_invalid() {
                shell.invalidate_widgets();
            }
            for message in messages {
                shell.publish(message);
            }
            if input_focused::<Renderer>(&tree.children[0]) {
                tree.state.downcast_mut::<Composing>().1 = Some(content);
            }
        }

        if let Event::InputMethod(ime) = event {
            let flushed = &mut tree.state.downcast_mut::<Composing>().1;
            match ime {
                input_method::Event::Commit(c) if flushed.as_deref() == Some(c.as_str()) => {
                    *flushed = None;
                    return;
                }
                // The IME clearing its preedit before committing keeps the guard.
                input_method::Event::Preedit(c, _) if c.is_empty() => {}
                _ => *flushed = None,
            }
        }

        self.input.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );

        let composing = &mut tree.state.downcast_mut::<Composing>().0;
        if let Event::InputMethod(ime) = event {
            *composing = match ime {
                input_method::Event::Preedit(content, _) if !content.is_empty() => Some(content.clone()),
                _ => None,
            };
        }
        if !input_focused::<Renderer>(&tree.children[0]) {
            *tree.state.downcast_mut::<Composing>() = Composing::default();
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.input
            .as_widget()
            .mouse_interaction(&tree.children[0], layout, cursor, viewport, renderer)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.input
            .as_widget()
            .draw(&tree.children[0], renderer, theme, style, layout, cursor, viewport);
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.input
            .as_widget_mut()
            .overlay(&mut tree.children[0], layout, renderer, viewport, translation)
    }
}

impl<'a, Message, Theme, Renderer> From<ImeInput<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: text::Renderer + 'a,
{
    fn from(input: ImeInput<'a, Message, Theme, Renderer>) -> Self {
        Element::new(input)
    }
}

/// Drives a widget tree without a window: the null renderer `()`, one event at a time, the way
/// the runtime does (diff the kept tree, lay out, update). iced implements `Renderer` for `()`
/// only with debug assertions, hence the extra gate (release test builds skip these tests).
#[cfg(all(test, debug_assertions))]
pub(crate) mod headless {
    use iced::advanced::clipboard;
    use iced::advanced::layout::{self, Layout};
    use iced::advanced::widget::{Operation, Tree};
    use iced::advanced::Shell;
    use iced::{mouse, Element, Event, Point, Rectangle, Size, Theme};

    const WINDOW: Size = Size::new(900.0, 200.0);

    #[derive(Default)]
    pub(crate) struct Ui {
        tree: Option<Tree>,
    }

    impl Ui {
        fn prepare<M>(&mut self, root: &mut Element<'_, M, Theme, ()>) -> (&mut Tree, layout::Node) {
            let tree = self.tree.get_or_insert_with(|| Tree::new(root.as_widget()));
            tree.diff(root.as_widget());
            let node = root
                .as_widget_mut()
                .layout(tree, &(), &layout::Limits::new(Size::ZERO, WINDOW));
            (tree, node)
        }

        /// Bounds of the widget at child-index `path` below `root` (`&[1]`: its second child).
        pub(crate) fn bounds<M>(&mut self, mut root: Element<'_, M, Theme, ()>, path: &[usize]) -> Rectangle {
            let (_, node) = self.prepare(&mut root);
            let mut layout = Layout::new(&node);
            for &i in path {
                layout = layout.children().nth(i).expect("no widget at this path");
            }
            layout.bounds()
        }

        pub(crate) fn operate<M>(&mut self, mut root: Element<'_, M, Theme, ()>, operation: &mut dyn Operation) {
            let (tree, node) = self.prepare(&mut root);
            root.as_widget_mut().operate(tree, Layout::new(&node), &(), operation);
        }

        /// Sends `event` with the pointer at `at` and returns the published messages in order.
        pub(crate) fn send<M>(&mut self, mut root: Element<'_, M, Theme, ()>, event: Event, at: Option<Point>) -> Vec<M> {
            let (tree, node) = self.prepare(&mut root);
            let cursor = at.map_or(mouse::Cursor::Unavailable, mouse::Cursor::Available);
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            root.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                cursor,
                &(),
                &mut clipboard::Null,
                &mut shell,
                &Rectangle::with_size(WINDOW),
            );
            messages
        }

        /// The composing text the window would draw over the field at the next frame: what the
        /// widgets request from the shell on `RedrawRequested` (iced_winit 0.14.1 `request_input_method`
        /// draws it as an overlay unless it is empty).
        pub(crate) fn shown_preedit<M>(&mut self, mut root: Element<'_, M, Theme, ()>) -> Option<String> {
            let (tree, node) = self.prepare(&mut root);
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            let redraw = Event::Window(iced::window::Event::RedrawRequested(iced::time::Instant::now()));
            root.as_widget_mut().update(
                tree,
                &redraw,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &(),
                &mut clipboard::Null,
                &mut shell,
                &Rectangle::with_size(WINDOW),
            );
            match shell.input_method() {
                iced::advanced::InputMethod::Enabled { preedit, .. } => {
                    preedit.as_ref().map(|p| p.content.clone()).filter(|c| !c.is_empty())
                }
                iced::advanced::InputMethod::Disabled => None,
            }
        }
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::headless::Ui;
    use super::*;
    use iced::advanced::widget::operation::{focusable, text_input as ti};
    use iced::widget::{button, row, text, Id};
    use iced::Theme;

    #[derive(Debug, Clone, PartialEq)]
    enum Msg {
        Draft(String),
        Save,
    }

    struct Form {
        draft: String,
        saved: Option<String>,
        id: Id,
        wrapped: bool,
    }

    impl Form {
        fn new(draft: &str, wrapped: bool) -> Self {
            Self {
                draft: draft.to_string(),
                saved: None,
                id: Id::unique(),
                wrapped,
            }
        }

        fn view(&self) -> Element<'_, Msg, Theme, ()> {
            let input = iced::widget::text_input("이름", &self.draft)
                .id(self.id.clone())
                .width(Length::Fixed(220.0))
                .on_input(Msg::Draft)
                .on_submit(Msg::Save);
            let input: Element<'_, Msg, Theme, ()> =
                if self.wrapped { ime_input(input).into() } else { input.into() };
            row![input, button(text("저장")).padding([5, 10]).on_press(Msg::Save)]
                .spacing(6)
                .into()
        }

        fn apply(&mut self, messages: Vec<Msg>) -> Vec<Msg> {
            for m in &messages {
                match m {
                    Msg::Draft(d) => self.draft = d.clone(),
                    Msg::Save => self.saved = Some(self.draft.clone()),
                }
            }
            messages
        }
    }

    fn preedit(s: &str) -> Event {
        Event::InputMethod(input_method::Event::Preedit(s.to_string(), Some(s.len()..s.len())))
    }

    fn commit(s: &str) -> Event {
        Event::InputMethod(input_method::Event::Commit(s.to_string()))
    }

    fn press() -> Event {
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
    }

    fn release() -> Event {
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
    }

    /// Opens the editor the way `StartRenameAccount` does: focus + select all.
    fn open(ui: &mut Ui, form: &Form) {
        ui.operate(form.view(), &mut focusable::focus::<()>(form.id.clone()));
        ui.operate(form.view(), &mut ti::select_all::<()>(form.id.clone()));
    }

    fn type_events(ui: &mut Ui, form: &mut Form, events: Vec<Event>) {
        for e in events {
            let m = ui.send(form.view(), e, None);
            form.apply(m);
        }
    }

    /// Press + release on 저장 (each its own frame, like a real click) → messages in order.
    fn click_save(ui: &mut Ui, form: &mut Form) -> Vec<Msg> {
        let save = ui.bounds(form.view(), &[1]).center();
        let mut out = form.apply(ui.send(form.view(), press(), Some(save)));
        out.extend(form.apply(ui.send(form.view(), release(), Some(save))));
        out
    }

    // Clicking 저장 while composing, Enter, the late IME commit, Escape-cancel and a pool switch
    // are tested through the real dashboard row in `state::tests::ime_rename`.

    #[test]
    fn iced_text_input_alone_drops_the_composing_syllable_on_a_save_click() {
        // The cause, as iced ships it: the press unfocuses the input and the composition is lost.
        let mut ui = Ui::default();
        let mut form = Form::new("claude-1", false);
        open(&mut ui, &form);
        type_events(&mut ui, &mut form, vec![commit("신디홀"), preedit("릭")]);
        assert_eq!(click_save(&mut ui, &mut form), vec![Msg::Save]);
        assert_eq!(form.saved.as_deref(), Some("신디홀"));
    }

    #[test]
    fn nothing_is_added_when_no_composition_is_pending() {
        // Plain typing / a paste (one commit), and a composition the IME already committed
        // (Preedit("") + Commit, as winit sends it): the click only saves.
        for events in [
            vec![commit("lt-1 [cine]")],
            vec![commit("lt-1 [cine"), preedit("]"), preedit(""), commit("]")],
        ] {
            let mut ui = Ui::default();
            let mut form = Form::new("claude-1", true);
            open(&mut ui, &form);
            type_events(&mut ui, &mut form, events);
            assert_eq!(click_save(&mut ui, &mut form), vec![Msg::Save]);
            assert_eq!(form.saved.as_deref(), Some("lt-1 [cine]"));
        }
    }

    #[test]
    fn composition_lands_at_the_cursor_or_replaces_the_selection() {
        // Cursor in the middle: "신|디홀" + 가 → "신가디홀".
        let mut ui = Ui::default();
        let mut form = Form::new("신디홀", true);
        ui.operate(form.view(), &mut focusable::focus::<()>(form.id.clone()));
        ui.operate(form.view(), &mut ti::move_cursor_to::<()>(form.id.clone(), 1));
        type_events(&mut ui, &mut form, vec![preedit("가")]);
        click_save(&mut ui, &mut form);
        assert_eq!(form.saved.as_deref(), Some("신가디홀"));

        // Selection "디홀" replaced by the composition: "신릭".
        let mut ui = Ui::default();
        let mut form = Form::new("신디홀", true);
        ui.operate(form.view(), &mut focusable::focus::<()>(form.id.clone()));
        ui.operate(form.view(), &mut ti::select_range::<()>(form.id.clone(), 1, 3));
        type_events(&mut ui, &mut form, vec![preedit("릭")]);
        click_save(&mut ui, &mut form);
        assert_eq!(form.saved.as_deref(), Some("신릭"));
    }

    #[test]
    fn enter_before_the_ime_commit_never_inserts_the_syllable_twice() {
        // An IME that delivers Enter first and its own commit after: the wrapper already put
        // "릭" in, and the field stays open (e.g. a rejected name), so the real commit is the
        // same syllable again and must not be added twice. A new composition still works.
        let mut ui = Ui::default();
        let mut form = Form::new("", true);
        open(&mut ui, &form);
        let enter = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        type_events(&mut ui, &mut form, vec![commit("신디홀"), preedit("릭"), enter]);
        assert_eq!(form.saved.as_deref(), Some("신디홀릭"));
        assert_eq!(
            ui.shown_preedit(form.view()),
            None,
            "the committed syllable is not drawn again over the still-open field"
        );
        type_events(&mut ui, &mut form, vec![preedit(""), commit("릭")]);
        assert_eq!(form.draft, "신디홀릭");
        type_events(&mut ui, &mut form, vec![preedit("릭"), preedit(""), commit("릭")]);
        assert_eq!(form.draft, "신디홀릭릭", "a later, real composition is not swallowed");
    }

    #[test]
    fn escape_or_a_click_inside_the_field_commits_nothing() {
        // Escape unfocuses the input; the stale composition is never inserted later.
        let mut ui = Ui::default();
        let mut form = Form::new("신디홀", true);
        open(&mut ui, &form);
        ui.operate(form.view(), &mut ti::move_cursor_to_end::<()>(form.id.clone()));
        type_events(&mut ui, &mut form, vec![preedit("릭")]);
        let escape = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        assert!(form.apply(ui.send(form.view(), escape, None)).is_empty());
        ui.operate(form.view(), &mut focusable::focus::<()>(form.id.clone()));
        let out = click_save(&mut ui, &mut form);
        assert_eq!(out, vec![Msg::Save]);
        assert_eq!(form.saved.as_deref(), Some("신디홀"));

        // A press inside the field keeps editing: the IME goes on composing, nothing committed.
        let mut ui = Ui::default();
        let mut form = Form::new("신디홀", true);
        open(&mut ui, &form);
        type_events(&mut ui, &mut form, vec![preedit("릭")]);
        let inside = ui.bounds(form.view(), &[0]).center();
        assert!(form.apply(ui.send(form.view(), press(), Some(inside))).is_empty());
        assert_eq!(form.draft, "신디홀");
    }
}
