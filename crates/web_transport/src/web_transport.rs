//! Zed's remote server protocol over a message transport that works in browsers.

mod remote_buffer;
mod rpc_session;
#[cfg(target_family = "wasm")]
mod websocket_client;

pub use remote_buffer::{RemoteBuffer, TextEdit};
pub use rpc_session::{Attachment, IncomingMessage, RpcSession};
#[cfg(target_family = "wasm")]
pub use websocket_client::{WebSocketRpcClient, same_origin_url};

/// The close code `zed_web_server` uses when a newer connection takes over the session.
/// Reconnecting after it would make two open tabs steal the session from each other forever.
pub const CLOSE_CODE_REPLACED: u16 = 4001;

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
