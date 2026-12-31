#![cfg_attr(target_family = "wasm", no_main)]

#[cfg(target_family = "wasm")]
mod application_state;
#[cfg(target_family = "wasm")]
mod browser;
#[cfg(target_family = "wasm")]
mod components;
#[cfg(target_family = "wasm")]
mod configuration;
#[cfg(target_family = "wasm")]
mod detected_agents;
#[cfg(target_family = "wasm")]
mod echo_connection;
#[cfg(any(test, target_family = "wasm"))]
mod open_files;
#[cfg(target_family = "wasm")]
mod project_picker;
#[cfg(any(test, target_family = "wasm"))]
mod projects;
#[cfg(target_family = "wasm")]
mod remote_project;
#[cfg(target_family = "wasm")]
mod status_items;
#[cfg(target_family = "wasm")]
mod terminal_keybar;
#[cfg(any(test, target_family = "wasm"))]
mod text_input;
#[cfg(target_family = "wasm")]
mod validation_view;
#[cfg(target_family = "wasm")]
mod web_workspace;

#[cfg(target_family = "wasm")]
use {
    anyhow::{Context as _, Result},
    assets::Assets,
    configuration::Configuration,
    gpui::{App, AppContext as _, Application, AsyncApp, WindowOptions},
    gpui_platform_web::{CanvasFontFallback, WebBackendPreference, WebPlatform},
    project_picker::ProjectPicker,
    std::rc::Rc,
    validation_view::ValidationView,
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
            browser::init(cx);
            cx.spawn(async move |cx| match open_window(cx).await {
                Ok(()) => {
                    if let Some(status) = status_element() {
                        status.remove();
                    }
                    cx.update(|cx| cx.activate(true));
                }
                Err(error) => {
                    show_startup_error(&format!(
                        "Could not start zed-on-web: {error:#}. Reload the page to try again."
                    ));
                }
            })
            .detach();
        });
}

/// Opens the only window, which the web platform can't open again. That's why failing to connect
/// is reported on the page instead of in a window.
#[cfg(target_family = "wasm")]
async fn open_window(cx: &mut AsyncApp) -> Result<()> {
    let app_state = application_state::initialize(cx).await?;
    let configuration = Configuration::fetch().await?;
    if !configuration.rpc_available || is_diagnostics_requested() {
        cx.update(|cx| {
            cx.open_window(WindowOptions::default(), |window, cx| {
                cx.new(|cx| ValidationView::new(true, window, cx))
            })
        })
        .await?;
        return Ok(());
    }
    let (project_path, problem) = projects::initial_project(&configuration).await;
    let project = remote_project::open(&configuration, project_path.as_deref(), &app_state, cx)
        .await
        .context("could not open the project")?;
    let window = cx
        .update(|cx| {
            projects::set_current_project(project_path.clone(), cx);
            cx.on_window_closed(|_, _| show_closed_message()).detach();
            cx.open_window(WindowOptions::default(), |window, cx| {
                cx.new(|cx| web_workspace::build(project, app_state, window, cx))
            })
        })
        .await?;
    window.update(cx, |multi_workspace, window, cx| {
        multi_workspace
            .workspace()
            .clone()
            .update(cx, |workspace, cx| {
                if let Some(problem) = problem {
                    workspace.show_error(format!("{problem:#}"), cx);
                }
                if project_path.is_none() {
                    ProjectPicker::toggle(workspace, window, cx);
                }
            })
    })
}

/// Whether the page was opened with `?diagnostics=1`.
#[cfg(target_family = "wasm")]
fn is_diagnostics_requested() -> bool {
    web_sys::window()
        .and_then(|window| window.location().search().ok())
        .is_some_and(|query| {
            query
                .trim_start_matches('?')
                .split('&')
                .any(|parameter| parameter == "diagnostics=1")
        })
}

#[cfg(target_family = "wasm")]
fn show_closed_message() {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    let (Some(body), Ok(status)) = (document.body(), document.create_element("p")) else {
        return;
    };
    status.set_id("status");
    status.set_text_content(Some(
        "The workspace was closed. Reload the page to open it again.",
    ));
    if let Err(error) = body.append_child(&status) {
        log::error!("could not show that the workspace was closed: {error:?}");
    }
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
