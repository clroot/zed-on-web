use std::{future::Future, pin::pin, time::Duration};

use anyhow::{Context as _, Result, anyhow};
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    future::{self, AbortHandle, Either},
    select_biased,
};
use wasm_bindgen::{JsCast as _, JsValue, prelude::Closure};
use web_sys::{BinaryType, CloseEvent, Event, MessageEvent, WebSocket};

use crate::{CLOSE_CODE_REPLACED, ConnectionState, RpcSession};

const MINIMUM_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAXIMUM_RECONNECT_DELAY: Duration = Duration::from_secs(15);
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);

/// Keeps an [`RpcSession`] attached to a WebSocket, reopening it whenever it closes.
pub struct WebSocketRpcClient {
    session: RpcSession,
    reconnect_requests: mpsc::UnboundedSender<()>,
    abort_handle: AbortHandle,
}

impl WebSocketRpcClient {
    /// Starts connecting to `url`. The returned stream reports every change of the state.
    pub fn connect(url: String) -> (Self, mpsc::UnboundedReceiver<ConnectionState>) {
        let session = RpcSession::new((js_sys::Math::random() * f64::from(u32::MAX)) as u32);
        let (state_sender, state_receiver) = mpsc::unbounded();
        let (reconnect_requests, reconnect_receiver) = mpsc::unbounded();
        let connection = Connection {
            url,
            session: session.clone(),
            states: state_sender,
            reconnect_requests: reconnect_receiver,
        };
        let (task, abort_handle) = future::abortable(connection.run());
        wasm_bindgen_futures::spawn_local(task.map(drop));
        (
            Self {
                session,
                reconnect_requests,
                abort_handle,
            },
            state_receiver,
        )
    }

    pub fn session(&self) -> &RpcSession {
        &self.session
    }

    /// Replaces the current connection, or starts the next attempt without waiting.
    pub fn reconnect(&self) {
        if self.reconnect_requests.unbounded_send(()).is_err() {
            log::error!("the WebSocket client has stopped");
        }
    }
}

impl Drop for WebSocketRpcClient {
    fn drop(&mut self) {
        self.abort_handle.abort();
        self.session.detach();
    }
}

struct Connection {
    url: String,
    session: RpcSession,
    states: mpsc::UnboundedSender<ConnectionState>,
    reconnect_requests: mpsc::UnboundedReceiver<()>,
}

enum Disconnection {
    Requested,
    Replaced,
    Lost(String),
}

impl Connection {
    async fn run(mut self) {
        let mut reconnect_delay = MINIMUM_RECONNECT_DELAY;
        loop {
            self.report(ConnectionState::Connecting);
            let mut has_attached = false;
            let disconnection = self
                .run_socket(&mut has_attached)
                .await
                .unwrap_or_else(|error| Disconnection::Lost(format!("{error:#}")));
            self.session.detach();
            if has_attached {
                reconnect_delay = MINIMUM_RECONNECT_DELAY;
            }

            match disconnection {
                Disconnection::Requested => {}
                Disconnection::Replaced => {
                    self.report(ConnectionState::Disconnected {
                        reason: "The workspace was opened in another tab or device".into(),
                    });
                    if self.reconnect_requests.next().await.is_none() {
                        return;
                    }
                }
                Disconnection::Lost(reason) => {
                    log::warn!("RPC connection lost: {reason}");
                    self.report(ConnectionState::Reconnecting { reason });
                    let sleep = pin!(sleep(reconnect_delay));
                    reconnect_delay = (reconnect_delay * 2).min(MAXIMUM_RECONNECT_DELAY);
                    if let Either::Right((None, _)) =
                        future::select(sleep, self.reconnect_requests.next()).await
                    {
                        return;
                    }
                }
            }
        }
    }

    fn report(&self, state: ConnectionState) {
        if self.states.unbounded_send(state).is_err() {
            log::debug!("nothing observes the state of the RPC connection");
        }
    }

    async fn run_socket(&mut self, has_attached: &mut bool) -> Result<Disconnection> {
        let (socket, mut events) = Socket::open(&self.url)?;
        let (outgoing_sender, mut outgoing) = mpsc::unbounded();
        let mut outgoing_sender = Some(outgoing_sender);

        let mut attachment = Either::Left(future::pending()).fuse();
        let mut connect_timeout = pin!(sleep(CONNECT_TIMEOUT).fuse());
        let session = self.session.clone();
        let mut heartbeat = pin!(
            async move {
                loop {
                    sleep(HEARTBEAT_INTERVAL).await;
                    let response = session.request(proto::Ping {});
                    let timeout = pin!(sleep(HEARTBEAT_TIMEOUT));
                    match future::select(response, timeout).await {
                        Either::Left((Ok(_), _)) => {}
                        Either::Left((Err(error), _)) => return format!("{error:#}"),
                        Either::Right(_) => return "The server stopped responding".to_string(),
                    }
                }
            }
            .fuse()
        );

        loop {
            select_biased! {
                event = events.next() => match event.context("the socket has no more events")? {
                    SocketEvent::Opened => {
                        if let Some(outgoing_sender) = outgoing_sender.take() {
                            attachment =
                                Either::Right(self.session.attach(outgoing_sender)).fuse();
                        }
                    }
                    SocketEvent::Message(bytes) => {
                        // Skipping one bad message is better than dropping the connection, since
                        // the server would send the same message again on the next one.
                        if let Err(error) = self.session.handle_message(&bytes) {
                            log::error!("failed to handle a message from the server: {error:#}");
                        }
                    }
                    SocketEvent::Text(_) => {
                        log::warn!("ignoring a text message on the RPC connection");
                    }
                    SocketEvent::Closed { code: CLOSE_CODE_REPLACED, .. } => {
                        return Ok(Disconnection::Replaced);
                    }
                    SocketEvent::Closed { code, reason } if reason.is_empty() => {
                        return Ok(Disconnection::Lost(format!("Closed with code {code}")));
                    }
                    SocketEvent::Closed { reason, .. } => return Ok(Disconnection::Lost(reason)),
                },
                message = outgoing.select_next_some() => socket.send(&message)?,
                result = attachment => {
                    *has_attached = true;
                    self.report(ConnectionState::Connected(result?));
                }
                _ = connect_timeout => {
                    if !*has_attached {
                        return Ok(Disconnection::Lost("Timed out connecting".into()));
                    }
                }
                reason = heartbeat => {
                    if *has_attached {
                        return Ok(Disconnection::Lost(reason));
                    }
                }
                _ = self.reconnect_requests.select_next_some() => {
                    return Ok(Disconnection::Requested);
                }
            }
        }
    }
}

pub(crate) enum SocketEvent {
    Opened,
    Message(Vec<u8>),
    Text(String),
    Closed { code: u16, reason: String },
}

/// Owns a browser socket together with the callbacks it holds, detaching them before they drop.
pub(crate) struct Socket {
    socket: WebSocket,
    _on_open: Closure<dyn FnMut(Event)>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_close: Closure<dyn FnMut(CloseEvent)>,
}

impl Socket {
    pub(crate) fn open(url: &str) -> Result<(Self, mpsc::UnboundedReceiver<SocketEvent>)> {
        let socket = WebSocket::new(url)
            .map_err(describe_error)
            .with_context(|| format!("could not open {url}"))?;
        socket.set_binary_type(BinaryType::Arraybuffer);

        let (sender, receiver) = mpsc::unbounded();
        let on_open = event_callback(&sender, |_: Event| Some(SocketEvent::Opened));
        let on_message = event_callback(&sender, |event: MessageEvent| {
            let data = event.data();
            if let Some(text) = data.as_string() {
                return Some(SocketEvent::Text(text));
            }
            let Some(buffer) = data.dyn_ref::<js_sys::ArrayBuffer>() else {
                log::warn!("ignoring a WebSocket message of an unknown type");
                return None;
            };
            Some(SocketEvent::Message(
                js_sys::Uint8Array::new(buffer).to_vec(),
            ))
        });
        // An error event carries no details, and a close event always follows it.
        let on_close = event_callback(&sender, |event: CloseEvent| {
            Some(SocketEvent::Closed {
                code: event.code(),
                reason: event.reason(),
            })
        });
        socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        Ok((
            Self {
                socket,
                _on_open: on_open,
                _on_message: on_message,
                _on_close: on_close,
            },
            receiver,
        ))
    }

    pub(crate) fn send(&self, message: &[u8]) -> Result<()> {
        self.socket
            .send_with_u8_array(message)
            .map_err(describe_error)
            .context("could not send a message")
    }

    pub(crate) fn send_text(&self, message: &str) -> Result<()> {
        self.socket
            .send_with_str(message)
            .map_err(describe_error)
            .context("could not send a message")
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.socket.set_onopen(None);
        self.socket.set_onmessage(None);
        self.socket.set_onclose(None);
        if let Err(error) = self.socket.close() {
            log::error!("failed to close WebSocket: {:#}", describe_error(error));
        }
    }
}

fn event_callback<E: wasm_bindgen::convert::FromWasmAbi + 'static>(
    sender: &mpsc::UnboundedSender<SocketEvent>,
    convert: fn(E) -> Option<SocketEvent>,
) -> Closure<dyn FnMut(E)> {
    let sender = sender.clone();
    Closure::new(move |event: E| {
        if let Some(event) = convert(event)
            && sender.unbounded_send(event).is_err()
        {
            log::debug!("ignoring an event of a WebSocket that is no longer used");
        }
    })
}

/// Resolves after `duration`, or later while the browser throttles the page.
pub(crate) fn sleep(duration: Duration) -> impl Future<Output = ()> {
    let (sender, receiver) = oneshot::channel::<()>();
    let callback = Closure::once_into_js(move || drop(sender));
    let scheduled = web_sys::window()
        .context("no browser window is available")
        .and_then(|window| {
            window
                .set_timeout_with_callback_and_timeout_and_arguments_0(
                    callback.unchecked_ref(),
                    i32::try_from(duration.as_millis())?,
                )
                .map_err(describe_error)
        });
    async move {
        match scheduled {
            // The timer drops the sender, which is what ends the wait.
            Ok(_) => receiver.await.unwrap_or_default(),
            Err(error) => {
                log::error!("failed to schedule a timer: {error:#}");
                future::pending().await
            }
        }
    }
}

/// Resolves `path` against the page's origin, for use with a WebSocket.
pub fn same_origin_url(path: &str) -> Result<String> {
    let location = web_sys::window()
        .context("no browser window is available")?
        .location();
    let protocol = location.protocol().map_err(describe_error)?;
    let host = location.host().map_err(describe_error)?;
    let scheme = if protocol == "https:" { "wss" } else { "ws" };
    Ok(format!("{scheme}://{host}{path}"))
}

fn describe_error(error: JsValue) -> anyhow::Error {
    match error.dyn_ref::<js_sys::Error>() {
        Some(error) => anyhow!(String::from(error.message())),
        None => anyhow!("{error:?}"),
    }
}
