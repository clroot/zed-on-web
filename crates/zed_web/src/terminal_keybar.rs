use gpui::{
    App, BorrowAppContext as _, ClickEvent, Context, EventEmitter, Global, Keystroke, MouseButton,
    Subscription, WeakEntity, Window, actions, prelude::*,
};
use terminal_view::TerminalView;
use ui::{TintColor, Tooltip, prelude::*};
use workspace::{
    HideStatusItem, ItemHandle, StatusItemView, ToolbarItemEvent, ToolbarItemLocation,
    ToolbarItemView,
};

use crate::browser;

const VISIBILITY_KEY: &str = "zed_web_terminal_keybar_visible";

actions!(
    zed_web,
    [
        /// Shows or hides the buttons for keys that touch keyboards don't have.
        ToggleTerminalKeybar
    ]
);

struct KeybarVisibility(bool);

impl Global for KeybarVisibility {}

pub fn init(cx: &mut App) {
    let is_visible = match browser::read_preference(VISIBILITY_KEY, cx) {
        Some(value) => value == "1",
        None => has_touch_screen(),
    };
    cx.set_global(KeybarVisibility(is_visible));
    cx.on_action(|_: &ToggleTerminalKeybar, cx| toggle(cx));
}

fn toggle(cx: &mut App) {
    let is_visible = cx.update_global(|visibility: &mut KeybarVisibility, _| {
        visibility.0 = !visibility.0;
        visibility.0
    });
    let value = if is_visible { "1" } else { "0" };
    browser::write_preference(VISIBILITY_KEY, value.to_string(), cx);
}

fn has_touch_screen() -> bool {
    web_sys::window().is_some_and(|window| window.navigator().max_touch_points() > 0)
}

struct KeybarKey {
    id: &'static str,
    label: &'static str,
    tooltip: &'static str,
    key: &'static str,
    /// The text to send if the terminal has no special meaning for the key.
    text: Option<&'static str>,
    control: bool,
}

impl KeybarKey {
    const fn special(id: &'static str, label: &'static str, tooltip: &'static str) -> Self {
        Self {
            id,
            label,
            tooltip,
            key: id,
            text: None,
            control: false,
        }
    }

    const fn control(id: &'static str, label: &'static str, key: &'static str) -> Self {
        Self {
            id,
            label,
            tooltip: label,
            key,
            text: None,
            control: true,
        }
    }

    const fn text(id: &'static str, text: &'static str) -> Self {
        Self {
            id,
            label: text,
            tooltip: text,
            key: text,
            text: Some(text),
            control: false,
        }
    }

    fn keystroke(&self) -> Keystroke {
        let mut keystroke = Keystroke {
            key: self.key.into(),
            key_char: self.text.map(Into::into),
            ..Keystroke::default()
        };
        keystroke.modifiers.control = self.control;
        keystroke
    }
}

const KEYS_BEFORE_CONTROL: &[KeybarKey] = &[
    KeybarKey::special("escape", "Esc", "Escape"),
    KeybarKey::special("tab", "Tab", "Tab"),
];

const KEYS_AFTER_CONTROL: &[KeybarKey] = &[
    KeybarKey::control("control-c", "Ctrl+C", "c"),
    KeybarKey::control("control-d", "Ctrl+D", "d"),
    KeybarKey::special("up", "↑", "Up"),
    KeybarKey::special("down", "↓", "Down"),
    KeybarKey::special("left", "←", "Left"),
    KeybarKey::special("right", "→", "Right"),
    KeybarKey::text("slash", "/"),
    KeybarKey::text("pipe", "|"),
    KeybarKey::text("tilde", "~"),
];

/// Offers the keys that touch keyboards lack, for the terminal that its pane shows.
pub struct TerminalKeybar {
    terminal_view: Option<WeakEntity<TerminalView>>,
    terminal_subscription: Option<Subscription>,
    _visibility_subscription: Subscription,
}

impl TerminalKeybar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            terminal_view: None,
            terminal_subscription: None,
            _visibility_subscription: cx.observe_global::<KeybarVisibility>(|this, cx| {
                cx.emit(ToolbarItemEvent::ChangeLocation(this.location(cx)));
                cx.notify();
            }),
        }
    }

    fn location(&self, cx: &App) -> ToolbarItemLocation {
        if self.terminal_view.is_some() && cx.global::<KeybarVisibility>().0 {
            ToolbarItemLocation::Secondary
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn update_terminal(
        &self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut TerminalView, &mut Context<TerminalView>),
    ) {
        if let Some(terminal_view) = self.terminal_view.as_ref().and_then(WeakEntity::upgrade) {
            terminal_view.update(cx, update);
        }
    }

    fn render_key(&self, key: &'static KeybarKey, cx: &Context<Self>) -> impl IntoElement {
        Button::new(key.id, key.label)
            .size(ButtonSize::Large)
            .style(ButtonStyle::Filled)
            .tooltip(Tooltip::text(key.tooltip))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.update_terminal(cx, |terminal_view, cx| {
                    terminal_view.press_key(&key.keystroke(), cx)
                });
            }))
    }
}

impl Render for TerminalKeybar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_control_latched = self
            .terminal_view
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .is_some_and(|terminal_view| terminal_view.read(cx).is_control_latched());
        h_flex()
            .id("terminal-keybar")
            .w_full()
            .gap_1()
            .overflow_x_scroll()
            // Taking the focus from the terminal would also close the touch keyboard.
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .children(
                KEYS_BEFORE_CONTROL
                    .iter()
                    .map(|key| self.render_key(key, cx)),
            )
            .child(
                Button::new("control", "Ctrl")
                    .size(ButtonSize::Large)
                    .style(ButtonStyle::Filled)
                    .toggle_state(is_control_latched)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .tooltip(Tooltip::text("Hold Control for the next key"))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.update_terminal(cx, |terminal_view, cx| {
                            terminal_view.set_control_latched(!is_control_latched, cx)
                        });
                    })),
            )
            .children(
                KEYS_AFTER_CONTROL
                    .iter()
                    .map(|key| self.render_key(key, cx)),
            )
    }
}

impl EventEmitter<ToolbarItemEvent> for TerminalKeybar {}

impl ToolbarItemView for TerminalKeybar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        let terminal_view = active_pane_item.and_then(|item| item.act_as::<TerminalView>(cx));
        self.terminal_subscription = terminal_view
            .as_ref()
            .map(|terminal_view| cx.observe(terminal_view, |_, _, cx| cx.notify()));
        self.terminal_view = terminal_view.map(|terminal_view| terminal_view.downgrade());
        cx.notify();
        self.location(cx)
    }
}

/// Shows and hides the keybar.
pub struct TerminalKeybarButton {
    _subscription: Subscription,
}

impl TerminalKeybarButton {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            _subscription: cx.observe_global::<KeybarVisibility>(|_, cx| cx.notify()),
        }
    }
}

impl Render for TerminalKeybarButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        IconButton::new("toggle-terminal-keybar", IconName::Keyboard)
            .icon_size(IconSize::Small)
            .toggle_state(cx.global::<KeybarVisibility>().0)
            .tooltip(|_, cx| Tooltip::for_action("Terminal Keybar", &ToggleTerminalKeybar, cx))
            .on_click(|_, _, cx| toggle(cx))
    }
}

impl StatusItemView for TerminalKeybarButton {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}
