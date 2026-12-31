#![cfg_attr(target_family = "wasm", no_main)]

#[cfg(target_family = "wasm")]
mod app_view;
#[cfg(any(test, target_family = "wasm"))]
mod components;
#[cfg(target_family = "wasm")]
mod configuration;
#[cfg(target_family = "wasm")]
mod echo_connection;
#[cfg(any(test, target_family = "wasm"))]
mod file_tree;
#[cfg(any(test, target_family = "wasm"))]
mod text_input;
#[cfg(target_family = "wasm")]
mod validation_view;
#[cfg(any(test, target_family = "wasm"))]
mod workspace_view;

#[cfg(target_family = "wasm")]
use {
    app_view::AppView,
    gpui::{App, AppContext as _, Application, WindowOptions},
    gpui_platform_web::{CanvasFontFallback, WebBackendPreference, WebPlatform},
    std::{borrow::Cow, rc::Rc},
    wasm_bindgen::prelude::*,
};

#[cfg(target_family = "wasm")]
#[wasm_bindgen(start)]
pub fn start() {
    gpui_platform::web_init();
    // Equivalent to `gpui_platform::single_threaded_web()`, except that Korean text, which the
    // embedded fonts don't cover, is drawn with the browser's fonts instead of as empty boxes.
    let platform = WebPlatform::new_with_backend_and_font_fallback(
        false,
        WebBackendPreference::Auto,
        CanvasFontFallback::EmojiAndCjk,
    );
    Application::with_platform(Rc::new(platform)).run(|cx: &mut App| {
        // The web platform starts with an empty font database.
        let fonts = vec![
            Cow::Borrowed(
                include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf")
                    .as_slice(),
            ),
            Cow::Borrowed(
                include_bytes!("../../../assets/fonts/lilex/Lilex-Regular.ttf").as_slice(),
            ),
        ];
        if let Err(error) = cx.text_system().add_fonts(fonts) {
            show_startup_error(&format!("Could not load fonts: {error:#}"));
            return;
        }

        text_input::bind_keys(cx);
        validation_view::bind_keys(cx);
        workspace_view::bind_keys(cx);

        let window = cx.open_window(WindowOptions::default(), |window, cx| {
            cx.new(|cx| AppView::new(window, cx))
        });
        cx.spawn(async move |cx| match window.await {
            Ok(_) => {
                if let Some(status) = status_element() {
                    status.remove();
                }
                cx.update(|cx| cx.activate(true));
            }
            Err(error) => {
                show_startup_error(&format!("Could not open the GPUI window: {error:#}"));
            }
        })
        .detach();
    });
}

#[cfg(target_family = "wasm")]
fn status_element() -> Option<web_sys::Element> {
    web_sys::window()?.document()?.get_element_by_id("status")
}

#[cfg(target_family = "wasm")]
fn show_startup_error(message: &str) {
    log::error!("{message}");
    if let Some(status) = status_element() {
        status.set_text_content(Some(message));
    }
}

#[cfg(not(target_family = "wasm"))]
fn main() {
    log::error!("zed_web only runs in a browser; build it with `trunk build` from `web/`");
}
