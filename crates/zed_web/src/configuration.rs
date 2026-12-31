use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, de::DeserializeOwned};
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::detected_agents::DetectedAgent;

/// What `zed_web_server` reports about itself.
#[derive(Clone, Deserialize)]
pub struct Configuration {
    /// The project to open by default.
    pub workspace_path: Option<String>,
    pub rpc_available: bool,
    /// The server's operating system, as named by [`std::env::consts::OS`].
    pub os: String,
    /// The server's architecture, as named by [`std::env::consts::ARCH`].
    pub arch: String,
    /// Agents that are installed on the server.
    pub detected_agents: Vec<DetectedAgent>,
}

impl Configuration {
    pub async fn fetch() -> Result<Self> {
        fetch_json("/api/config")
            .await
            .context("could not get the server's configuration")
    }
}

/// Requests a resource from `zed_web_server`. Its explanation is the error if it refuses.
pub async fn fetch_json<T: DeserializeOwned>(url: &str) -> Result<T> {
    let window = web_sys::window().context("no browser window is available")?;
    let response = JsFuture::from(window.fetch_with_str(url))
        .await
        .map_err(describe_error)
        .context("could not reach the server")?
        .dyn_into::<web_sys::Response>()
        .map_err(describe_error)?;
    let body = JsFuture::from(response.text().map_err(describe_error)?)
        .await
        .map_err(describe_error)?
        .as_string()
        .context("the server's response is not text")?;
    if !response.ok() {
        if body.is_empty() {
            bail!("the server responded with status {}", response.status());
        }
        bail!(body);
    }
    serde_json::from_str(&body)
        .context("the server's response is not valid; is this `zed_web_server`?")
}

fn describe_error(error: JsValue) -> anyhow::Error {
    match error.dyn_ref::<js_sys::Error>() {
        Some(error) => anyhow!(String::from(error.message())),
        None => anyhow!("{error:?}"),
    }
}
