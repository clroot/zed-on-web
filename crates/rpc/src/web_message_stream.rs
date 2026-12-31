use crate::proto::Envelope;
use futures::{SinkExt as _, StreamExt as _};
use web_time::Instant;

/// A message of a [`Connection`](crate::Connection).
///
/// Native connections exchange WebSocket frames with zstd-compressed envelopes. Neither the
/// WebSocket library nor zstd builds for browsers, so there the owner of the connection is
/// responsible for how messages are framed.
#[derive(Debug)]
pub enum Message {
    Envelope(Envelope),
    Ping,
    Pong,
}

/// A stream of protobuf messages.
pub struct MessageStream<S> {
    stream: S,
}

impl<S> MessageStream<S> {
    pub fn new(stream: S) -> Self {
        Self { stream }
    }
}

impl<S> MessageStream<S>
where
    S: futures::Sink<Message, Error = anyhow::Error> + Unpin,
{
    pub async fn write(&mut self, message: Message) -> anyhow::Result<()> {
        self.stream.send(message).await
    }
}

impl<S> MessageStream<S>
where
    S: futures::Stream<Item = anyhow::Result<Message>> + Unpin,
{
    pub async fn read(&mut self) -> anyhow::Result<(Message, Instant)> {
        match self.stream.next().await {
            Some(message) => Ok((message?, Instant::now())),
            None => anyhow::bail!("connection closed"),
        }
    }
}
