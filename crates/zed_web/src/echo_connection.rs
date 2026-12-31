use std::time::Duration;

use gpui::{Context, SharedString, Task};
use wasm_bindgen::prelude::*;
use web_sys::{BinaryType, CloseEvent, Event, MessageEvent, WebSocket};

const RECONNECT_DELAY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected,
    Disconnected,
}

/// A connection to the same-origin `/ws` echo endpoint that reopens itself after closing.
pub struct EchoConnection {
    state: ConnectionState,
    socket: Option<EchoSocket>,
    sent_count: usize,
    echo_count: usize,
    last_response: Option<SharedString>,
    last_error: Option<SharedString>,
    reconnect_task: Option<Task<()>>,
}

impl EchoConnection {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            state: ConnectionState::Disconnected,
            socket: None,
            sent_count: 0,
            echo_count: 0,
            last_response: None,
            last_error: None,
            reconnect_task: None,
        };
        this.open_socket(cx);
        this
    }

    pub fn state(&self) -> ConnectionState {
        self.state
    }

    pub fn sent_count(&self) -> usize {
        self.sent_count
    }

    pub fn echo_count(&self) -> usize {
        self.echo_count
    }

    pub fn last_response(&self) -> Option<&SharedString> {
        self.last_response.as_ref()
    }

    pub fn last_error(&self) -> Option<&SharedString> {
        self.last_error.as_ref()
    }

    pub fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.reconnect_task = None;
        self.open_socket(cx);
    }

    pub fn send(&mut self, text: &str, cx: &mut Context<Self>) {
        let result = match &self.socket {
            // `WebSocket::send` silently discards messages once the socket is closing.
            Some(socket) if self.state == ConnectionState::Connected => socket.send(text),
            _ => Err("Not connected".to_string()),
        };
        match result {
            Ok(()) => {
                self.sent_count += 1;
                self.last_error = None;
            }
            Err(error) => self.last_error = Some(error.into()),
        }
        cx.notify();
    }

    fn open_socket(&mut self, cx: &mut Context<Self>) {
        self.socket = None;
        match EchoSocket::open(cx) {
            Ok(socket) => {
                self.socket = Some(socket);
                self.state = ConnectionState::Connecting;
            }
            Err(error) => {
                self.last_error = Some(error.into());
                self.disconnected(cx);
            }
        }
        cx.notify();
    }

    fn disconnected(&mut self, cx: &mut Context<Self>) {
        self.state = ConnectionState::Disconnected;
        self.reconnect_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RECONNECT_DELAY).await;
            if let Err(error) = this.update(cx, |this, cx| this.open_socket(cx)) {
                log::debug!("not reconnecting to the echo server: {error:#}");
            }
        }));
        cx.notify();
    }

    fn on_open(&mut self, _: Event, cx: &mut Context<Self>) {
        self.state = ConnectionState::Connected;
        self.last_error = None;
        cx.notify();
    }

    fn on_message(&mut self, event: MessageEvent, cx: &mut Context<Self>) {
        let data = event.data();
        let response = if let Some(text) = data.as_string() {
            text
        } else if let Some(buffer) = data.dyn_ref::<js_sys::ArrayBuffer>() {
            format!("<{} binary bytes>", buffer.byte_length())
        } else {
            "<unsupported message type>".to_string()
        };
        self.echo_count += 1;
        self.last_response = Some(response.into());
        cx.notify();
    }

    fn on_error(&mut self, _: Event, cx: &mut Context<Self>) {
        // Browsers hide the cause from the page. A close event always follows.
        self.last_error = Some("WebSocket error (see the browser console)".into());
        cx.notify();
    }

    fn on_close(&mut self, event: CloseEvent, cx: &mut Context<Self>) {
        let reason = event.reason();
        let separator = if reason.is_empty() { "" } else { ": " };
        self.last_error =
            Some(format!("Closed with code {}{separator}{reason}", event.code()).into());
        // The socket is kept until the next attempt because its close handler is still running.
        self.disconnected(cx);
    }
}

/// Owns a browser socket together with the callbacks it holds, detaching them before they drop.
struct EchoSocket {
    socket: WebSocket,
    _on_open: Closure<dyn FnMut(Event)>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_error: Closure<dyn FnMut(Event)>,
    _on_close: Closure<dyn FnMut(CloseEvent)>,
}

impl EchoSocket {
    fn open(cx: &mut Context<EchoConnection>) -> Result<Self, String> {
        let url = socket_url()?;
        let socket = WebSocket::new(&url)
            .map_err(|error| format!("Could not open {url}: {}", describe_error(&error)))?;
        socket.set_binary_type(BinaryType::Arraybuffer);

        let on_open = event_callback(EchoConnection::on_open, cx);
        let on_message = event_callback(EchoConnection::on_message, cx);
        let on_error = event_callback(EchoConnection::on_error, cx);
        let on_close = event_callback(EchoConnection::on_close, cx);
        socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        socket.set_onerror(Some(on_error.as_ref().unchecked_ref()));
        socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));

        Ok(Self {
            socket,
            _on_open: on_open,
            _on_message: on_message,
            _on_error: on_error,
            _on_close: on_close,
        })
    }

    fn send(&self, text: &str) -> Result<(), String> {
        self.socket
            .send_with_str(text)
            .map_err(|error| format!("Could not send: {}", describe_error(&error)))
    }
}

impl Drop for EchoSocket {
    fn drop(&mut self) {
        self.socket.set_onopen(None);
        self.socket.set_onmessage(None);
        self.socket.set_onerror(None);
        self.socket.set_onclose(None);
        if let Err(error) = self.socket.close() {
            log::error!("failed to close WebSocket: {}", describe_error(&error));
        }
    }
}

fn event_callback<E: wasm_bindgen::convert::FromWasmAbi + 'static>(
    handler: fn(&mut EchoConnection, E, &mut Context<EchoConnection>),
    cx: &mut Context<EchoConnection>,
) -> Closure<dyn FnMut(E)> {
    let connection = cx.weak_entity();
    let mut cx = cx.to_async();
    Closure::new(move |event: E| {
        if let Err(error) = connection.update(&mut cx, |connection, cx| {
            handler(connection, event, cx);
        }) {
            log::error!("failed to handle WebSocket event: {error:#}");
        }
    })
}

fn socket_url() -> Result<String, String> {
    let location = web_sys::window()
        .ok_or("No browser window is available")?
        .location();
    let protocol = location.protocol().map_err(|error| {
        format!(
            "Could not read the page protocol: {}",
            describe_error(&error)
        )
    })?;
    let host = location
        .host()
        .map_err(|error| format!("Could not read the page host: {}", describe_error(&error)))?;
    let scheme = if protocol == "https:" { "wss" } else { "ws" };
    Ok(format!("{scheme}://{host}/ws"))
}

fn describe_error(error: &JsValue) -> String {
    match error.dyn_ref::<js_sys::Error>() {
        Some(error) => String::from(error.message()),
        None => format!("{error:?}"),
    }
}
