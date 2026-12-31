use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, Font, GlobalElementId, Hsla,
    InspectorElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, Pixels, Point, ScrollEvent, ShapedLine, SharedString, Style,
    TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill, point,
    prelude::*, px, relative, rgb, rgba, size,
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
        Up,
        Down,
        SelectUp,
        SelectDown,
        PageUp,
        PageDown,
        SelectAll,
        InsertNewline,
        InsertTab,
        Home,
        End,
        Copy,
        Cut,
        Paste,
    ]
);

const KEY_CONTEXT: &str = "TextInput";
const MULTI_LINE_KEY_CONTEXT: &str = "TextInput multi_line";
const TAB: &str = "    ";
const GUTTER_PADDING: Pixels = px(12.);
const CURSOR_WIDTH: Pixels = px(2.);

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
    let context = Some("TextInput && multi_line");
    cx.bind_keys([
        KeyBinding::new("up", Up, context),
        KeyBinding::new("down", Down, context),
        KeyBinding::new("shift-up", SelectUp, context),
        KeyBinding::new("shift-down", SelectDown, context),
        KeyBinding::new("pageup", PageUp, context),
        KeyBinding::new("pagedown", PageDown, context),
        KeyBinding::new("enter", InsertNewline, context),
        KeyBinding::new("shift-enter", InsertNewline, context),
        KeyBinding::new("tab", InsertTab, context),
    ]);
}

/// Emitted when the user replaces a UTF-8 byte range of the content.
pub struct TextEdited {
    pub range: Range<usize>,
    pub new_text: String,
}

/// A text field, or a scrollable text editor with line numbers if it is multi-line.
pub struct TextInput {
    focus_handle: FocusHandle,
    is_multi_line: bool,
    content: SharedString,
    /// Where each line of the content starts. Never empty.
    line_starts: Vec<usize>,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<TextLayout>,
    is_selecting: bool,
    /// The distance that the content is scrolled by, which is never negative.
    scroll_offset: Point<Pixels>,
    should_scroll_to_cursor: bool,
    /// The column that moving up and down returns to after passing through shorter lines.
    goal_column: Option<usize>,
}

impl TextInput {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            is_multi_line: false,
            content: SharedString::default(),
            line_starts: vec![0],
            placeholder: placeholder.into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            is_selecting: false,
            scroll_offset: Point::default(),
            should_scroll_to_cursor: false,
            goal_column: None,
        }
    }

    pub fn multi_line(content: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        let mut this = Self::new("", cx);
        this.is_multi_line = true;
        this.set_content(content.into());
        this
    }

    fn set_content(&mut self, content: SharedString) {
        self.line_starts = std::iter::once(0)
            .chain(content.match_indices('\n').map(|(index, _)| index + 1))
            .collect();
        self.content = content;
    }

    /// Makes an edit that didn't come from the user, keeping the selection on the same text.
    pub fn apply_external_edit(
        &mut self,
        range: Range<usize>,
        new_text: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.content.get(range.clone()).is_none() {
            log::error!("ignoring an edit of the invalid range {range:?}");
            return;
        }
        let mut content = self.content.to_string();
        content.replace_range(range.clone(), new_text);
        self.set_content(content.into());

        let adjust = |offset: usize| {
            if offset <= range.start {
                offset
            } else if offset >= range.end {
                offset - range.len() + new_text.len()
            } else {
                range.start + new_text.len()
            }
        };
        self.selected_range = adjust(self.selected_range.start)..adjust(self.selected_range.end);
        self.marked_range = self
            .marked_range
            .take()
            .filter(|marked_range| {
                marked_range.end <= range.start || marked_range.start >= range.end
            })
            .map(|marked_range| adjust(marked_range.start)..adjust(marked_range.end));
        self.goal_column = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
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
        let row = self.row_for_offset(self.cursor_offset());
        self.move_to(self.row_range(row).start, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        let row = self.row_for_offset(self.cursor_offset());
        self.move_to(self.row_range(row).end, window, cx);
    }

    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(-1, false, window, cx);
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(1, false, window, cx);
    }

    fn select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(-1, true, window, cx);
    }

    fn select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(1, true, window, cx);
    }

    fn page_up(&mut self, _: &PageUp, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(-self.page_row_count(), false, window, cx);
    }

    fn page_down(&mut self, _: &PageDown, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(self.page_row_count(), false, window, cx);
    }

    fn page_row_count(&self) -> isize {
        self.last_layout.as_ref().map_or(1, |layout| {
            layout.rows.len().saturating_sub(2).max(1) as isize
        })
    }

    fn move_vertically(
        &mut self,
        row_delta: isize,
        is_selecting: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.defer_to_composition(cx) {
            return;
        }
        let cursor = self.cursor_offset();
        let row = self.row_for_offset(cursor);
        let text_before_cursor = self.content.get(self.row_range(row).start..cursor);
        let column = self
            .goal_column
            .unwrap_or_else(|| text_before_cursor.map_or(0, |text| text.graphemes(true).count()));
        let offset = match row.checked_add_signed(row_delta) {
            None => 0,
            Some(target_row) if target_row >= self.line_starts.len() && row_delta == 1 => {
                self.content.len()
            }
            Some(target_row) => {
                let range = self.row_range(target_row.min(self.line_starts.len() - 1));
                self.content
                    .get(range.clone())
                    .and_then(|text| text.grapheme_indices(true).nth(column))
                    .map_or(range.end, |(index, _)| range.start + index)
            }
        };
        if is_selecting {
            self.select_to(offset, window, cx);
        } else {
            self.move_to(offset, window, cx);
        }
        self.goal_column = Some(column);
    }

    fn insert_newline(&mut self, _: &InsertNewline, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        self.replace_text_in_range(None, "\n", window, cx);
    }

    fn insert_tab(&mut self, _: &InsertTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.defer_to_composition(cx) {
            return;
        }
        self.replace_text_in_range(None, TAB, window, cx);
    }

    fn row_for_offset(&self, offset: usize) -> usize {
        self.line_starts
            .partition_point(|line_start| *line_start <= offset)
            .saturating_sub(1)
    }

    /// The range of a line's text, without its line break.
    fn row_range(&self, row: usize) -> Range<usize> {
        let start = self
            .line_starts
            .get(row)
            .copied()
            .unwrap_or(self.content.len());
        let end = self
            .line_starts
            .get(row + 1)
            .map_or(self.content.len(), |next_start| next_start - 1);
        start..end
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_multi_line {
            return;
        }
        let delta = event.delta.pixel_delta(window.line_height());
        // The next layout limits this to the size of the content.
        self.scroll_offset = point(
            (self.scroll_offset.x - delta.x).max(Pixels::ZERO),
            (self.scroll_offset.y - delta.y).max(Pixels::ZERO),
        );
        self.should_scroll_to_cursor = false;
        cx.stop_propagation();
        cx.notify();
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
        self.goal_column = None;
        self.should_scroll_to_cursor = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let Some(layout) = &self.last_layout else {
            return 0;
        };
        // The placeholder may be laid out, which is longer than the empty content.
        let offset = layout.offset_for_position(position).min(self.content.len());
        self.content.floor_char_boundary(offset)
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
    fn splice(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        cx: &mut Context<Self>,
    ) -> Range<usize> {
        let range = range_utf16
            .map(|range_utf16| self.range_from_utf16(&range_utf16))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let new_text = if self.is_multi_line {
            new_text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            // `shape_line` rejects newlines. Replacing them one for one keeps the caller's UTF-16
            // offsets into `new_text` valid.
            new_text.replace(['\n', '\r'], " ")
        };
        let inserted_range = range.start..range.start + new_text.len();

        let mut content = self.content.to_string();
        content.replace_range(range.clone(), &new_text);
        self.set_content(content.into());
        cx.emit(TextEdited { range, new_text });
        self.selected_range = inserted_range.end..inserted_range.end;
        self.selection_reversed = false;
        self.goal_column = None;
        self.should_scroll_to_cursor = true;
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
        self.splice(range_utf16, new_text, cx);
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
        let inserted_range = self.splice(range_utf16, new_text, cx);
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
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        self.current_layout()?.bounds_for_range(&range).next()
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        self.current_layout()
            .map(|layout| layout.bounds_for_range(&range).collect())
            .unwrap_or_default()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.current_layout()?;
        layout
            .bounds
            .contains(&point)
            .then(|| self.offset_to_utf16(layout.offset_for_position(point)))
    }
}

/// The lines that were visible in the last frame.
struct TextLayout {
    /// What was laid out, which is not the content while the placeholder shows.
    text: SharedString,
    bounds: Bounds<Pixels>,
    /// Where the first line of the text starts, which scrolling can move out of the bounds.
    origin: Point<Pixels>,
    line_height: Pixels,
    first_row: usize,
    rows: Vec<LaidOutRow>,
    line_numbers: Vec<ShapedLine>,
    text_left: Pixels,
}

struct LaidOutRow {
    range: Range<usize>,
    text: SharedString,
    line: ShapedLine,
}

impl LaidOutRow {
    /// Fonts have no glyph for tabs, so they are drawn as spaces.
    fn new(
        content: &SharedString,
        range: Range<usize>,
        marked_range: Option<&Range<usize>>,
        font: Font,
        font_size: Pixels,
        color: Hsla,
        window: &Window,
    ) -> Self {
        let text = SharedString::from(content.get(range.clone()).unwrap_or_default().to_string());
        let displayed_text = SharedString::from(text.replace('\t', TAB));
        let marked_range = marked_range.map_or(0..0, |marked_range| {
            let to_index = |offset: usize| {
                display_index(&text, offset.clamp(range.start, range.end) - range.start)
            };
            to_index(marked_range.start)..to_index(marked_range.end)
        });
        let run = TextRun {
            len: marked_range.start,
            font,
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = [
            run.clone(),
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
                len: displayed_text.len() - marked_range.end,
                ..run
            },
        ]
        .into_iter()
        .filter(|run| run.len > 0)
        .collect::<Vec<_>>();
        let line = window
            .text_system()
            .shape_line(displayed_text, font_size, &runs, None);
        Self { range, text, line }
    }

    fn x_for_offset(&self, offset: usize) -> Pixels {
        let offset = offset.clamp(self.range.start, self.range.end);
        self.line
            .x_for_index(display_index(&self.text, offset - self.range.start))
    }

    fn offset_for_x(&self, x: Pixels) -> usize {
        let target_index = self.line.closest_index_for_x(x);
        let mut index = 0;
        for (offset, character) in self.text.char_indices() {
            let next_index = index + displayed_len(character);
            // Within a tab, the nearer side wins.
            if target_index < next_index && target_index - index <= next_index - target_index {
                return self.range.start + offset;
            }
            index = next_index;
        }
        self.range.end
    }
}

fn displayed_len(character: char) -> usize {
    if character == '\t' {
        TAB.len()
    } else {
        character.len_utf8()
    }
}

fn display_index(text: &str, offset: usize) -> usize {
    text.chars()
        .scan(0, |start, character| {
            let character_start = *start;
            *start += character.len_utf8();
            Some((character_start, character))
        })
        .take_while(|(start, _)| *start < offset)
        .map(|(_, character)| displayed_len(character))
        .sum()
}

impl TextLayout {
    fn offset_for_position(&self, position: Point<Pixels>) -> usize {
        let row = ((position.y - self.origin.y) / self.line_height).max(0.) as usize;
        let index = row
            .saturating_sub(self.first_row)
            .min(self.rows.len().saturating_sub(1));
        self.rows
            .get(index)
            .map_or(0, |row| row.offset_for_x(position.x - self.origin.x))
    }

    /// The bounds of the range on each visible line that it touches.
    fn bounds_for_range(&self, range: &Range<usize>) -> impl Iterator<Item = Bounds<Pixels>> {
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| range.start <= row.range.end && range.end >= row.range.start)
            .map(|(index, row)| {
                let top = self.row_top(index);
                Bounds::from_corners(
                    point(self.origin.x + row.x_for_offset(range.start), top),
                    point(
                        self.origin.x + row.x_for_offset(range.end),
                        top + self.line_height,
                    ),
                )
            })
    }

    /// The top of the visible line at `index`.
    fn row_top(&self, index: usize) -> Pixels {
        self.origin.y + self.line_height * (self.first_row + index) as f32
    }
}

impl TextInput {
    /// The last layout, unless the content has changed since.
    fn current_layout(&self) -> Option<&TextLayout> {
        self.last_layout
            .as_ref()
            .filter(|layout| layout.text == self.content)
    }

    fn layout(&mut self, bounds: Bounds<Pixels>, window: &Window) -> TextLayout {
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let row_count = self.line_starts.len();
        let line_number = |row: usize, color| {
            let text = SharedString::from((row + 1).to_string());
            let run = TextRun {
                len: text.len(),
                font: style.font(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            window
                .text_system()
                .shape_line(text, font_size, &[run], None)
        };

        let muted_color = rgb(0x7d8590).into();
        let gutter_width = if self.is_multi_line {
            // Leaves room for the widest line number, which is assumed to be the last one.
            line_number(row_count - 1, muted_color).width() + GUTTER_PADDING * 2.
        } else {
            Pixels::ZERO
        };
        let text_width = (bounds.size.width - gutter_width).max(Pixels::ZERO);
        let cursor = self.cursor_offset();
        let cursor_row = self.row_for_offset(cursor);

        if self.should_scroll_to_cursor && self.is_multi_line {
            let cursor_top = line_height * cursor_row as f32;
            self.scroll_offset.y = self
                .scroll_offset
                .y
                .max(cursor_top + line_height - bounds.size.height)
                .min(cursor_top);
        }
        let maximum_scroll = line_height * row_count as f32 - bounds.size.height;
        self.scroll_offset.y = self.scroll_offset.y.min(maximum_scroll).max(Pixels::ZERO);

        let first_row = (self.scroll_offset.y / line_height) as usize;
        let last_row = ((self.scroll_offset.y + bounds.size.height) / line_height).ceil() as usize;
        let visible_rows = first_row..last_row.clamp(first_row, row_count);
        let (text, color) = if self.content.is_empty() {
            (self.placeholder.clone(), muted_color)
        } else {
            (self.content.clone(), style.color)
        };
        let rows = visible_rows
            .clone()
            .map(|row| {
                let range = if self.content.is_empty() {
                    0..text.len()
                } else {
                    self.row_range(row)
                };
                LaidOutRow::new(
                    &text,
                    range,
                    self.marked_range.as_ref(),
                    style.font(),
                    font_size,
                    color,
                    window,
                )
            })
            .collect::<Vec<_>>();
        let line_numbers = if self.is_multi_line {
            visible_rows
                .map(|row| line_number(row, muted_color))
                .collect()
        } else {
            Vec::new()
        };

        if self.is_multi_line {
            if self.should_scroll_to_cursor
                && let Some(row) = rows.get(cursor_row.saturating_sub(first_row))
            {
                let cursor_left = row.x_for_offset(cursor);
                self.scroll_offset.x = self
                    .scroll_offset
                    .x
                    .max(cursor_left + CURSOR_WIDTH - text_width)
                    .min(cursor_left);
            }
            let widest_row = rows
                .iter()
                .map(|row| row.line.width())
                .fold(Pixels::ZERO, Pixels::max);
            self.scroll_offset.x = self
                .scroll_offset
                .x
                .min(widest_row + CURSOR_WIDTH - text_width)
                .max(Pixels::ZERO);
        }
        self.should_scroll_to_cursor = false;

        let text_left = bounds.left() + gutter_width;
        TextLayout {
            text,
            bounds,
            origin: point(
                text_left - self.scroll_offset.x,
                bounds.top() - self.scroll_offset.y,
            ),
            line_height,
            first_row,
            rows,
            line_numbers,
            text_left,
        }
    }
}

impl EventEmitter<TextEdited> for TextInput {}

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
            .key_context(if self.is_multi_line {
                MULTI_LINE_KEY_CONTEXT
            } else {
                KEY_CONTEXT
            })
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::insert_newline))
            .on_action(cx.listener(Self::insert_tab))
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
            .on_scroll(cx.listener(Self::on_scroll))
            .w_full()
            .overflow_hidden()
            .bg(rgb(0x1e2227))
            .map(|this| {
                if self.is_multi_line {
                    this.h_full()
                        .font_family("Lilex")
                        .text_size(px(14.))
                        .line_height(px(22.))
                } else {
                    this.p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(if is_focused { 0x74ade8 } else { 0x464b57 }))
                        .text_size(px(20.))
                        .line_height(px(28.))
                }
            })
            .child(TextElement { input: cx.entity() })
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct TextElementPrepaint {
    layout: Option<TextLayout>,
    selection: Vec<PaintQuad>,
    cursor: Option<PaintQuad>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = TextElementPrepaint;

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
        style.size.height = if self.input.read(cx).is_multi_line {
            relative(1.).into()
        } else {
            window.line_height().into()
        };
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
        let layout = self
            .input
            .update(cx, |input, _| input.layout(bounds, window));
        let input = self.input.read(cx);

        let selection = if input.selected_range.is_empty() {
            Vec::new()
        } else {
            layout
                .bounds_for_range(&input.selected_range)
                .map(|mut bounds| {
                    // Keeps selected empty lines visible.
                    bounds.size.width = bounds.size.width.max(CURSOR_WIDTH);
                    fill(bounds, rgba(0x74ade850))
                })
                .collect()
        };
        let cursor = input.cursor_offset();
        let cursor = (selection.is_empty() && input.focus_handle.is_focused(window))
            .then(|| layout.bounds_for_range(&(cursor..cursor)).next())
            .flatten()
            .map(|bounds| {
                fill(
                    Bounds::new(bounds.origin, size(CURSOR_WIDTH, bounds.size.height)),
                    rgb(0x74ade8),
                )
            });
        TextElementPrepaint {
            layout: Some(layout),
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

        let Some(layout) = prepaint.layout.take() else {
            return;
        };
        let paint_line = |line: &ShapedLine, origin, window: &mut Window, cx: &mut App| {
            if let Err(error) = line.paint(
                origin,
                layout.line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            ) {
                log::error!("failed to paint text input: {error:#}");
            }
        };
        for (index, line) in layout.line_numbers.iter().enumerate() {
            let left = layout.text_left - GUTTER_PADDING - line.width();
            paint_line(line, point(left, layout.row_top(index)), window, cx);
        }
        // Text that is scrolled to the left must not cover the line numbers.
        let text_bounds =
            Bounds::from_corners(point(layout.text_left, bounds.top()), bounds.bottom_right());
        let mask = (!layout.line_numbers.is_empty()).then_some(ContentMask {
            bounds: text_bounds,
        });
        window.with_content_mask(mask, |window| {
            for selection in prepaint.selection.drain(..) {
                window.paint_quad(selection);
            }
            for (index, row) in layout.rows.iter().enumerate() {
                let origin = point(layout.origin.x, layout.row_top(index));
                paint_line(&row.line, origin, window, cx);
            }
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        });

        self.input
            .update(cx, |input, _| input.last_layout = Some(layout));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use std::{cell::RefCell, rc::Rc};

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

    fn build_editor<'a>(
        content: &str,
        cx: &'a mut TestAppContext,
    ) -> (Entity<TextInput>, &'a mut VisualTestContext) {
        cx.update(bind_keys);
        let content = content.to_string();
        let (input, cx) = cx.add_window_view(|window, cx| {
            let input = TextInput::multi_line(content, cx);
            window.focus(&input.focus_handle, cx);
            input
        });
        cx.run_until_parked();
        (input, cx)
    }

    #[gpui::test]
    fn test_multi_line_editing_keys(cx: &mut TestAppContext) {
        let (input, cx) = build_editor("first 줄\n\nthird line", cx);
        cx.simulate_keystrokes("end enter tab");
        insert(&input, "x\r\ny", cx);
        input.read_with(cx, |input, _| {
            assert_eq!(input.content(), "first 줄\n    x\ny\n\nthird line");
        });
        cx.simulate_keystrokes("home backspace backspace");
        input.read_with(cx, |input, _| {
            assert_eq!(input.content(), "first 줄\n    y\n\nthird line");
        });
    }

    #[gpui::test]
    fn test_vertical_movement_keeps_column(cx: &mut TestAppContext) {
        let (input, cx) = build_editor("한글 텍스트\n\nabcdef", cx);
        let cursor =
            |cx: &mut VisualTestContext| input.read_with(cx, |input, _| input.cursor_offset());
        let second_line = "한글 텍스트\n".len();
        cx.simulate_keystrokes("right right right right down");
        assert_eq!(cursor(cx), second_line);
        cx.simulate_keystrokes("down");
        assert_eq!(cursor(cx), second_line + 1 + 4);
        cx.simulate_keystrokes("down");
        assert_eq!(cursor(cx), second_line + 1 + 6);
        cx.simulate_keystrokes("up up");
        assert_eq!(cursor(cx), "한글 텍".len());
        cx.simulate_keystrokes("up shift-down");
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range, 0..second_line);
        });
    }

    #[gpui::test]
    fn test_edits_are_reported_as_replacements(cx: &mut TestAppContext) {
        let (input, cx) = build_editor("a\nb", cx);
        let mirror = Rc::new(RefCell::new("a\nb".to_string()));
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&input, {
                let mirror = mirror.clone();
                move |_, edit: &TextEdited, _| {
                    mirror
                        .borrow_mut()
                        .replace_range(edit.range.clone(), &edit.new_text);
                }
            })
        });
        compose(&input, "하", cx);
        compose(&input, "한", cx);
        insert(&input, "한", cx);
        cx.simulate_keystrokes("enter shift-down backspace");
        input.read_with(cx, |input, _| {
            assert_eq!(input.content().as_ref(), mirror.borrow().as_str());
        });
    }

    #[gpui::test]
    fn test_external_edit_keeps_selection_on_same_text(cx: &mut TestAppContext) {
        let (input, cx) = build_editor("one two three", cx);
        input.update_in(cx, |input, window, cx| {
            input.move_to(4, window, cx);
            input.select_to(7, window, cx);
            input.apply_external_edit(0..3, "하나", window, cx);
            assert_eq!(input.content(), "하나 two three");
            assert_eq!(input.selected_text().as_deref(), Some("two"));
            input.apply_external_edit(7..14, "", window, cx);
            assert_eq!(input.content(), "하나 ee");
            assert_eq!(input.selected_range, 7..7);
        });
    }

    #[gpui::test]
    fn test_scrolling_follows_cursor_and_wheel(cx: &mut TestAppContext) {
        let content = (0..500)
            .map(|row| format!("line {row}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (input, cx) = build_editor(&content, cx);
        let visible_rows = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            input.read_with(cx, |input, _| {
                let layout = input.last_layout.as_ref().expect("no layout");
                layout.first_row..layout.first_row + layout.rows.len()
            })
        };
        let initial_rows = visible_rows(cx);
        assert_eq!(initial_rows.start, 0);
        assert!(initial_rows.end < 200, "{initial_rows:?}");

        cx.simulate_keystrokes("pagedown pagedown");
        let cursor_row =
            input.read_with(cx, |input, _| input.row_for_offset(input.cursor_offset()));
        assert!(visible_rows(cx).contains(&cursor_row));

        input.update_in(cx, |input, window, cx| {
            input.on_scroll(
                &ScrollEvent {
                    delta: gpui::ScrollDelta::Lines(point(0., -10_000.)),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        assert_eq!(visible_rows(cx).end, 500);
    }

    #[test]
    fn test_tabs_are_displayed_as_spaces() {
        assert_eq!(display_index("\ta\t한", 0), 0);
        assert_eq!(display_index("\ta\t한", 1), 4);
        assert_eq!(display_index("\ta\t한", 3), 9);
        assert_eq!(display_index("\ta\t한", 6), 12);
    }
}
