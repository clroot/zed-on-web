use std::{future::Future, path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use axum::extract::ws::{Message, WebSocket};
use futures::{SinkExt as _, Stream, StreamExt as _};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{RwLock, mpsc, watch},
    time::{Instant, MissedTickBehavior},
};
use web_transport::{ProcessClientMessage, ProcessCommand, ProcessServerMessage};

use crate::rpc_bridge::{CLOSE_CODE_INTERNAL_ERROR, CLOSE_CODE_NORMAL, close_socket};

const READ_BUFFER_SIZE: usize = 64 * 1024;
/// How many messages may wait for the browser before the process has to wait as well.
const OUTGOING_CAPACITY: usize = 64;
const SPAWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PING_INTERVAL: Duration = Duration::from_secs(15);
/// Long enough for a device that suspends the page for a moment. If the page is gone for good, its
/// connection usually closes much sooner.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Processes that the program left behind may keep its output open.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const TERMINATION_TIMEOUT: Duration = Duration::from_secs(1);

/// Runs programs with plain pipes, such as agents. They end with the connection that started them.
pub struct ProcessBridge {
    default_directory: PathBuf,
    shutdown: watch::Sender<bool>,
    /// Every connection holds this for reading until its process has ended.
    active_processes: RwLock<()>,
}

impl ProcessBridge {
    pub fn new(default_directory: PathBuf) -> Self {
        Self {
            default_directory,
            shutdown: watch::Sender::new(false),
            active_processes: RwLock::new(()),
        }
    }

    /// Ends all processes.
    pub async fn stop(&self) {
        self.shutdown.send_replace(true);
        let _no_processes = self.active_processes.write().await;
    }

    pub async fn serve(&self, mut socket: WebSocket) {
        let (code, reason) = match self.serve_process(&mut socket).await {
            Ok(()) => (CLOSE_CODE_NORMAL, String::new()),
            Err(error) => {
                log::warn!("process connection failed: {error:#}");
                (CLOSE_CODE_INTERNAL_ERROR, format!("{error:#}"))
            }
        };
        close_socket(&mut socket, code, reason).await;
    }

    async fn serve_process(&self, socket: &mut WebSocket) -> Result<()> {
        let Some(command) = tokio::time::timeout(SPAWN_REQUEST_TIMEOUT, receive_command(socket))
            .await
            .context("the client did not start a process")??
        else {
            return Ok(());
        };
        let _active_process = self.active_processes.read().await;
        let mut shutdown = self.shutdown.subscribe();
        ensure!(!*shutdown.borrow(), "the server is shutting down");

        let program = command.program.clone();
        let mut process = match self.spawn(command) {
            Ok(process) => process,
            Err(error) => {
                let message = format!("{error:#}");
                return send_message(socket, &ProcessServerMessage::Failed { message }).await;
            }
        };
        log::info!("started {program} (process {})", process.group_id);
        let forward = async {
            send_message(socket, &ProcessServerMessage::Spawned).await?;
            forward(socket, &mut process.child).await
        };
        let result = tokio::select! {
            result = forward => result,
            _ = shutdown.wait_for(|is_shutting_down| *is_shutting_down) => {
                Err(anyhow::anyhow!("the server is shutting down"))
            }
        };
        process.terminate().await;
        log::info!("{program} (process {}) has ended", process.group_id);
        result
    }

    fn spawn(&self, command: ProcessCommand) -> Result<Process> {
        let directory = command
            .cwd
            .map_or_else(|| self.default_directory.clone(), PathBuf::from);
        ensure!(
            directory.is_dir(),
            "{} is not a directory",
            directory.display()
        );
        let child = Command::new(&command.program)
            .args(command.arguments)
            .envs(command.environment)
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Agents start further processes, which have to end with them.
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed to run {}", command.program))?;
        let group_id = child
            .id()
            .context("the process has no ID")?
            .try_into()
            .context("the process ID is out of range")?;
        Ok(Process { child, group_id })
    }
}

struct Process {
    child: Child,
    group_id: libc::pid_t,
}

impl Process {
    /// Asks the process and its descendants to end, and kills those that don't.
    async fn terminate(&mut self) {
        send_signal_to_group(self.group_id, libc::SIGTERM);
        let deadline = Instant::now() + TERMINATION_TIMEOUT;
        while Instant::now() < deadline {
            let has_exited = match self.child.try_wait() {
                Ok(status) => status.is_some(),
                Err(error) => {
                    log::warn!("failed to wait for process {}: {error}", self.group_id);
                    break;
                }
            };
            if has_exited && !group_exists(self.group_id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        send_signal_to_group(self.group_id, libc::SIGKILL);
        if let Err(error) = self.child.wait().await {
            log::warn!("failed to wait for process {}: {error}", self.group_id);
        }
    }
}

fn send_signal_to_group(group_id: libc::pid_t, signal: libc::c_int) {
    if unsafe { libc::killpg(group_id, signal) } != 0 {
        // Usually, everything in the group has already exited.
        let error = std::io::Error::last_os_error();
        log::debug!("could not send signal {signal} to process group {group_id}: {error}");
    }
}

fn group_exists(group_id: libc::pid_t) -> bool {
    unsafe { libc::killpg(group_id, 0) == 0 }
}

/// Returns `None` if the client disconnects instead.
async fn receive_command(socket: &mut WebSocket) -> Result<Option<ProcessCommand>> {
    while let Some(message) = socket.recv().await {
        match message.context("failed to receive a message")? {
            Message::Text(text) => match parse_message(&text)? {
                ProcessClientMessage::Spawn { command } => return Ok(Some(command)),
                message => bail!("received {message:?} before a process was started"),
            },
            Message::Binary(_) => bail!("received input before a process was started"),
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }
    Ok(None)
}

/// Returns once the process has exited, or the client has disconnected.
async fn forward(socket: &mut WebSocket, child: &mut Child) -> Result<()> {
    let stdin = child.stdin.take().context("stdin is piped")?;
    let stdout = child.stdout.take().context("stdout is piped")?;
    let stderr = child.stderr.take().context("stderr is piped")?;

    let (mut to_browser, from_browser) = socket.split();
    let (outgoing, mut outgoing_receiver) = mpsc::channel(OUTGOING_CAPACITY);
    let (input, input_receiver) = mpsc::unbounded_channel();

    let send_outgoing = async {
        while let Some(message) = outgoing_receiver.recv().await {
            tokio::time::timeout(CLIENT_TIMEOUT, to_browser.send(message))
                .await
                .context("timed out sending a message")?
                .context("failed to send a message")?;
        }
        anyhow::Ok(())
    };
    let ping_sender = outgoing.downgrade();
    // Owns the only sender that is left once it ends, which lets `send_outgoing` end too.
    let send_process_output = async move {
        let output = async {
            tokio::join!(
                log_failure("output", send_output(stdout, outgoing.clone())),
                log_failure("error output", send_error_output(stderr, outgoing.clone())),
            );
        };
        tokio::pin!(output);
        let status = tokio::select! {
            status = child.wait() => {
                if tokio::time::timeout(DRAIN_TIMEOUT, output).await.is_err() {
                    log::debug!("the output stayed open after the process exited");
                }
                status
            }
            // Programs may close their output long before they exit.
            () = &mut output => child.wait().await,
        }
        .context("failed to wait for the process")?;
        let exited = ProcessServerMessage::Exited {
            exit_code: status.code(),
        };
        outgoing.send(encode(&exited)?).await?;
        anyhow::Ok(())
    };

    tokio::select! {
        // This ends once the process has exited and everything was sent.
        result = async { tokio::try_join!(send_outgoing, send_process_output) } => {
            result.map(|_| ())
        }
        result = receive_messages(from_browser, input, ping_sender) => result,
        never = write_input(stdin, input_receiver) => match never {},
    }
}

async fn log_failure(description: &str, future: impl Future<Output = Result<()>>) {
    if let Err(error) = future.await {
        log::warn!("failed to forward the {description} of a process: {error:#}");
    }
}

/// Returns once the client disconnects.
async fn receive_messages(
    mut from_browser: impl Stream<Item = Result<Message, axum::Error>> + Unpin,
    input: mpsc::UnboundedSender<Vec<u8>>,
    outgoing: mpsc::WeakSender<Message>,
) -> Result<()> {
    let mut input = Some(input);
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_received = Instant::now();
    loop {
        tokio::select! {
            message = from_browser.next() => {
                let Some(message) = message else {
                    return Ok(());
                };
                last_received = Instant::now();
                match message.context("failed to receive a message")? {
                    Message::Binary(bytes) => {
                        if let Some(input) = &input {
                            input.send(bytes)?;
                        }
                    }
                    Message::Text(text) => match parse_message(&text)? {
                        ProcessClientMessage::CloseInput => input = None,
                        ProcessClientMessage::Spawn { .. } => {
                            bail!("this connection already has a process")
                        }
                    },
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Close(_) => return Ok(()),
                }
            }
            _ = ping.tick() => {
                ensure!(
                    last_received.elapsed() <= CLIENT_TIMEOUT,
                    "the client stopped responding"
                );
                // A full queue means that the client is already being sent something.
                if let Some(outgoing) = outgoing.upgrade()
                    && let Err(error) = outgoing.try_send(Message::Ping(Vec::new()))
                {
                    log::debug!("skipped a ping: {error}");
                }
            }
        }
    }
}

/// Never returns, because programs may close their input and keep running.
async fn write_input(
    mut stdin: ChildStdin,
    mut input: mpsc::UnboundedReceiver<Vec<u8>>,
) -> std::convert::Infallible {
    while let Some(bytes) = input.recv().await {
        if let Err(error) = stdin.write_all(&bytes).await {
            log::warn!("failed to write to a process: {error}");
            break;
        }
    }
    drop(stdin);
    std::future::pending().await
}

async fn send_output(
    mut stdout: impl AsyncRead + Unpin,
    outgoing: mpsc::Sender<Message>,
) -> Result<()> {
    let mut buffer = vec![0; READ_BUFFER_SIZE];
    loop {
        let length = stdout.read(&mut buffer).await?;
        let Some(bytes) = buffer.get(..length).filter(|bytes| !bytes.is_empty()) else {
            return Ok(());
        };
        outgoing.send(Message::Binary(bytes.to_vec())).await?;
    }
}

async fn send_error_output(
    stderr: impl AsyncRead + Unpin,
    outgoing: mpsc::Sender<Message>,
) -> Result<()> {
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::new();
    while stderr.read_until(b'\n', &mut line).await? > 0 {
        let message = ProcessServerMessage::ErrorOutput {
            line: String::from_utf8_lossy(&line)
                .trim_end_matches(['\n', '\r'])
                .to_string(),
        };
        outgoing.send(encode(&message)?).await?;
        line.clear();
    }
    Ok(())
}

fn parse_message(text: &str) -> Result<ProcessClientMessage> {
    serde_json::from_str(text).context("received an invalid message")
}

fn encode(message: &ProcessServerMessage) -> Result<Message> {
    Ok(Message::Text(serde_json::to_string(message)?))
}

async fn send_message(socket: &mut WebSocket, message: &ProcessServerMessage) -> Result<()> {
    socket
        .send(encode(message)?)
        .await
        .context("failed to send a message")
}
