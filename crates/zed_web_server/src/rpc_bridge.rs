use std::{borrow::Cow, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures::{SinkExt as _, Stream, StreamExt as _, stream::SplitSink};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::UnixStream,
    sync::{Mutex, watch},
};

use crate::{
    directory_access::DirectoryAccess,
    remote_server::{RemoteServer, RemoteServerStreams, SessionRequest},
};

/// These tell the client not to reconnect by itself. Keep them in sync with `web_transport`.
pub const CLOSE_CODE_REPLACED: u16 = 4001;
pub const CLOSE_CODE_SESSION_LOST: u16 = 4002;
pub const CLOSE_CODE_NORMAL: u16 = 1000;
pub const CLOSE_CODE_INTERNAL_ERROR: u16 = 1011;
/// The protocol limits close reasons to 123 bytes.
const MAXIMUM_CLOSE_REASON_LEN: usize = 123;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Connects one browser at a time to the remote server. The newest one wins.
pub struct RpcBridge {
    remote_server: RemoteServer,
    directory_access: Arc<DirectoryAccess>,
    newest_connection: watch::Sender<u64>,
    active_connection: Mutex<()>,
}

enum Outcome {
    Replaced,
    SessionLost,
    Disconnected,
}

impl RpcBridge {
    pub fn new(remote_server: RemoteServer, directory_access: Arc<DirectoryAccess>) -> Self {
        Self {
            remote_server,
            directory_access,
            newest_connection: watch::Sender::new(0),
            active_connection: Mutex::new(()),
        }
    }

    pub async fn is_running(&self) -> bool {
        self.remote_server.is_running().await
    }

    pub async fn stop(&self) -> Result<()> {
        self.remote_server.stop().await
    }

    pub async fn serve(&self, mut socket: WebSocket, session: SessionRequest) {
        let (code, reason) = match self.forward_messages(&mut socket, session).await {
            Ok(Outcome::Replaced) => {
                log::info!("RPC connection replaced by a newer one");
                (CLOSE_CODE_REPLACED, "replaced by a newer connection".into())
            }
            Ok(Outcome::SessionLost) => {
                log::info!("RPC connection refused, because its session is gone");
                (CLOSE_CODE_SESSION_LOST, "the session has ended".into())
            }
            Ok(Outcome::Disconnected) => {
                log::info!("RPC connection closed");
                (CLOSE_CODE_NORMAL, String::new())
            }
            Err(error) => {
                log::warn!("RPC connection failed: {error:#}");
                (CLOSE_CODE_INTERNAL_ERROR, format!("{error:#}"))
            }
        };
        close_socket(&mut socket, code, reason).await;
    }

    async fn forward_messages(
        &self,
        socket: &mut WebSocket,
        session: SessionRequest,
    ) -> Result<Outcome> {
        let mut newest_connection = self.newest_connection.subscribe();
        let mut connection = 0;
        self.newest_connection.send_modify(|newest_connection| {
            *newest_connection += 1;
            connection = *newest_connection;
        });

        // The remote server only accepts a connection once the previous one is closed. Holding
        // this until the streams are dropped keeps the two from overlapping.
        let _active_connection = self.active_connection.lock().await;
        if *newest_connection.borrow() != connection {
            return Ok(Outcome::Replaced);
        }
        let Some(streams) = self.remote_server.connect(session).await? else {
            return Ok(Outcome::SessionLost);
        };
        log::info!("RPC connection established");

        tokio::select! {
            result = newest_connection.wait_for(|newest| *newest != connection) => {
                result.context("the bridge has shut down")?;
                Ok(Outcome::Replaced)
            }
            result = forward(socket, streams, &self.directory_access) => result.map(|()| Outcome::Disconnected),
        }
    }
}

pub async fn close_socket(socket: &mut WebSocket, code: u16, mut reason: String) {
    reason.truncate(reason.floor_char_boundary(MAXIMUM_CLOSE_REASON_LEN));
    let close = socket.send(Message::Close(Some(CloseFrame {
        code,
        reason: Cow::Owned(reason),
    })));
    match tokio::time::timeout(CLOSE_TIMEOUT, close).await {
        Ok(Ok(())) => {}
        // This is the usual outcome when the browser is the one that disconnected.
        Ok(Err(error)) => log::debug!("could not send a close frame: {error}"),
        Err(_) => log::debug!("timed out sending a close frame"),
    }
}

/// Returns once the browser disconnects.
async fn forward(
    socket: &mut WebSocket,
    streams: RemoteServerStreams,
    directory_access: &DirectoryAccess,
) -> Result<()> {
    let (to_browser, from_browser) = socket.split();
    tokio::select! {
        result = forward_to_server(from_browser, streams.stdin, directory_access) => result,
        result = forward_to_browser(streams.stdout, to_browser) => result,
        never = forward_logs(streams.stderr) => match never {},
    }
}

async fn forward_to_server(
    mut from_browser: impl Stream<Item = Result<Message, axum::Error>> + Unpin,
    mut stdin: UnixStream,
    directory_access: &DirectoryAccess,
) -> Result<()> {
    while let Some(message) = from_browser.next().await {
        match message.context("failed to receive a message from the browser")? {
            Message::Binary(payload) => {
                let payload = directory_access.restrict_message(payload)?;
                let length =
                    u32::try_from(payload.len()).context("the browser's message is too long")?;
                stdin
                    .write_all(&length.to_le_bytes())
                    .await
                    .context("remote-server closed the connection")?;
                stdin
                    .write_all(&payload)
                    .await
                    .context("remote-server closed the connection")?;
                stdin.flush().await?;
            }
            Message::Text(_) => log::warn!("ignoring a text message on the RPC connection"),
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }
    Ok(())
}

async fn forward_to_browser(
    stdout: UnixStream,
    mut to_browser: SplitSink<&mut WebSocket, Message>,
) -> Result<()> {
    let mut stdout = BufReader::new(stdout);
    loop {
        let length = stdout
            .read_u32_le()
            .await
            .context("remote-server closed the connection")?;
        let mut payload = vec![0; length as usize];
        stdout
            .read_exact(&mut payload)
            .await
            .context("remote-server closed the connection")?;
        to_browser
            .send(Message::Binary(payload))
            .await
            .context("failed to send a message to the browser")?;
    }
}

/// Never returns, because losing the logs is no reason to close the connection.
async fn forward_logs(stderr: UnixStream) -> std::convert::Infallible {
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        match stderr.read_until(b'\n', &mut line).await {
            Ok(0) => break,
            Ok(_) => log::debug!(
                target: "remote_server",
                "{}",
                String::from_utf8_lossy(&line).trim_end()
            ),
            Err(error) => {
                log::warn!("failed to read the logs of remote-server: {error}");
                break;
            }
        }
    }
    std::future::pending().await
}
