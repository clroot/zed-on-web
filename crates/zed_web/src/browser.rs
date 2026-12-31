//! Adapts the app to what browsers do on their own: reserving shortcuts, noticing that the network is
//! back, and letting the screen turn off.

use anyhow::{Result, anyhow};
use db::kvp::KeyValueStore;
use gpui::{App, Global, KeyBinding, actions};
use util::ResultExt as _;
use wasm_bindgen::prelude::*;
use workspace::{CloseActiveItem, NewFile, NewWindow, ReopenClosedItem};

const KEEP_SCREEN_ON_KEY: &str = "zed_web_keep_screen_on";

actions!(
    zed_web,
    [
        /// Keeps the screen from turning off while this page is visible.
        ToggleKeepScreenOn
    ]
);

#[wasm_bindgen]
extern "C" {
    /// Defined in `index.html`.
    #[wasm_bindgen(js_namespace = window, js_name = setKeepScreenOn, catch)]
    fn set_keep_screen_on(is_enabled: bool) -> Result<(), JsValue>;
}

struct KeepScreenOn(bool);

impl Global for KeepScreenOn {}

pub fn init(cx: &mut App) {
    listen("keydown", normalize_fallback_shortcut).log_err();
    listen("online", |_| remote::retry_web_connections()).log_err();
    listen("visibilitychange", |_| {
        // The system suspends pages in the background, along with their retries.
        if is_page_visible() {
            remote::retry_web_connections();
        }
    })
    .log_err();
    cx.on_action(|_: &ToggleKeepScreenOn, cx| {
        let is_enabled = !cx.global::<KeepScreenOn>().0;
        apply_keep_screen_on(is_enabled, cx);
        let value = if is_enabled { "1" } else { "0" };
        write_preference(KEEP_SCREEN_ON_KEY, value.to_string(), cx);
    });
}

/// Applies what the user chose on earlier visits. Needs the key-value store.
pub fn restore_preferences(cx: &mut App) {
    let is_enabled = read_preference(KEEP_SCREEN_ON_KEY, cx).as_deref() == Some("1");
    apply_keep_screen_on(is_enabled, cx);
}

fn apply_keep_screen_on(is_enabled: bool, cx: &mut App) {
    cx.set_global(KeepScreenOn(is_enabled));
    set_keep_screen_on(is_enabled)
        .map_err(|error| anyhow!("could not change whether the screen turns off: {error:?}"))
        .log_err();
}

pub fn read_preference(key: &str, cx: &App) -> Option<String> {
    KeyValueStore::global(cx).read_kvp(key).log_err().flatten()
}

pub fn write_preference(key: &'static str, value: String, cx: &App) {
    let store = KeyValueStore::global(cx);
    db::write_and_log(cx, move || async move {
        store.write_kvp(key.to_string(), value).await
    });
}

/// Opens another tab that has its own process and doesn't know this one.
pub fn open_tab(url: &str) -> Result<()> {
    web_sys::window()
        .ok_or_else(|| anyhow!("no browser window is available"))?
        // With `noopener`, this returns nothing even if it succeeds.
        .open_with_url_and_target_and_features(url, "_blank", "noopener")
        .map(drop)
        .map_err(|error| anyhow!("could not open a tab: {error:?}"))
}

/// Browsers only pass `cmd-w`, `cmd-n`, `cmd-shift-n` and `cmd-shift-t` on to installed apps.
pub fn bind_fallback_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(
            "alt-w",
            CloseActiveItem {
                save_intent: None,
                close_pinned: false,
            },
            Some("Workspace"),
        ),
        KeyBinding::new("alt-n", NewFile, Some("Workspace")),
        KeyBinding::new("alt-shift-n", NewWindow, Some("Workspace")),
        KeyBinding::new("alt-shift-t", ReopenClosedItem, Some("Workspace")),
    ]);
}

/// With the Option key, Apple keyboards type characters such as `∑` or start composing an accent,
/// and browsers report that instead of the key.
fn normalize_fallback_shortcut(event: web_sys::Event) {
    let Ok(event) = event.dyn_into::<web_sys::KeyboardEvent>() else {
        return;
    };
    if !event.alt_key() || event.ctrl_key() || event.meta_key() {
        return;
    }
    let key = match (event.code().as_str(), event.shift_key()) {
        ("KeyW", false) => "w",
        ("KeyN", _) => "n",
        ("KeyT", true) => "t",
        _ => return,
    };
    let descriptor = js_sys::Object::new();
    js_sys::Reflect::set(&descriptor, &"value".into(), &key.into())
        .and_then(|_| js_sys::Reflect::define_property(&event, &"key".into(), &descriptor))
        .map_err(|error| anyhow!("could not normalize a shortcut: {error:?}"))
        .log_err();
}

fn is_page_visible() -> bool {
    web_sys::window()
        .and_then(|window| window.document())
        .is_some_and(|document| !document.hidden())
}

/// Calls the listener before the elements of the page receive the event, for as long as the page
/// exists.
fn listen(name: &str, listener: impl Fn(web_sys::Event) + 'static) -> Result<()> {
    let window = web_sys::window().ok_or_else(|| anyhow!("no browser window is available"))?;
    let closure = Closure::<dyn Fn(web_sys::Event)>::new(listener);
    window
        .add_event_listener_with_callback_and_bool(name, closure.as_ref().unchecked_ref(), true)
        .map_err(|error| anyhow!("could not listen for {name}: {error:?}"))?;
    closure.forget();
    Ok(())
}
