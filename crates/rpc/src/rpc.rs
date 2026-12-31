pub mod auth;
mod conn;
#[cfg_attr(target_family = "wasm", path = "web_message_stream.rs")]
mod message_stream;
mod notification;
mod peer;

pub use conn::Connection;
#[cfg(target_family = "wasm")]
pub use message_stream::Message;
pub use notification::*;
pub use peer::*;
pub use proto;
pub use proto::{Receipt, TypedEnvelope, error::*};
mod macros;

#[cfg(feature = "gpui")]
mod proto_client;
#[cfg(feature = "gpui")]
pub use proto_client::*;

pub const PROTOCOL_VERSION: u32 = 68;
