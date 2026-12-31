mod agent_detection;
mod authentication;
mod directory_access;
mod process_bridge;
mod pty_bridge;
mod pty_manager;
mod remote_server;
mod rpc_bridge;
mod session_pool;
mod web_assets;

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
use tower_http::set_header::SetResponseHeaderLayer;

use agent_detection::DetectedAgent;
use authentication::Authentication;
use directory_access::{AccessError, DirectoryAccess};
use process_bridge::ProcessBridge;
use pty_manager::PtyManager;
use remote_server::SessionRequest;
use session_pool::{SHARED_SESSION, SessionPool};
use web_assets::WebAssets;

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
    /// Directory containing the output of `trunk build`. By default, the client that is part of
    /// this binary is used, or `web/dist` if it was built without the `embed-web` feature.
    #[arg(long)]
    dist_dir: Option<PathBuf>,
    /// Directory to open when the address doesn't name one. Without it, the browser asks for one.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Directory that everything that is opened has to be in. By default, clients can open any
    /// directory on this computer. It doesn't restrict what commands in terminals can access.
    #[arg(long)]
    root_dir: Option<PathBuf>,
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
    /// Missing if there is no `remote-server`.
    projects: Option<Projects>,
}

/// Everything that gives clients access to this computer.
#[derive(Clone)]
struct Projects {
    directory_access: Arc<DirectoryAccess>,
    session_pool: Arc<SessionPool>,
    pty_manager: Arc<PtyManager>,
    process_bridge: Arc<ProcessBridge>,
}

/// What the client needs to know to open a project.
#[derive(Serialize)]
struct Configuration {
    workspace_path: Option<String>,
    home_dir: String,
    root_dir: Option<String>,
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

#[derive(Deserialize)]
struct ListParameters {
    path: Option<String>,
    #[serde(default)]
    include_hidden: bool,
}

/// Every session has a remote server of its own. Clients that don't name one share theirs.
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

    let web_assets = WebAssets::new(arguments.dist_dir);
    web_assets.warn_if_missing().await;

    let authentication = Arc::new(Authentication::new(arguments.auth_token)?);
    if !authentication.is_required() {
        ensure!(
            arguments.bind.is_loopback(),
            "clients can access this computer's files, so --auth-token is required when \
             listening on {}",
            arguments.bind
        );
        log::warn!(
            "no --auth-token is set; anyone who can reach this server, including through a \
             proxy, can access this computer's files"
        );
    }

    let directory_access = Arc::new(DirectoryAccess::new(
        arguments.root_dir.as_deref(),
        arguments.workspace.as_deref(),
    )?);
    let binary = match &arguments.remote_server_bin {
        Some(path) => Some(remote_server::resolve_binary(path)?),
        None => match remote_server::find_binary() {
            Ok(binary) => Some(binary),
            Err(error) if arguments.workspace.is_some() => return Err(error),
            Err(error) => {
                log::warn!("projects can't be opened: {error:#}");
                None
            }
        },
    };
    let address = SocketAddr::new(arguments.bind, arguments.port);
    let server = axum::Server::try_bind(&address)
        .with_context(|| format!("failed to listen on {address}"))?;

    let projects = binary.map(|binary| Projects {
        session_pool: SessionPool::new(binary, directory_access.clone()),
        pty_manager: Arc::new(PtyManager::new(directory_access.clone())),
        process_bridge: Arc::new(ProcessBridge::new(directory_access.clone())),
        directory_access: directory_access.clone(),
    });
    let path_to_string = |path: &Path| path.to_string_lossy().into_owned();
    let state = AppState {
        configuration: Arc::new(Configuration {
            workspace_path: directory_access.workspace().map(path_to_string),
            home_dir: path_to_string(directory_access.home()),
            root_dir: directory_access.root().map(path_to_string),
            rpc_available: projects.is_some(),
            auth_required: authentication.is_required(),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
        }),
        projects: projects.clone(),
    };

    let server = server.serve(router(web_assets, authentication, state).into_make_service());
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
    if let Some(projects) = projects {
        projects.process_bridge.stop().await;
        projects.pty_manager.close_all().await;
        projects.session_pool.stop().await;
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

fn router(web_assets: WebAssets, authentication: Arc<Authentication>, state: AppState) -> Router {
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
        .route("/api/fs/list", get(list_directory))
        .route_layer(from_fn_with_state(
            authentication.clone(),
            authentication::require_trusted_host,
        ))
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
        .fallback_service(get(web_assets::serve).with_state(Arc::new(web_assets)))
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
        .layer(SetResponseHeaderLayer::if_not_present(
            CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        ))
}

async fn configuration(State(state): State<AppState>) -> Response {
    // Agents can be installed while the server runs, so reloading the page has to find them.
    let detected_agents = if state.projects.is_some() {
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

async fn list_directory(
    State(state): State<AppState>,
    Query(parameters): Query<ListParameters>,
) -> Response {
    let Some(projects) = state.projects else {
        return missing_remote_server();
    };
    let listing = tokio::task::spawn_blocking(move || {
        projects
            .directory_access
            .list(parameters.path.as_deref(), parameters.include_hidden)
    })
    .await;
    match listing {
        Ok(Ok(listing)) => Json(listing).into_response(),
        Ok(Err(error)) => {
            let status = match &error {
                AccessError::Invalid(_) | AccessError::NotDirectory(_) => StatusCode::BAD_REQUEST,
                AccessError::Forbidden(_) => StatusCode::FORBIDDEN,
                AccessError::NotFound(_) => StatusCode::NOT_FOUND,
                AccessError::Other(_, error)
                    if error.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    StatusCode::FORBIDDEN
                }
                AccessError::Other(..) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, error.to_string()).into_response()
        }
        Err(error) => {
            log::error!("failed to list a directory: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn upgrade_rpc_websocket(
    State(state): State<AppState>,
    Query(parameters): Query<RpcParameters>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let session = match parameters.session {
        Some(id) if id == SHARED_SESSION => SessionRequest::Shared,
        Some(id) if parameters.resume => SessionRequest::Resume(id),
        Some(id) => SessionRequest::New(id),
        None => SessionRequest::Shared,
    };
    let Some(projects) = state.projects else {
        return missing_remote_server();
    };
    upgrade
        .max_message_size(MAXIMUM_RPC_MESSAGE_SIZE)
        .max_frame_size(MAXIMUM_RPC_MESSAGE_SIZE)
        .on_upgrade(|socket| async move { projects.session_pool.serve(socket, session).await })
}

async fn upgrade_pty_websocket(
    State(state): State<AppState>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(projects) = state.projects else {
        return missing_remote_server();
    };
    upgrade.on_upgrade(|socket| pty_bridge::serve(socket, projects.pty_manager))
}

async fn upgrade_process_websocket(
    State(state): State<AppState>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(projects) = state.projects else {
        return missing_remote_server();
    };
    upgrade
        .max_message_size(MAXIMUM_PROCESS_MESSAGE_SIZE)
        .max_frame_size(MAXIMUM_PROCESS_MESSAGE_SIZE)
        .on_upgrade(|socket| async move { projects.process_bridge.serve(socket).await })
}

fn missing_remote_server() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "zed_web_server could not find remote-server. Pass its path with --remote-server-bin",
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
