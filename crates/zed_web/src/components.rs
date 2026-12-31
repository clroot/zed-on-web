use gpui::{Div, MouseButton, Stateful, div, prelude::*, rgb};

pub const BACKGROUND: u32 = 0x282c33;
pub const PANEL_BACKGROUND: u32 = 0x2f343e;
pub const BORDER: u32 = 0x464b57;
pub const TEXT: u32 = 0xdce0e5;
pub const MUTED_TEXT: u32 = 0xa9afbc;
pub const SUCCESS: u32 = 0xa1c181;
pub const WARNING: u32 = 0xdec184;
pub const ERROR: u32 = 0xd07277;

pub fn button(id: &'static str, label: &'static str) -> Stateful<Div> {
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
