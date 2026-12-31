//! Zed's remote server protocol over a message transport that works in browsers.

#[cfg(target_family = "wasm")]
mod process_client;
mod process_protocol;
#[cfg(target_family = "wasm")]
mod pty_client;
mod pty_protocol;
mod remote_buffer;
mod rpc_session;
#[cfg(target_family = "wasm")]
mod websocket_channel;
#[cfg(target_family = "wasm")]
mod websocket_client;

#[cfg(target_family = "wasm")]
pub use process_client::{ProcessClient, ProcessExit, ProcessGuard};
pub use process_protocol::{
    LineSplitter, ProcessClientMessage, ProcessCommand, ProcessServerMessage,
};
#[cfg(target_family = "wasm")]
pub use pty_client::{PtyClient, PtyEvent, PtyRequest, list_ptys};
pub use pty_protocol::{
    PTY_SCROLLBACK_CAPACITY, PtyClientMessage, PtyCommand, PtyDescription, PtyServerMessage,
    PtySize,
};
pub use remote_buffer::{RemoteBuffer, TextEdit};
pub use rpc_session::{Attachment, IncomingMessage, RpcSession};
#[cfg(target_family = "wasm")]
pub use websocket_channel::{WebSocketChannel, WebSocketMessage, wait};
#[cfg(target_family = "wasm")]
pub use websocket_client::{WebSocketRpcClient, same_origin_url};

/// The close code `zed_web_server` uses when a newer connection takes over the session.
/// Reconnecting after it would make two open tabs steal the session from each other forever.
pub const CLOSE_CODE_REPLACED: u16 = 4001;

/// The close code `zed_web_server` uses when a client wants to resume a session, but the remote
/// server that held its state has exited or belongs to another session.
pub const CLOSE_CODE_SESSION_LOST: u16 = 4002;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected(Attachment),
    /// The connection was lost, and another attempt follows.
    Reconnecting {
        reason: String,
    },
    /// The connection was lost, and only an explicit request starts another attempt.
    Disconnected {
        reason: String,
    },
}
