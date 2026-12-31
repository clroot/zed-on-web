use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use axum::{
    Router,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    http::{HeaderName, HeaderValue},
    response::Response,
    routing::get,
};
use clap::Parser;
use tower_http::{
    services::{ServeDir, ServeFile},
    set_header::SetResponseHeaderLayer,
};

/// Serves the zed-on-web client and its WebSocket endpoint.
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

    let address = SocketAddr::new(arguments.bind, arguments.port);
    let server = axum::Server::try_bind(&address)
        .with_context(|| format!("failed to listen on {address}"))?
        .serve(router(&arguments.dist_dir).into_make_service());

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
    tokio::select! {
        result = server => result.context("server failed"),
        result = tokio::signal::ctrl_c() => result.context("failed to listen for Ctrl-C"),
    }
}

fn router(dist_dir: &Path) -> Router {
    let static_files =
        ServeDir::new(dist_dir).fallback(ServeFile::new(dist_dir.join("index.html")));
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/ws", get(upgrade_websocket))
        .fallback_service(static_files)
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("cross-origin-opener-policy"),
            HeaderValue::from_static("same-origin"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            HeaderName::from_static("cross-origin-embedder-policy"),
            HeaderValue::from_static("require-corp"),
        ))
}

async fn upgrade_websocket(upgrade: WebSocketUpgrade) -> Response {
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
