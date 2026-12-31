use anyhow::{Context as _, Result, bail};
use futures::{
    StreamExt as _,
    channel::{mpsc, oneshot},
    select_biased,
};

use crate::{
    LineSplitter, ProcessClientMessage, ProcessCommand, ProcessServerMessage,
    websocket_channel::open,
    websocket_client::{Socket, SocketEvent, same_origin_url},
};

const PROCESS_PATH: &str = "/ws/process";

/// A process on the server. It starts in the background, so that failing to do so is reported by
/// `exit`.
pub struct ProcessClient {
    /// Dropping it closes the process's standard input.
    pub input: mpsc::UnboundedSender<Vec<u8>>,
    /// The lines of the standard output, without their line breaks.
    pub output: mpsc::UnboundedReceiver<Vec<u8>>,
    /// The lines of the standard error, without their line breaks.
    pub error_output: mpsc::UnboundedReceiver<String>,
    pub exit: oneshot::Receiver<Result<ProcessExit>>,
    pub guard: ProcessGuard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessExit {
    /// Missing if a signal ended the process, or if the connection to it was lost.
    pub code: Option<i32>,
}

/// Ends the process and all that it started when dropped.
pub struct ProcessGuard {
    _kill_sender: oneshot::Sender<()>,
}

struct ProcessStreams {
    input: mpsc::UnboundedReceiver<Vec<u8>>,
    output: mpsc::UnboundedSender<Vec<u8>>,
    error_output: mpsc::UnboundedSender<String>,
}

impl ProcessClient {
    pub fn spawn(command: ProcessCommand) -> Self {
        let (input_sender, input) = mpsc::unbounded();
        let (output, output_receiver) = mpsc::unbounded();
        let (error_output, error_output_receiver) = mpsc::unbounded();
        let (exit_sender, exit) = oneshot::channel();
        let (kill_sender, mut killed) = oneshot::channel::<()>();
        wasm_bindgen_futures::spawn_local(async move {
            let streams = ProcessStreams {
                input,
                output,
                error_output,
            };
            let result = select_biased! {
                _ = killed => return,
                result = Box::pin(futures::FutureExt::fuse(run(command, streams))) => result,
            };
            if exit_sender.send(result).is_err() {
                log::debug!("nothing waits for the process to exit anymore");
            }
        });
        Self {
            input: input_sender,
            output: output_receiver,
            error_output: error_output_receiver,
            exit,
            guard: ProcessGuard {
                _kill_sender: kill_sender,
            },
        }
    }
}

/// Only fails if the process did not start.
async fn run(command: ProcessCommand, streams: ProcessStreams) -> Result<ProcessExit> {
    let program = command.program.clone();
    let (socket, mut events) = open(&same_origin_url(PROCESS_PATH)?).await?;
    send(&socket, &ProcessClientMessage::Spawn { command })?;
    match events
        .next()
        .await
        .context("the socket has no more events")?
    {
        SocketEvent::Text(text) => match serde_json::from_str(&text)? {
            ProcessServerMessage::Spawned => {}
            ProcessServerMessage::Failed { message } => bail!("{message}"),
            message => bail!("received {message:?} before the process started"),
        },
        SocketEvent::Closed { reason, .. } => bail!("the connection was closed: {reason}"),
        SocketEvent::Opened | SocketEvent::Message(_) => bail!("received an unexpected message"),
    }

    let error_output = streams.error_output.clone();
    match forward(&socket, events, streams).await {
        Ok(exit) => Ok(exit),
        Err(error) => {
            log::warn!("lost the connection to {program}: {error:#}");
            // This is where users are told why a process ended.
            let line = format!("The connection to the server was lost: {error:#}");
            if error_output.unbounded_send(line).is_err() {
                log::debug!("nothing reads the error output of {program} anymore");
            }
            Ok(ProcessExit { code: None })
        }
    }
}

async fn forward(
    socket: &Socket,
    mut events: mpsc::UnboundedReceiver<SocketEvent>,
    mut streams: ProcessStreams,
) -> Result<ProcessExit> {
    let mut splitter = LineSplitter::default();
    let mut is_input_open = true;
    loop {
        let event = if is_input_open {
            select_biased! {
                event = events.next() => event,
                input = streams.input.next() => {
                    match input {
                        Some(input) => socket.send(&input)?,
                        None => {
                            is_input_open = false;
                            send(socket, &ProcessClientMessage::CloseInput)?;
                        }
                    }
                    continue;
                }
            }
        } else {
            events.next().await
        };
        match event.context("the socket has no more events")? {
            SocketEvent::Opened => {}
            SocketEvent::Message(bytes) => {
                for line in splitter.push(&bytes) {
                    emit(&streams.output, line);
                }
            }
            SocketEvent::Text(text) => match serde_json::from_str(&text)? {
                ProcessServerMessage::ErrorOutput { line } => emit(&streams.error_output, line),
                ProcessServerMessage::Exited { exit_code } => {
                    if let Some(line) = splitter.finish() {
                        emit(&streams.output, line);
                    }
                    return Ok(ProcessExit { code: exit_code });
                }
                message => bail!("received an unexpected message: {message:?}"),
            },
            SocketEvent::Closed { code, reason } => bail!("closed with code {code} {reason}"),
        }
    }
}

fn send(socket: &Socket, message: &ProcessClientMessage) -> Result<()> {
    socket.send_text(&serde_json::to_string(message)?)
}

fn emit<T>(sender: &mpsc::UnboundedSender<T>, line: T) {
    if sender.unbounded_send(line).is_err() {
        log::debug!("nothing reads the output of the process anymore");
    }
}
