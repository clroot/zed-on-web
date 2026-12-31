mod agent_detection;
mod authentication;
mod process_bridge;
mod pty_bridge;
mod pty_manager;
mod remote_server;
mod rpc_bridge;

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, ensure};
use axum::{
    Json, Router,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderName, HeaderValue, StatusCode, header::CACHE_CONTROL},
    middleware::{from_fn, from_fn_with_state},
    response::{IntoResponse as _, Response},
    routing::get,
};
use clap::Parser;
use serde::{Deserialize, Serialize};
use tokio::signal::unix::{SignalKind, signal};
use tower_http::{
    services::{ServeDir, ServeFile},
    set_header::SetResponseHeaderLayer,
};

use agent_detection::DetectedAgent;
use authentication::Authentication;
use process_bridge::ProcessBridge;
use pty_manager::PtyManager;
use remote_server::{RemoteServer, SessionRequest};
use rpc_bridge::RpcBridge;

/// Large enough for replacing the contents of any file that is practical to edit.
const MAXIMUM_RPC_MESSAGE_SIZE: usize = 64 * 1024 * 1024;
/// Large enough for the images that users attach to a prompt for an agent.
const MAXIMUM_PROCESS_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// Serves the zed-on-web client and its WebSocket endpoints.
#[derive(Parser)]
struct Arguments {
    /// Address to listen on.
    #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST))]
    bind: IpAddr,
    /// Port to listen on.
    #[arg(long, default_value_t = 7788)]
    port: u16,
    /// Directory containing the output of `trunk build`.
    #[arg(long, default_value = "web/dist")]
    dist_dir: PathBuf,
    /// Directory to open in the browser, through Zed's `remote-server`.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Path to the `remote-server` binary. By default, it is looked up next to this executable
    /// and in `target/`.
    #[arg(long)]
    remote_server_bin: Option<PathBuf>,
    /// Token that clients must present. Browsers sign in by opening `/?token=<TOKEN>`.
    #[arg(long)]
    auth_token: Option<String>,
}

#[derive(Clone)]
struct AppState {
    configuration: Arc<Configuration>,
    rpc_bridge: Option<Arc<RpcBridge>>,
    pty_manager: Option<Arc<PtyManager>>,
    process_bridge: Option<Arc<ProcessBridge>>,
}

/// What the client needs to know to open the workspace.
#[derive(Serialize)]
struct Configuration {
    workspace_path: Option<String>,
    rpc_available: bool,
    auth_required: bool,
    os: &'static str,
    arch: &'static str,
}

#[derive(Serialize)]
struct ConfigurationResponse<'a> {
    #[serde(flatten)]
    configuration: &'a Configuration,
    detected_agents: Vec<DetectedAgent>,
}

/// Without a session, clients share the remote server's state.
#[derive(Deserialize)]
struct RpcParameters {
    session: Option<String>,
    #[serde(default)]
    resume: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let arguments = Arguments::parse();

    if !arguments.dist_dir.join("index.html").is_file() {
        log::warn!(
            "{} has no index.html; run `trunk build` in `web/` first",
            arguments.dist_dir.display()
        );
    }

    let authentication = Arc::new(Authentication::new(arguments.auth_token)?);
    if arguments.workspace.is_some() && !authentication.is_required() {
        ensure!(
            arguments.bind.is_loopback(),
            "--workspace gives clients access to this computer's files, so --auth-token is \
             required when listening on {}",
            arguments.bind
        );
        log::warn!(
            "no --auth-token is set; anyone who can reach this server, including through a \
             proxy, can access this computer's files"
        );
    }

    let workspace_path = arguments
        .workspace
        .map(|path| resolve_workspace(&path))
        .transpose()?;
    let address = SocketAddr::new(arguments.bind, arguments.port);
    let server = axum::Server::try_bind(&address)
        .with_context(|| format!("failed to listen on {address}"))?;

    let rpc_bridge = if workspace_path.is_some() {
        let binary = match &arguments.remote_server_bin {
            Some(path) => remote_server::resolve_binary(path)?,
            None => remote_server::find_binary()?,
        };
        Some(Arc::new(RpcBridge::new(RemoteServer::start(binary).await?)))
    } else {
        None
    };
    let pty_manager = workspace_path
        .as_ref()
        .map(|path| Arc::new(PtyManager::new(PathBuf::from(path))));
    let process_bridge = workspace_path
        .as_ref()
        .map(|path| Arc::new(ProcessBridge::new(PathBuf::from(path))));
    let state = AppState {
        configuration: Arc::new(Configuration {
            workspace_path,
            rpc_available: rpc_bridge.is_some(),
            auth_required: authentication.is_required(),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
        }),
        rpc_bridge: rpc_bridge.clone(),
        pty_manager: pty_manager.clone(),
        process_bridge: process_bridge.clone(),
    };

    let server =
        server.serve(router(&arguments.dist_dir, authentication, state).into_make_service());
    let address = server.local_addr();
    log::info!("listening on http://{address}");
    let proxy_address = if address.ip().is_unspecified() {
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), address.port())
    } else {
        address
    };
    log::info!(
        "to reach it over HTTPS from your tailnet: tailscale serve --bg http://{proxy_address}"
    );

    // A graceful shutdown would wait for connections that browsers open ahead of time and leave
    // idle, so stop without draining.
    let result = tokio::select! {
        result = server => result.context("server failed"),
        result = wait_for_shutdown_signal() => result,
    };
    if let Some(process_bridge) = process_bridge {
        process_bridge.stop().await;
    }
    if let Some(pty_manager) = pty_manager {
        pty_manager.close_all().await;
    }
    if let Some(rpc_bridge) = rpc_bridge {
        rpc_bridge.stop().await?;
    }
    result
}

async fn wait_for_shutdown_signal() -> Result<()> {
    let mut terminate =
        signal(SignalKind::terminate()).context("failed to listen for termination")?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result.context("failed to listen for Ctrl-C"),
        _ = terminate.recv() => Ok(()),
    }
}

fn resolve_workspace(path: &Path) -> Result<String> {
    let path = path
        .canonicalize()
        .with_context(|| format!("could not open the workspace {}", path.display()))?;
    ensure!(path.is_dir(), "{} is not a directory", path.display());
    path.into_os_string()
        .into_string()
        .map_err(|path| anyhow::anyhow!("the workspace path {path:?} is not valid UTF-8"))
}

fn router(dist_dir: &Path, authentication: Arc<Authentication>, state: AppState) -> Router {
    let static_files =
        ServeDir::new(dist_dir).fallback(ServeFile::new(dist_dir.join("index.html")));
    let websockets = Router::new()
        .route("/ws/rpc", get(upgrade_rpc_websocket))
        .route("/ws/pty", get(upgrade_pty_websocket))
        .route("/ws/process", get(upgrade_process_websocket))
        .route_layer(from_fn_with_state(
            authentication.clone(),
            authentication::require_trusted_host,
        ))
        .route("/ws", get(upgrade_echo_websocket))
        .route_layer(from_fn(authentication::require_same_origin));
    let protected_routes = Router::new()
        .route("/api/config", get(configuration))
        .merge(websockets)
        .route_layer(from_fn_with_state(
            authentication.clone(),
            authentication::require_authentication,
        ))
        .with_state(state);
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/api/auth", get(authentication::sign_in_from_api))
        .with_state(authentication.clone())
        .merge(protected_routes)
        .fallback_service(static_files)
        .layer(from_fn_with_state(
            authentication,
            authentication::sign_in_from_root,
        ))
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("cross-origin-opener-policy"),
            HeaderValue::from_static("same-origin"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("cross-origin-embedder-policy"),
            HeaderValue::from_static("require-corp"),
        ))
        // Otherwise, browsers may reuse an `index.html` that refers to files of an earlier build.
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        ))
}

async fn configuration(State(state): State<AppState>) -> Response {
    // Agents can be installed while the server runs, so reloading the page has to find them.
    let detected_agents = if state.process_bridge.is_some() {
        agent_detection::detect()
    } else {
        Vec::new()
    };
    Json(ConfigurationResponse {
        configuration: &state.configuration,
        detected_agents,
    })
    .into_response()
}

async fn upgrade_rpc_websocket(
    State(state): State<AppState>,
    Query(parameters): Query<RpcParameters>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let session = match parameters.session {
        Some(id) if parameters.resume => SessionRequest::Resume(id),
        Some(id) => SessionRequest::New(id),
        None => SessionRequest::Shared,
    };
    let Some(rpc_bridge) = state.rpc_bridge else {
        return missing_workspace();
    };
    upgrade
        .max_message_size(MAXIMUM_RPC_MESSAGE_SIZE)
        .max_frame_size(MAXIMUM_RPC_MESSAGE_SIZE)
        .on_upgrade(|socket| async move { rpc_bridge.serve(socket, session).await })
}

async fn upgrade_pty_websocket(
    State(state): State<AppState>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(pty_manager) = state.pty_manager else {
        return missing_workspace();
    };
    upgrade.on_upgrade(|socket| pty_bridge::serve(socket, pty_manager))
}

async fn upgrade_process_websocket(
    State(state): State<AppState>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(process_bridge) = state.process_bridge else {
        return missing_workspace();
    };
    upgrade
        .max_message_size(MAXIMUM_PROCESS_MESSAGE_SIZE)
        .max_frame_size(MAXIMUM_PROCESS_MESSAGE_SIZE)
        .on_upgrade(|socket| async move { process_bridge.serve(socket).await })
}

fn missing_workspace() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Start zed_web_server with --workspace to use this endpoint",
    )
        .into_response()
}

async fn upgrade_echo_websocket(upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(|socket| async move {
        if let Err(error) = echo_messages(socket).await {
            log::warn!("WebSocket connection ended with an error: {error:#}");
        }
    })
}

async fn echo_messages(mut socket: WebSocket) -> Result<()> {
    while let Some(message) = socket.recv().await {
        let reply = match message.context("failed to receive a message")? {
            Message::Text(text) => Message::Text(format!("echo: {text}")),
            Message::Binary(bytes) => Message::Binary(bytes),
            // The protocol layer answers pings and close frames itself. It sends those answers
            // while receiving, so keep going until the stream ends.
            Message::Ping(_) | Message::Pong(_) | Message::Close(_) => continue,
        };
        socket.send(reply).await.context("failed to send a reply")?;
    }
    Ok(())
}
