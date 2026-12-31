use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, Focusable, GlobalElementId, InspectorElementId, KeyBinding,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point,
    ShapedLine, SharedString, Style, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window,
    actions, div, fill, point, prelude::*, px, relative, rgb, rgba, size,
};
use unicode_segmentation::UnicodeSegmentation as _;

actions!(
    zed_web_text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        Copy,
        Cut,
        Paste,
    ]
);

const KEY_CONTEXT: &str = "TextInput";

pub fn bind_keys(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, context),
        KeyBinding::new("delete", Delete, context),
        KeyBinding::new("left", Left, context),
        KeyBinding::new("right", Right, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        KeyBinding::new("home", Home, context),
        KeyBinding::new("end", End, context),
        KeyBinding::new("cmd-a", SelectAll, context),
        KeyBinding::new("ctrl-a", SelectAll, context),
        KeyBinding::new("cmd-c", Copy, context),
        KeyBinding::new("ctrl-c", Copy, context),
        KeyBinding::new("cmd-x", Cut, context),
        KeyBinding::new("ctrl-x", Cut, context),
        KeyBinding::new("cmd-v", Paste, context),
        KeyBinding::new("ctrl-v", Paste, context),
    ]);
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
}

impl TextInput {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: SharedString::default(),
            placeholder: placeholder.into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
        }
    }

    pub fn content(&self) -> &SharedString {
        &self.content
    }

    pub fn selected_range_utf16(&self) -> Range<usize> {
        self.range_to_utf16(&self.selected_range)
    }

    /// The active IME composition, as its UTF-16 range and text.
    pub fn composition(&self) -> Option<(Range<usize>, &str)> {
        let range = self.marked_range.as_ref()?;
        let text = self.content.get(range.clone())?;
        Some((self.range_to_utf16(range), text))
    }

    /// Browsers also report the keys that drive an IME composition as key events. Acting on them
    /// would edit the text a second time, so they are left to the composition events.
    fn defer_to_composition(&self, cx: &mut App) -> bool {
        let is_composing = self.marked_range.is_some();
        if is_composing {
            cx.propagate();
        }
        is_composing
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        let offset = if self.selected_range.is_empty() {
            self.previous_boundary(self.cursor_offset())
        } else {
            self.selected_range.start
        };
        self.move_to(offset, window, cx);
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        let offset = if self.selected_range.is_empty() {
            self.next_boundary(self.cursor_offset())
        } else {
            self.selected_range.end
        };
        self.move_to(offset, window, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        self.move_to(0, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        self.move_to(self.content.len(), window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn paste_from_clipboard(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        match cx.read_from_clipboard() {
            Some(item) => self.paste(item, window, cx),
            // Browsers have no synchronous clipboard read. Leaving the keystroke unhandled lets
            // the browser fire its `paste` event, which arrives through `EntityInputHandler`.
            None => cx.propagate(),
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        window.request_virtual_keyboard();
        let offset = self.index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.select_to(offset, window, cx);
        } else {
            self.move_to(offset, window, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn selected_text(&self) -> Option<String> {
        self.content
            .get(self.selected_range.clone())
            .filter(|text| !text.is_empty())
            .map(ToString::to_string)
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.selection_moved(window, cx);
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        let anchor = if self.selection_reversed {
            self.selected_range.end
        } else {
            self.selected_range.start
        };
        self.selection_reversed = offset < anchor;
        self.selected_range = offset.min(anchor)..offset.max(anchor);
        self.selection_moved(window, cx);
    }

    fn selection_moved(&mut self, window: &Window, cx: &mut Context<Self>) {
        // Moving the caret away ends a composition, keeping its text. The web platform relies on
        // the mark being gone to avoid committing the same text again at the new caret.
        self.marked_range = None;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let (Some(bounds), Some(line)) = (&self.last_bounds, &self.last_layout) else {
            return 0;
        };
        // The laid out line is the placeholder while the input is empty.
        if self.content.is_empty() {
            return 0;
        }
        line.closest_index_for_x(position.x - bounds.left())
            .min(self.content.len())
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(index, _)| (index < offset).then_some(index))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(index, _)| (index > offset).then_some(index))
            .unwrap_or(self.content.len())
    }

    fn offset_from_utf16(&self, offset_utf16: usize) -> usize {
        let mut utf16_count = 0;
        for (index, character) in self.content.char_indices() {
            if utf16_count >= offset_utf16 {
                return index;
            }
            utf16_count += character.len_utf16();
        }
        self.content.len()
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        self.content
            .char_indices()
            .take_while(|(index, _)| *index < offset)
            .map(|(_, character)| character.len_utf16())
            .sum()
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        let start = self.offset_from_utf16(range_utf16.start);
        let end = self.offset_from_utf16(range_utf16.end);
        start..end.max(start)
    }

    /// Replaces the given range, else the composition, else the selection. Returns the range that
    /// the new text occupies.
    fn splice(&mut self, range_utf16: Option<Range<usize>>, new_text: &str) -> Range<usize> {
        let range = range_utf16
            .map(|range_utf16| self.range_from_utf16(&range_utf16))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        // `shape_line` rejects newlines. Replacing them one for one keeps the caller's UTF-16
        // offsets into `new_text` valid.
        let new_text = new_text.replace(['\n', '\r'], " ");
        let inserted_range = range.start..range.start + new_text.len();

        let mut content = self.content.to_string();
        content.replace_range(range, &new_text);
        self.content = content.into();
        self.selected_range = inserted_range.end..inserted_range.end;
        self.selection_reversed = false;
        inserted_range
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        adjusted_range.replace(self.range_to_utf16(&range));
        self.content.get(range).map(ToString::to_string)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.selected_range_utf16(),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.splice(range_utf16, new_text);
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let inserted_range = self.splice(range_utf16, new_text);
        if let Some(selected_range_utf16) = new_selected_range_utf16 {
            let inserted_range_utf16 = self.range_to_utf16(&inserted_range);
            let to_content_offset =
                |offset: usize| (inserted_range_utf16.start + offset).min(inserted_range_utf16.end);
            self.selected_range = self.range_from_utf16(
                &(to_content_offset(selected_range_utf16.start)
                    ..to_content_offset(selected_range_utf16.end)),
            );
        }
        self.marked_range = (!inserted_range.is_empty()).then_some(inserted_range);
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let line = self
            .last_layout
            .as_ref()
            .filter(|line| line.text == self.content)?;
        let range = self.range_from_utf16(&range_utf16);
        Some(range_bounds(line, &range, element_bounds))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, element_bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let position = self.last_bounds?.localize(&point)?;
        let line = self
            .last_layout
            .as_ref()
            .filter(|line| line.text == self.content)?;
        Some(self.offset_to_utf16(line.closest_index_for_x(position.x)))
    }
}

fn range_bounds(
    line: &ShapedLine,
    range: &Range<usize>,
    line_bounds: Bounds<Pixels>,
) -> Bounds<Pixels> {
    Bounds::from_corners(
        point(
            line_bounds.left() + line.x_for_index(range.start),
            line_bounds.top(),
        ),
        point(
            line_bounds.left() + line.x_for_index(range.end),
            line_bounds.bottom(),
        ),
    )
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_focused = self.focus_handle.is_focused(window);
        div()
            .id("text-input")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste_from_clipboard))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .w_full()
            .overflow_hidden()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(rgb(if is_focused { 0x74ade8 } else { 0x464b57 }))
            .bg(rgb(0x1e2227))
            .text_size(px(20.))
            .line_height(px(28.))
            .child(TextLine { input: cx.entity() })
    }
}

struct TextLine {
    input: Entity<TextInput>,
}

struct TextLinePrepaint {
    line: ShapedLine,
    selection: Option<PaintQuad>,
    cursor: Option<PaintQuad>,
}

impl Element for TextLine {
    type RequestLayoutState = ();
    type PrepaintState = TextLinePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let style = window.text_style();
        let (text, color) = if input.content.is_empty() {
            (input.placeholder.clone(), rgb(0x7d8590).into())
        } else {
            (input.content.clone(), style.color)
        };

        let run = TextRun {
            len: text.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = match &input.marked_range {
            Some(marked_range) => [
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.len(),
                    underline: Some(UnderlineStyle {
                        color: Some(color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: text.len().saturating_sub(marked_range.end),
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect(),
            None => vec![run],
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(text, font_size, &runs, None);

        let selection = (!input.selected_range.is_empty()).then(|| {
            fill(
                range_bounds(&line, &input.selected_range, bounds),
                rgba(0x74ade850),
            )
        });
        let cursor = (selection.is_none() && input.focus_handle.is_focused(window)).then(|| {
            let cursor_x = line.x_for_index(input.cursor_offset());
            fill(
                Bounds::new(
                    point(bounds.left() + cursor_x, bounds.top()),
                    size(px(2.), bounds.size.height),
                ),
                rgb(0x74ade8),
            )
        });
        TextLinePrepaint {
            line,
            selection,
            cursor,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );

        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        let line = std::mem::take(&mut prepaint.line);
        if let Err(error) = line.paint(
            bounds.origin,
            window.line_height(),
            TextAlign::Left,
            None,
            window,
            cx,
        ) {
            log::error!("failed to paint text input: {error:#}");
        }
        if let Some(cursor) = prepaint.cursor.take() {
            window.paint_quad(cursor);
        }

        self.input.update(cx, |input, _| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    fn build_input(cx: &mut TestAppContext) -> (Entity<TextInput>, &mut VisualTestContext) {
        cx.update(bind_keys);
        let (input, cx) = cx.add_window_view(|window, cx| {
            let input = TextInput::new("Type here", cx);
            window.focus(&input.focus_handle, cx);
            input
        });
        cx.run_until_parked();
        (input, cx)
    }

    fn insert(input: &Entity<TextInput>, text: &str, cx: &mut VisualTestContext) {
        input.update_in(cx, |input, window, cx| {
            input.replace_text_in_range(None, text, window, cx)
        });
    }

    fn compose(input: &Entity<TextInput>, text: &str, cx: &mut VisualTestContext) {
        input.update_in(cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(None, text, None, window, cx)
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn test_korean_composition_replaces_marked_text(cx: &mut TestAppContext) {
        let (input, cx) = build_input(cx);
        insert(&input, "🙂 ", cx);
        for text in ["ㅎ", "하", "한"] {
            compose(&input, text, cx);
        }
        input.read_with(cx, |input, _| {
            assert_eq!(input.content(), "🙂 한");
            assert_eq!(input.composition(), Some((3..4, "한")));
            assert_eq!(input.selected_range_utf16(), 4..4);
        });

        insert(&input, "한", cx);
        input.read_with(cx, |input, _| {
            assert_eq!(input.content(), "🙂 한");
            assert_eq!(input.composition(), None);
        });
    }

    #[gpui::test]
    fn test_editing_keys_are_left_to_active_composition(cx: &mut TestAppContext) {
        let (input, cx) = build_input(cx);
        compose(&input, "한", cx);
        cx.simulate_keystrokes("backspace left delete");
        input.read_with(cx, |input, _| {
            assert_eq!(input.content(), "한");
            assert_eq!(input.composition(), Some((0..1, "한")));
        });
    }

    #[gpui::test]
    fn test_moving_caret_ends_composition_and_keeps_text(cx: &mut TestAppContext) {
        let (input, cx) = build_input(cx);
        compose(&input, "한", cx);
        input.update_in(cx, |input, window, cx| input.move_to(0, window, cx));
        input.read_with(cx, |input, _| {
            assert_eq!(input.content(), "한");
            assert_eq!(input.composition(), None);
        });
    }

    #[gpui::test]
    fn test_marked_selection_is_relative_to_inserted_text(cx: &mut TestAppContext) {
        let (input, cx) = build_input(cx);
        insert(&input, "A🙂Z", cx);
        input.update_in(cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(Some(1..3), "é🙂", Some(1..9), window, cx);
            assert_eq!(input.content(), "Aé🙂Z");
            assert_eq!(input.composition(), Some((1..4, "é🙂")));
            assert_eq!(input.selected_range_utf16(), 2..4);

            input.replace_and_mark_text_in_range(None, "", None, window, cx);
            assert_eq!(input.content(), "AZ");
            assert_eq!(input.composition(), None);
        });
    }

    #[gpui::test]
    fn test_editing_keys(cx: &mut TestAppContext) {
        let (input, cx) = build_input(cx);
        cx.simulate_keystrokes("backspace delete left right");
        insert(&input, "a👨‍👩‍👧한b", cx);

        cx.simulate_keystrokes("left backspace backspace");
        input.read_with(cx, |input, _| assert_eq!(input.content(), "ab"));

        cx.simulate_keystrokes("home delete end shift-left shift-right shift-left");
        input.read_with(cx, |input, _| {
            assert_eq!(input.content(), "b");
            assert_eq!(input.selected_range_utf16(), 0..1);
            assert!(input.selection_reversed);
        });

        cx.simulate_keystrokes("shift-right shift-right");
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range_utf16(), 1..1);
            assert!(!input.selection_reversed);
        });
    }

    #[gpui::test]
    fn test_clipboard(cx: &mut TestAppContext) {
        let (input, cx) = build_input(cx);
        insert(&input, "한글", cx);
        cx.simulate_keystrokes("cmd-a cmd-x");
        input.read_with(cx, |input, _| assert_eq!(input.content(), ""));
        cx.simulate_keystrokes("cmd-v ctrl-a ctrl-c end ctrl-v");
        input.read_with(cx, |input, _| assert_eq!(input.content(), "한글한글"));

        cx.write_to_clipboard(ClipboardItem::new_string("one\r\ntwo".into()));
        cx.simulate_keystrokes("cmd-a cmd-v");
        input.read_with(cx, |input, _| assert_eq!(input.content(), "one  two"));
    }
}
