//! The messages of `zed_web_server`'s `/ws/process` endpoint, which runs a program with plain
//! pipes instead of a terminal. They are sent as text, while binary messages carry the program's
//! standard input and output unchanged.
//!
//! A connection serves one process, which ends with it.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessCommand {
    pub program: String,
    #[serde(default)]
    pub arguments: Vec<String>,
    /// Extends the server's own environment.
    #[serde(default)]
    pub environment: HashMap<String, String>,
    /// The workspace, if missing.
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProcessClientMessage {
    /// Answered with `Spawned` or `Failed`. It has to be the first message.
    Spawn {
        #[serde(flatten)]
        command: ProcessCommand,
    },
    /// Closes the standard input, while the output is still received.
    CloseInput,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProcessServerMessage {
    Spawned,
    /// The process could not be started.
    Failed {
        message: String,
    },
    /// A line of the standard error, without its line break.
    ErrorOutput {
        line: String,
    },
    /// Follows the last output. The code is missing if a signal ended the process.
    Exited {
        exit_code: Option<i32>,
    },
}

/// Splits output that arrives in arbitrary pieces into lines, without their line breaks.
#[derive(Default)]
pub struct LineSplitter {
    partial_line: Vec<u8>,
}

impl LineSplitter {
    /// Returns the lines that `bytes` completes.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        for piece in bytes.split_inclusive(|byte| *byte == b'\n') {
            self.partial_line.extend_from_slice(piece);
            if piece.ends_with(b"\n") {
                let mut line = std::mem::take(&mut self.partial_line);
                line.pop();
                if line.ends_with(b"\r") {
                    line.pop();
                }
                lines.push(line);
            }
        }
        lines
    }

    /// Returns the last line if it has no line break.
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        let line = std::mem::take(&mut self.partial_line);
        (!line.is_empty()).then_some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_messages_are_flat_json_objects() -> serde_json::Result<()> {
        assert_eq!(
            serde_json::from_str::<ProcessClientMessage>(r#"{"type":"spawn","program":"agent"}"#)?,
            ProcessClientMessage::Spawn {
                command: ProcessCommand {
                    program: "agent".into(),
                    ..ProcessCommand::default()
                }
            }
        );
        assert_eq!(
            serde_json::to_string(&ProcessServerMessage::Exited { exit_code: None })?,
            r#"{"type":"exited","exit_code":null}"#
        );
        Ok(())
    }

    #[test]
    fn test_lines_are_independent_of_how_output_is_divided() {
        let output = "{\"text\":\"안녕하세요\"}\r\n\n{\"id\":1}\nend".as_bytes();
        for piece_len in 1..=output.len() {
            let mut splitter = LineSplitter::default();
            let mut lines = Vec::new();
            for piece in output.chunks(piece_len) {
                lines.extend(splitter.push(piece));
            }
            lines.extend(splitter.finish());
            let expected: [&[u8]; 4] = [
                "{\"text\":\"안녕하세요\"}".as_bytes(),
                b"",
                b"{\"id\":1}",
                b"end",
            ];
            assert_eq!(lines, expected, "pieces of {piece_len} bytes");
            assert_eq!(splitter.finish(), None);
        }
    }
}
