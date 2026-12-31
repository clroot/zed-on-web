use std::{future::Future, pin::pin, time::Duration};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    future::OptionFuture,
    select_biased,
};

use crate::{
    CLOSE_CODE_REPLACED, PTY_SCROLLBACK_CAPACITY, PtyClientMessage, PtyCommand, PtyDescription,
    PtyServerMessage, PtySize,
    websocket_channel::open,
    websocket_client::{Socket, SocketEvent, same_origin_url, sleep},
};

const PTY_PATH: &str = "/ws/pty";
const MINIMUM_RECONNECT_DELAY: Duration = Duration::from_millis(500);
const MAXIMUM_RECONNECT_DELAY: Duration = Duration::from_secs(15);
const PING_INTERVAL: Duration = Duration::from_secs(15);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// Acknowledging every message would only cause traffic. The server waits once a whole
/// scrollback is unacknowledged.
const ACKNOWLEDGEMENT_INTERVAL: u64 = PTY_SCROLLBACK_CAPACITY as u64 / 8;

/// Which terminal to open.
#[derive(Clone, Debug)]
pub enum PtyRequest {
    Create(PtyCommand),
    Attach { pty_id: String },
}

/// Controls a terminal on the server. Connections that are lost are opened again.
#[derive(Clone)]
pub struct PtyClient {
    pty_id: String,
    commands: mpsc::UnboundedSender<Command>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PtyEvent {
    Output {
        bytes: Vec<u8>,
        /// To be passed to [`PtyClient::acknowledge`] once the output is processed.
        end_offset: u64,
        /// Whether a client may already have responded to this output.
        is_replay: bool,
    },
    /// Some output is missing, so what follows starts over.
    Reset,
    Exited {
        exit_code: Option<i32>,
    },
    /// The server no longer has the terminal.
    Lost,
}

enum Command {
    Input(Vec<u8>),
    Resize(PtySize),
    Acknowledge(u64),
    Close,
    Detach,
}

impl PtyClient {
    /// Resolves once the server has opened the terminal.
    pub fn open(
        request: PtyRequest,
        size: PtySize,
    ) -> impl Future<Output = Result<(Self, mpsc::UnboundedReceiver<PtyEvent>)>> + Send + 'static
    {
        let (result_sender, result) = oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let (event_sender, events) = mpsc::unbounded();
            let (command_sender, commands) = mpsc::unbounded();
            let opened = async {
                let url = same_origin_url(PTY_PATH)?;
                Session::open(url, request, size, event_sender, commands).await
            }
            .await;
            let (session, connection) = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    if result_sender.send(Err(error)).is_err() {
                        log::debug!("nothing waits for the terminal anymore");
                    }
                    return;
                }
            };
            let client = Self {
                pty_id: session.pty_id.clone(),
                commands: command_sender,
            };
            // If nothing waits for the client, its sender is dropped, which ends the session.
            if result_sender.send(Ok((client, events))).is_err() {
                log::debug!("nothing waits for the terminal anymore");
            }
            session.run(connection).await;
        });
        async move { result.await.context("the terminal was not opened")? }
    }

    pub fn pty_id(&self) -> &str {
        &self.pty_id
    }

    /// Input that is sent while the connection is lost arrives once it is back.
    pub fn write(&self, input: Vec<u8>) {
        self.send(Command::Input(input));
    }

    pub fn resize(&self, size: PtySize) {
        self.send(Command::Resize(size));
    }

    pub fn acknowledge(&self, offset: u64) {
        self.send(Command::Acknowledge(offset));
    }

    /// Ends the terminal and its processes.
    pub fn close(&self) {
        self.send(Command::Close);
    }

    /// Closes the connection, but keeps the terminal running.
    pub fn detach(&self) {
        self.send(Command::Detach);
    }

    fn send(&self, command: Command) {
        if self.commands.unbounded_send(command).is_err() {
            log::debug!("terminal {} has already ended", self.pty_id);
        }
    }
}

/// Lists the terminals that are running on the server.
pub fn list_ptys() -> impl Future<Output = Result<Vec<PtyDescription>>> + Send + 'static {
    let (sender, receiver) = oneshot::channel();
    wasm_bindgen_futures::spawn_local(async move {
        let result = async {
            let mut connection = Connection::open(&same_origin_url(PTY_PATH)?).await?;
            connection.send(&PtyClientMessage::List)?;
            match connection.receive_response().await? {
                PtyServerMessage::Listed { ptys } => Ok(ptys),
                message => bail!("received {message:?} instead of the terminals"),
            }
        }
        .await;
        if sender.send(result).is_err() {
            log::debug!("nothing waits for the list of terminals anymore");
        }
    });
    async move { receiver.await.context("the terminals were not listed")? }
}

struct Connection {
    socket: Socket,
    events: mpsc::UnboundedReceiver<SocketEvent>,
}

impl Connection {
    async fn open(url: &str) -> Result<Self> {
        let (socket, events) = open(url).await?;
        Ok(Self { socket, events })
    }

    fn send(&self, message: &PtyClientMessage) -> Result<()> {
        self.socket.send_text(&serde_json::to_string(message)?)
    }

    /// Receives the message that answers the first request.
    async fn receive_response(&mut self) -> Result<PtyServerMessage> {
        let mut timeout = pin!(sleep(RESPONSE_TIMEOUT).fuse());
        select_biased! {
            event = self.events.next() => match event.context("the socket has no more events")? {
                SocketEvent::Text(text) => Ok(serde_json::from_str(&text)?),
                SocketEvent::Closed { reason, .. } => bail!("the connection was closed: {reason}"),
                SocketEvent::Opened | SocketEvent::Message(_) => {
                    bail!("received an unexpected message")
                }
            },
            _ = timeout => bail!("the server did not respond"),
        }
    }
}

struct AttachedConnection {
    connection: Connection,
    start: OutputStart,
}

struct OutputStart {
    offset: u64,
    replay_length: u64,
}

struct Session {
    url: String,
    pty_id: String,
    size: PtySize,
    events: mpsc::UnboundedSender<PtyEvent>,
    commands: mpsc::UnboundedReceiver<Command>,
    /// Input that waits for a connection.
    pending_input: Vec<Vec<u8>>,
    received_offset: u64,
    acknowledged_offset: u64,
    replay_end_offset: u64,
    /// Whether the terminal is to be closed as soon as there is a connection.
    is_closing: bool,
}

enum Ending {
    /// Nothing is left to do.
    Finished,
    Lost(String),
    Replaced,
}

impl Session {
    async fn open(
        url: String,
        request: PtyRequest,
        size: PtySize,
        events: mpsc::UnboundedSender<PtyEvent>,
        commands: mpsc::UnboundedReceiver<Command>,
    ) -> Result<(Self, AttachedConnection)> {
        let session = |pty_id| Self {
            url: url.clone(),
            pty_id,
            size,
            events,
            commands,
            pending_input: Vec::new(),
            received_offset: 0,
            acknowledged_offset: 0,
            replay_end_offset: 0,
            is_closing: false,
        };
        match request {
            PtyRequest::Create(command) => {
                let mut connection = Connection::open(&url).await?;
                connection.send(&PtyClientMessage::Create { command, size })?;
                match connection.receive_response().await? {
                    PtyServerMessage::Created { pty_id } => {
                        let start = OutputStart {
                            offset: 0,
                            replay_length: 0,
                        };
                        Ok((session(pty_id), AttachedConnection { connection, start }))
                    }
                    PtyServerMessage::Failed { message } => Err(anyhow!(message)),
                    message => bail!("received {message:?} instead of a terminal"),
                }
            }
            PtyRequest::Attach { pty_id } => {
                let connection = attach(&url, &pty_id, size, None)
                    .await?
                    .context("the terminal has ended")?;
                Ok((session(pty_id), connection))
            }
        }
    }

    async fn run(mut self, connection: AttachedConnection) {
        self.start_reading(&connection.start, true);
        let mut connection = Some(connection.connection);
        let mut reconnect_delay = MINIMUM_RECONNECT_DELAY;
        loop {
            let mut is_requested = false;
            if let Some(connection) = connection.take() {
                let ending = self
                    .run_connection(connection)
                    .await
                    .unwrap_or_else(|error| Ending::Lost(format!("{error:#}")));
                match ending {
                    Ending::Finished => return,
                    Ending::Lost(reason) => {
                        log::warn!("connection to terminal {} lost: {reason}", self.pty_id);
                    }
                    Ending::Replaced => {
                        log::info!("terminal {} was opened elsewhere", self.pty_id);
                        if !self.wait_for_input().await {
                            return;
                        }
                        is_requested = true;
                    }
                }
            }
            if !is_requested && !self.wait_for_retry(reconnect_delay).await {
                return;
            }

            let offset = Some(self.received_offset);
            match attach(&self.url, &self.pty_id, self.size, offset).await {
                Ok(Some(attached)) => {
                    log::info!("reconnected to terminal {}", self.pty_id);
                    self.start_reading(&attached.start, false);
                    connection = Some(attached.connection);
                    reconnect_delay = MINIMUM_RECONNECT_DELAY;
                }
                Ok(None) => {
                    self.emit(PtyEvent::Lost);
                    return;
                }
                Err(error) => {
                    log::warn!("could not reconnect to terminal {}: {error:#}", self.pty_id);
                    reconnect_delay = (reconnect_delay * 2).min(MAXIMUM_RECONNECT_DELAY);
                }
            }
        }
    }

    fn start_reading(&mut self, start: &OutputStart, is_first: bool) {
        if !is_first && start.offset == self.received_offset {
            // Nothing has responded to what was missed.
            self.replay_end_offset = start.offset;
        } else {
            self.replay_end_offset = start.offset + start.replay_length;
            if !is_first {
                self.emit(PtyEvent::Reset);
            }
        }
        self.received_offset = start.offset;
        self.acknowledged_offset = start.offset;
    }

    async fn run_connection(&mut self, mut connection: Connection) -> Result<Ending> {
        for input in self.pending_input.drain(..) {
            connection.socket.send(&input)?;
        }
        if self.is_closing {
            self.emit(PtyEvent::Exited { exit_code: None });
            connection.send(&PtyClientMessage::Close)?;
            return Ok(Ending::Finished);
        }
        let mut ping_timer = pin!(sleep(PING_INTERVAL).fuse());
        let mut response_timer = pin!(OptionFuture::from(None).fuse());
        loop {
            select_biased! {
                command = self.commands.next() => match command {
                    Some(Command::Input(input)) => connection.socket.send(&input)?,
                    Some(Command::Resize(size)) => {
                        self.size = size;
                        connection.send(&PtyClientMessage::Resize { size })?;
                    }
                    Some(Command::Acknowledge(offset)) => {
                        if offset >= self.acknowledged_offset + ACKNOWLEDGEMENT_INTERVAL {
                            self.acknowledged_offset = offset;
                            connection.send(&PtyClientMessage::Acknowledge { offset })?;
                        }
                    }
                    Some(Command::Close) => {
                        self.emit(PtyEvent::Exited { exit_code: None });
                        connection.send(&PtyClientMessage::Close)?;
                        return Ok(Ending::Finished);
                    }
                    Some(Command::Detach) | None => return Ok(Ending::Finished),
                },
                event = connection.events.next() => {
                    // Anything that arrives shows that the connection works.
                    response_timer.set(OptionFuture::from(None).fuse());
                    match event.context("the socket has no more events")? {
                        SocketEvent::Opened => {}
                        SocketEvent::Message(bytes) => self.handle_output(bytes),
                        SocketEvent::Text(text) => match serde_json::from_str(&text)? {
                            PtyServerMessage::Pong => {}
                            PtyServerMessage::Exited { exit_code } => {
                                self.emit(PtyEvent::Exited { exit_code });
                                return Ok(Ending::Finished);
                            }
                            message => bail!("received an unexpected message: {message:?}"),
                        },
                        SocketEvent::Closed { code: CLOSE_CODE_REPLACED, .. } => {
                            return Ok(Ending::Replaced);
                        }
                        SocketEvent::Closed { code, reason } => {
                            return Ok(Ending::Lost(format!("closed with code {code} {reason}")));
                        }
                    }
                }
                _ = ping_timer => {
                    connection.send(&PtyClientMessage::Ping)?;
                    ping_timer.set(sleep(PING_INTERVAL).fuse());
                    response_timer.set(OptionFuture::from(Some(sleep(RESPONSE_TIMEOUT))).fuse());
                }
                timeout = response_timer => {
                    if timeout.is_some() {
                        return Ok(Ending::Lost("the server stopped responding".into()));
                    }
                }
            }
        }
    }

    fn handle_output(&mut self, mut bytes: Vec<u8>) {
        let replayed_len = self
            .replay_end_offset
            .saturating_sub(self.received_offset)
            .min(bytes.len() as u64) as usize;
        let live_output = bytes.split_off(replayed_len);
        for (bytes, is_replay) in [(bytes, true), (live_output, false)] {
            if !bytes.is_empty() {
                self.received_offset += bytes.len() as u64;
                self.emit(PtyEvent::Output {
                    bytes,
                    end_offset: self.received_offset,
                    is_replay,
                });
            }
        }
    }

    /// Returns whether to connect again.
    async fn wait_for_retry(&mut self, delay: Duration) -> bool {
        let mut timer = pin!(sleep(delay).fuse());
        while !self.is_closing {
            select_biased! {
                command = self.commands.next() => match command {
                    Some(Command::Close) => self.is_closing = true,
                    Some(Command::Detach) | None => return false,
                    Some(command) => self.handle_offline_command(command),
                },
                _ = timer => return true,
            }
        }
        // The client may be gone by now, so there are no more commands to wait for.
        timer.await;
        true
    }

    /// Taking the terminal back without being asked to would make two pages steal it from each
    /// other forever. Returns whether to do so.
    async fn wait_for_input(&mut self) -> bool {
        loop {
            match self.commands.next().await {
                // The terminal belongs to the other page now, so it isn't closed.
                Some(Command::Close | Command::Detach) | None => return false,
                Some(command @ Command::Input(_)) => {
                    self.handle_offline_command(command);
                    return true;
                }
                Some(command) => self.handle_offline_command(command),
            }
        }
    }

    fn handle_offline_command(&mut self, command: Command) {
        match command {
            Command::Input(input) => self.pending_input.push(input),
            Command::Resize(size) => self.size = size,
            Command::Acknowledge(_) | Command::Close | Command::Detach => {}
        }
    }

    fn emit(&self, event: PtyEvent) {
        if self.events.unbounded_send(event).is_err() {
            log::debug!("nothing shows terminal {} anymore", self.pty_id);
        }
    }
}

/// Returns `None` if the server doesn't have the terminal.
async fn attach(
    url: &str,
    pty_id: &str,
    size: PtySize,
    offset: Option<u64>,
) -> Result<Option<AttachedConnection>> {
    let mut connection = Connection::open(url).await?;
    connection.send(&PtyClientMessage::Attach {
        pty_id: pty_id.to_string(),
        size,
        offset,
    })?;
    match connection.receive_response().await? {
        PtyServerMessage::Attached {
            offset,
            replay_length,
            ..
        } => Ok(Some(AttachedConnection {
            connection,
            start: OutputStart {
                offset,
                replay_length,
            },
        })),
        PtyServerMessage::NotFound { .. } => Ok(None),
        message => bail!("received {message:?} instead of the terminal"),
    }
}
