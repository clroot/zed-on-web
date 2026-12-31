use gpui::{
    App, ClickEvent, Context, Div, Entity, FocusHandle, Focusable, KeyBinding, MouseButton,
    SharedString, Stateful, Subscription, Window, actions, div, prelude::*, px, rgb,
};

use crate::{
    echo_connection::{ConnectionState, EchoConnection},
    text_input::TextInput,
};

actions!(zed_web, [QuickOpen, Save, SearchProject]);

const KEY_CONTEXT: &str = "ValidationView";
const SAMPLE_LINE_COUNT: usize = 50;
const NARROW_LAYOUT_WIDTH: f32 = 700.;

const BACKGROUND: u32 = 0x282c33;
const PANEL_BACKGROUND: u32 = 0x2f343e;
const BORDER: u32 = 0x464b57;
const TEXT: u32 = 0xdce0e5;
const MUTED_TEXT: u32 = 0xa9afbc;
const SUCCESS: u32 = 0xa1c181;
const WARNING: u32 = 0xdec184;
const ERROR: u32 = 0xd07277;

pub fn bind_keys(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("cmd-p", QuickOpen, context),
        KeyBinding::new("ctrl-p", QuickOpen, context),
        KeyBinding::new("cmd-s", Save, context),
        KeyBinding::new("ctrl-s", Save, context),
        KeyBinding::new("cmd-shift-f", SearchProject, context),
        KeyBinding::new("ctrl-shift-f", SearchProject, context),
    ]);
}

pub struct ValidationView {
    focus_handle: FocusHandle,
    text_input: Entity<TextInput>,
    echo_connection: Entity<EchoConnection>,
    last_shortcut: Option<SharedString>,
    shortcut_count: usize,
    _subscriptions: Vec<Subscription>,
}

impl ValidationView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let text_input = cx.new(|cx| TextInput::new("Type here — 한글 입력을 시험하세요", cx));
        let echo_connection = cx.new(EchoConnection::new);
        window.focus(&text_input.focus_handle(cx), cx);
        Self {
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![
                cx.observe(&text_input, |_, _, cx| cx.notify()),
                cx.observe(&echo_connection, |_, _, cx| cx.notify()),
            ],
            text_input,
            echo_connection,
            last_shortcut: None,
            shortcut_count: 0,
        }
    }

    fn quick_open(&mut self, _: &QuickOpen, window: &mut Window, cx: &mut Context<Self>) {
        self.record_shortcut("P", "QuickOpen", window, cx);
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        self.record_shortcut("S", "Save", window, cx);
    }

    fn search_project(&mut self, _: &SearchProject, window: &mut Window, cx: &mut Context<Self>) {
        self.record_shortcut("Shift+F", "SearchProject", window, cx);
    }

    fn record_shortcut(
        &mut self,
        key: &str,
        action_name: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let modifier = if window.modifiers().platform {
            "Cmd"
        } else {
            "Ctrl"
        };
        self.last_shortcut = Some(format!("{modifier}+{key} → {action_name}").into());
        self.shortcut_count += 1;
        cx.notify();
    }

    fn send_input(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let content = self.text_input.read(cx).content().clone();
        self.echo_connection
            .update(cx, |connection, cx| connection.send(&content, cx));
    }

    fn reconnect(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.echo_connection
            .update(cx, |connection, cx| connection.reconnect(cx));
    }

    fn render_diagnostics(&self, cx: &App) -> Div {
        let input = self.text_input.read(cx);
        let content = input.content();
        let selection = input.selected_range_utf16();
        let composition = match input.composition() {
            Some((range, text)) => format!("{}..{} “{text}”", range.start, range.end),
            None => "none".to_string(),
        };
        let shortcut = match &self.last_shortcut {
            Some(shortcut) => format!("{shortcut} (#{})", self.shortcut_count),
            None => "none — try Cmd/Ctrl+P, +S, +Shift+F".to_string(),
        };

        panel("IME & Shortcut Diagnostics")
            .child(row("UTF-8 bytes", content.len().to_string()))
            .child(row(
                "UTF-16 units",
                content.encode_utf16().count().to_string(),
            ))
            .child(row(
                "Selection (UTF-16)",
                format!("{}..{}", selection.start, selection.end),
            ))
            .child(row("Marked range (UTF-16)", composition))
            .child(row("Last shortcut", shortcut))
    }

    fn render_echo_connection(&self, cx: &mut Context<Self>) -> Div {
        let connection = self.echo_connection.read(cx);
        let (label, color) = match connection.state() {
            ConnectionState::Connecting => ("Connecting", WARNING),
            ConnectionState::Connected => ("Connected", SUCCESS),
            ConnectionState::Disconnected => ("Disconnected", ERROR),
        };

        panel("WebSocket Echo (/ws)")
            .child(row("State", label).text_color(rgb(color)))
            .child(row(
                "Echoed / sent",
                format!("{} / {}", connection.echo_count(), connection.sent_count()),
            ))
            .child(row(
                "Last response",
                connection
                    .last_response()
                    .cloned()
                    .unwrap_or_else(|| "none".into()),
            ))
            .child(row(
                "Last error",
                connection
                    .last_error()
                    .cloned()
                    .unwrap_or_else(|| "none".into()),
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .pt_1()
                    .child(
                        button("send-input", "Send Input to /ws")
                            .on_click(cx.listener(Self::send_input)),
                    )
                    .child(button("reconnect", "Reconnect").on_click(cx.listener(Self::reconnect))),
            )
    }

    fn render_scroll_test(&self) -> Div {
        panel("Scroll Test (50 lines)").flex_1().min_h_0().child(
            div()
                .id("scroll-test")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .font_family("Lilex")
                .text_size(px(14.))
                .line_height(px(24.))
                .children((1..=SAMPLE_LINE_COUNT).map(|line_number| {
                    div()
                        .flex()
                        .flex_none()
                        .gap_4()
                        .whitespace_nowrap()
                        .child(
                            div()
                                .w(px(24.))
                                .flex_none()
                                .text_color(rgb(MUTED_TEXT))
                                .child(format!("{line_number:>2}")),
                        )
                        .child(format!(
                            "let line_{line_number:02} = buffer.line({line_number}); // => != <= 한글"
                        ))
                })),
        )
    }
}

impl Focusable for ValidationView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ValidationView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Installed as a PWA, the page extends under the iPad's status bar and home indicator.
        let safe_area = window.insets().safe_area;
        let is_narrow = window.viewport_size().width < px(NARROW_LAYOUT_WIDTH);

        div()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::quick_open))
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::search_project))
            .size_full()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .font_family("IBM Plex Sans")
            .text_size(px(14.))
            .pt(safe_area.top)
            .pr(safe_area.right)
            .pb(safe_area.bottom)
            .pl(safe_area.left)
            .child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_3()
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(18.))
                            .child("zed-on-web — Phase 0 Validation"),
                    )
                    .child(div().flex_none().child(self.text_input.clone()))
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .gap_3()
                            .when(is_narrow, |this| this.flex_col())
                            .child(
                                self.render_diagnostics(cx)
                                    .when(!is_narrow, |this| this.flex_1()),
                            )
                            .child(
                                self.render_echo_connection(cx)
                                    .when(!is_narrow, |this| this.flex_1()),
                            ),
                    )
                    .child(self.render_scroll_test()),
            )
    }
}

fn panel(title: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap_1()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(PANEL_BACKGROUND))
        .child(div().flex_none().text_size(px(15.)).child(title))
}

fn row(label: &'static str, value: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .gap_2()
        .child(
            div()
                .w(px(150.))
                .flex_none()
                .text_color(rgb(MUTED_TEXT))
                .child(label),
        )
        .child(div().flex_1().min_w_0().truncate().child(value.into()))
}

fn button(id: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(0x3b414d))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(0x454b58)))
        .active(|style| style.bg(rgb(0x2b3038)))
        // Keeps focus, and with it the software keyboard, on the text input.
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .child(label)
}
