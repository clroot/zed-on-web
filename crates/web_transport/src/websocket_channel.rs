use std::{future::Future, pin::pin, time::Duration};

use anyhow::{Context as _, Result, bail};
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    select_biased,
};

use crate::websocket_client::{CONNECT_TIMEOUT, Socket, SocketEvent, sleep};

/// An open WebSocket whose ends can move between threads, unlike the browser's own handle.
/// Dropping `outgoing` closes it.
pub struct WebSocketChannel {
    pub incoming: mpsc::UnboundedReceiver<WebSocketMessage>,
    pub outgoing: mpsc::UnboundedSender<Vec<u8>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WebSocketMessage {
    Binary(Vec<u8>),
    /// The last message of every connection that wasn't closed by this end.
    Closed {
        code: u16,
        reason: String,
    },
}

impl WebSocketChannel {
    /// Resolves once the socket is open.
    pub fn connect(url: String) -> impl Future<Output = Result<Self>> + Send + 'static {
        let (result_sender, result) = oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let (socket, events) = match open(&url).await {
                Ok(connection) => connection,
                Err(error) => {
                    if result_sender.send(Err(error)).is_err() {
                        log::debug!("nothing waits for the connection to {url} anymore");
                    }
                    return;
                }
            };
            let (incoming_sender, incoming) = mpsc::unbounded();
            let (outgoing, outgoing_receiver) = mpsc::unbounded();
            if result_sender.send(Ok(Self { incoming, outgoing })).is_ok()
                && let Err(error) =
                    forward(&socket, events, incoming_sender, outgoing_receiver).await
            {
                log::warn!("the connection to {url} failed: {error:#}");
            }
        });
        async move { result.await.context("the connection attempt was dropped")? }
    }
}

/// Resolves after `duration`, or later while the browser throttles the page.
pub fn wait(duration: Duration) -> impl Future<Output = ()> + Send + 'static {
    let (sender, receiver) = oneshot::channel::<()>();
    wasm_bindgen_futures::spawn_local(async move {
        sleep(duration).await;
        drop(sender);
    });
    receiver.map(drop)
}

pub(crate) async fn open(url: &str) -> Result<(Socket, mpsc::UnboundedReceiver<SocketEvent>)> {
    let (socket, mut events) = Socket::open(url)?;
    let mut timeout = pin!(sleep(CONNECT_TIMEOUT).fuse());
    select_biased! {
        event = events.next() => match event.context("the socket has no events")? {
            SocketEvent::Opened => Ok((socket, events)),
            SocketEvent::Closed { code, reason } if reason.is_empty() => {
                bail!("could not reach the server (code {code})")
            }
            SocketEvent::Closed { reason, .. } => bail!("could not reach the server: {reason}"),
            SocketEvent::Message(_) | SocketEvent::Text(_) => bail!("received a message before the socket was open"),
        },
        _ = timeout => bail!("timed out connecting to the server"),
    }
}

async fn forward(
    socket: &Socket,
    mut events: mpsc::UnboundedReceiver<SocketEvent>,
    incoming: mpsc::UnboundedSender<WebSocketMessage>,
    mut outgoing: mpsc::UnboundedReceiver<Vec<u8>>,
) -> Result<()> {
    loop {
        let message = select_biased! {
            event = events.next() => match event.context("the socket has no more events")? {
                SocketEvent::Opened => continue,
                SocketEvent::Text(_) => {
                    log::warn!("ignoring a WebSocket message that is not binary");
                    continue;
                }
                SocketEvent::Message(bytes) => WebSocketMessage::Binary(bytes),
                SocketEvent::Closed { code, reason } => WebSocketMessage::Closed { code, reason },
            },
            message = outgoing.next() => match message {
                Some(message) => {
                    socket.send(&message)?;
                    continue;
                }
                None => return Ok(()),
            },
        };
        let is_closed = matches!(message, WebSocketMessage::Closed { .. });
        if incoming.unbounded_send(message).is_err() || is_closed {
            return Ok(());
        }
    }
}
