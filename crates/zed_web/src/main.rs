#![cfg_attr(target_family = "wasm", no_main)]

#[cfg(target_family = "wasm")]
mod app_view;
#[cfg(target_family = "wasm")]
mod application_state;
#[cfg(target_family = "wasm")]
mod components;
#[cfg(target_family = "wasm")]
mod configuration;
#[cfg(target_family = "wasm")]
mod echo_connection;
#[cfg(any(test, target_family = "wasm"))]
mod file_tree;
#[cfg(target_family = "wasm")]
mod remote_project;
#[cfg(any(test, target_family = "wasm"))]
mod text_input;
#[cfg(target_family = "wasm")]
mod validation_view;
#[cfg(any(test, target_family = "wasm"))]
mod workspace_view;

#[cfg(target_family = "wasm")]
use {
    app_view::AppView,
    assets::Assets,
    gpui::{App, AppContext as _, Application, WindowOptions},
    gpui_platform_web::{CanvasFontFallback, WebBackendPreference, WebPlatform},
    std::rc::Rc,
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
    Application::with_platform(Rc::new(platform))
        .with_assets(Assets)
        .run(|cx: &mut App| {
            cx.spawn(async move |cx| {
                let result = async {
                    let app_state = application_state::initialize(cx).await?;
                    cx.update(|cx| {
                        cx.open_window(WindowOptions::default(), |window, cx| {
                            cx.new(|cx| AppView::new(app_state, window, cx))
                        })
                    })
                    .await
                }
                .await;
                match result {
                    Ok(_) => {
                        if let Some(status) = status_element() {
                            status.remove();
                        }
                        cx.update(|cx| cx.activate(true));
                    }
                    Err(error) => {
                        show_startup_error(&format!("Could not start zed-on-web: {error:#}"));
                    }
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
