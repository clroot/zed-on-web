//! The messages of `zed_web_server`'s `/ws/pty` endpoint. They are sent as text, while binary
//! messages carry the terminal's input and output.
//!
//! A connection serves one terminal, which the client picks by sending `Create` or `Attach`. The
//! output is addressed by its offset since the terminal was created, so that a client that
//! reconnects only receives what it missed.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// How much recent output the server keeps for clients that attach later. It is also how much
/// output a client may leave unacknowledged before the server stops reading from the terminal.
pub const PTY_SCROLLBACK_CAPACITY: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtySize {
    #[serde(rename = "cols")]
    pub columns: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PtyCommand {
    /// The workspace, if missing.
    pub cwd: Option<String>,
    /// The user's login shell, if missing.
    pub program: Option<String>,
    pub arguments: Vec<String>,
    pub environment: HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PtyClientMessage {
    /// Answered with `Listed`.
    List,
    /// Answered with `Created`, and then the output from offset zero.
    Create {
        #[serde(flatten)]
        command: PtyCommand,
        #[serde(flatten)]
        size: PtySize,
    },
    /// Answered with `Attached`, and then the output from the offset in it.
    Attach {
        pty_id: String,
        #[serde(flatten)]
        size: PtySize,
        /// The end of the output that the client already has.
        #[serde(default)]
        offset: Option<u64>,
    },
    Resize {
        #[serde(flatten)]
        size: PtySize,
    },
    /// Reports that the client has processed the output up to `offset`.
    Acknowledge { offset: u64 },
    /// Answered with `Pong`, because browsers can't send the protocol's own pings.
    Ping,
    /// Ends the terminal and its processes. Only closing the connection keeps them running.
    Close,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PtyServerMessage {
    Listed {
        ptys: Vec<PtyDescription>,
    },
    Created {
        pty_id: String,
    },
    Attached {
        pty_id: String,
        offset: u64,
        /// How much of the output that follows was produced before the client attached.
        replay_length: u64,
    },
    NotFound {
        pty_id: String,
    },
    /// The request could not be fulfilled.
    Failed {
        message: String,
    },
    Pong,
    /// Follows the last output. The code is missing if a signal ended the process.
    Exited {
        exit_code: Option<i32>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyDescription {
    pub pty_id: String,
    pub cwd: String,
    pub is_attached: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_messages_are_flat_json_objects() -> serde_json::Result<()> {
        let size = PtySize {
            columns: 80,
            rows: 24,
        };
        assert_eq!(
            serde_json::from_str::<PtyClientMessage>(r#"{"type":"create","cols":80,"rows":24}"#)?,
            PtyClientMessage::Create {
                command: PtyCommand::default(),
                size,
            }
        );
        assert_eq!(
            serde_json::from_str::<PtyClientMessage>(
                r#"{"type":"attach","pty_id":"a","cols":80,"rows":24}"#
            )?,
            PtyClientMessage::Attach {
                pty_id: "a".into(),
                size,
                offset: None,
            }
        );
        assert_eq!(
            serde_json::to_string(&PtyClientMessage::Resize { size })?,
            r#"{"type":"resize","cols":80,"rows":24}"#
        );
        assert_eq!(
            serde_json::to_string(&PtyServerMessage::Exited { exit_code: Some(3) })?,
            r#"{"type":"exited","exit_code":3}"#
        );
        Ok(())
    }
}
