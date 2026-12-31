use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{ErrorKind, Read as _, Write as _},
    os::fd::AsRawFd as _,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use alacritty_terminal::{
    event::{OnResize as _, WindowSize},
    tty::{self, ChildEvent, EventedPty as _, Pty},
};
use anyhow::{Context as _, Result};
use tokio::{
    io::unix::AsyncFd,
    signal::unix::{SignalKind, signal},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};
use web_transport::{PTY_SCROLLBACK_CAPACITY, PtyCommand, PtyDescription, PtySize};

use crate::directory_access::DirectoryAccess;

const READ_BUFFER_SIZE: usize = 16 * 1024;
/// How far to look for the start of a line when the oldest output is gone.
const MAXIMUM_PARTIAL_LINE_LEN: usize = 4 * 1024;
/// Covers signals that arrive before their effect can be observed.
const CHILD_POLL_INTERVAL: Duration = Duration::from_secs(1);
const TERMINATION_TIMEOUT: Duration = Duration::from_millis(500);
/// How long the final output stays available when nothing is attached to receive it.
const EXITED_PTY_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// Runs terminals that outlive the connections to them.
pub struct PtyManager {
    directory_access: Arc<DirectoryAccess>,
    ptys: Arc<Mutex<HashMap<String, PtyHandle>>>,
}

struct PtyHandle {
    session: Arc<PtySession>,
    task: JoinHandle<()>,
}

pub struct PtySession {
    id: String,
    directory: String,
    created_at: Instant,
    state: Mutex<PtyState>,
    /// Notified whenever `state` changes.
    changes: watch::Sender<()>,
    commands: mpsc::UnboundedSender<Command>,
}

struct PtyState {
    scrollback: Scrollback,
    exit: Option<PtyExit>,
    attachment: Option<AttachmentState>,
    last_attachment_id: u64,
}

struct AttachmentState {
    id: u64,
    acknowledged_offset: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtyExit {
    pub code: Option<i32>,
}

enum Command {
    Input(Vec<u8>),
    Resize(PtySize),
    Close,
}

/// A client's connection to a terminal. The newest one replaces the others.
pub struct PtyAttachment {
    session: Arc<PtySession>,
    id: u64,
    changes: watch::Receiver<()>,
    pub start_offset: u64,
    pub replay_length: u64,
    sent_offset: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PtyUpdate {
    Output(Vec<u8>),
    Exited(PtyExit),
    Replaced,
}

impl PtyManager {
    pub fn new(directory_access: Arc<DirectoryAccess>) -> Self {
        Self {
            directory_access,
            ptys: Arc::default(),
        }
    }

    pub async fn create(&self, command: PtyCommand, size: PtySize) -> Result<Arc<PtySession>> {
        let directory = self
            .directory_access
            .working_directory(command.cwd.as_deref())?;
        let mut environment = command.environment;
        if std::env::var_os("LANG").is_none() {
            environment
                .entry("LANG".into())
                .or_insert_with(|| "en_US.UTF-8".into());
        }
        environment.insert("TERM".into(), "xterm-256color".into());
        environment.insert("COLORTERM".into(), "truecolor".into());
        let options = tty::Options {
            shell: command
                .program
                .map(|program| tty::Shell::new(program, command.arguments)),
            working_directory: Some(directory.clone()),
            drain_on_exit: true,
            env: environment,
            child_signal_mask: None,
        };
        let pty = tokio::task::spawn_blocking(move || tty::new(&options, window_size(size), 0))
            .await?
            .context("failed to start the terminal")?;
        let output = pty
            .file()
            .try_clone()
            .context("failed to access the terminal")?;
        // SAFETY: The file owns its descriptor, and nothing replaces or closes it before the
        // `AsyncFd` is dropped.
        let output =
            unsafe { AsyncFd::register(output) }.context("failed to watch the terminal")?;

        let (commands, command_receiver) = mpsc::unbounded_channel();
        let session = Arc::new(PtySession {
            id: uuid::Uuid::new_v4().to_string(),
            directory: directory.to_string_lossy().into_owned(),
            created_at: Instant::now(),
            state: Mutex::new(PtyState {
                scrollback: Scrollback::new(PTY_SCROLLBACK_CAPACITY),
                exit: None,
                attachment: None,
                last_attachment_id: 0,
            }),
            changes: watch::Sender::new(()),
            commands,
        });
        log::info!("started terminal {} in {}", session.id, session.directory);

        let mut ptys = lock(&self.ptys);
        let task = tokio::spawn({
            let session = session.clone();
            let ptys = self.ptys.clone();
            async move {
                match run(&session, pty, output, command_receiver).await {
                    Ok(Some(exit)) => {
                        log::info!("terminal {} exited: {exit:?}", session.id);
                        session.update(|state| state.exit = Some(exit));
                        // A client that is attached removes it after receiving the last output.
                        tokio::time::sleep(EXITED_PTY_LIFETIME).await;
                    }
                    Ok(None) => log::info!("closed terminal {}", session.id),
                    Err(error) => {
                        log::error!("terminal {} failed: {error:#}", session.id);
                        session.update(|state| state.exit = Some(PtyExit { code: None }));
                    }
                }
                lock(&ptys).remove(&session.id);
            }
        });
        ptys.insert(
            session.id.clone(),
            PtyHandle {
                session: session.clone(),
                task,
            },
        );
        Ok(session)
    }

    pub fn get(&self, pty_id: &str) -> Option<Arc<PtySession>> {
        lock(&self.ptys)
            .get(pty_id)
            .map(|handle| handle.session.clone())
    }

    /// Describes the terminals that are still running, the oldest first.
    pub fn list(&self) -> Vec<PtyDescription> {
        let mut sessions = lock(&self.ptys)
            .values()
            .map(|handle| handle.session.clone())
            .collect::<Vec<_>>();
        sessions.sort_by_key(|session| session.created_at);
        sessions
            .into_iter()
            .filter_map(|session| {
                let state = lock(&session.state);
                state.exit.is_none().then(|| PtyDescription {
                    pty_id: session.id.clone(),
                    cwd: session.directory.clone(),
                    is_attached: state.attachment.is_some(),
                })
            })
            .collect()
    }

    /// Ends the terminal's processes, or forgets its output if they have already ended.
    pub async fn close(&self, pty_id: &str) {
        let handle = lock(&self.ptys).remove(pty_id);
        if let Some(handle) = handle {
            handle.close().await;
        }
    }

    pub async fn close_all(&self) {
        let handles = std::mem::take(&mut *lock(&self.ptys));
        futures::future::join_all(handles.into_values().map(PtyHandle::close)).await;
    }
}

impl PtyHandle {
    async fn close(self) {
        if self.session.commands.send(Command::Close).is_err() {
            // The process has exited, and the task only waits for clients.
            self.task.abort();
        }
        match self.task.await {
            Ok(()) => {}
            Err(error) if error.is_cancelled() => {}
            Err(error) => log::error!("failed to close terminal {}: {error}", self.session.id),
        }
    }
}

impl PtySession {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn write(&self, input: Vec<u8>) {
        self.send(Command::Input(input));
    }

    pub fn resize(&self, size: PtySize) {
        self.send(Command::Resize(size));
    }

    /// Starts sending the output from `offset`, or all that is left of it if some of the output
    /// after `offset` is gone.
    pub fn attach(self: &Arc<Self>, offset: Option<u64>) -> PtyAttachment {
        let changes = self.changes.subscribe();
        let (id, start_offset, end_offset) = self.update(|state| {
            let start_offset = offset
                .filter(|offset| state.scrollback.contains_offset(*offset))
                .unwrap_or_else(|| state.scrollback.replay_offset());
            state.last_attachment_id += 1;
            state.attachment = Some(AttachmentState {
                id: state.last_attachment_id,
                acknowledged_offset: start_offset,
            });
            (
                state.last_attachment_id,
                start_offset,
                state.scrollback.end_offset(),
            )
        });
        PtyAttachment {
            session: self.clone(),
            id,
            changes,
            start_offset,
            replay_length: end_offset - start_offset,
            sent_offset: start_offset,
        }
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            log::debug!("ignoring a message for terminal {}, which exited", self.id);
        }
    }

    fn update<T>(&self, update: impl FnOnce(&mut PtyState) -> T) -> T {
        let result = update(&mut lock(&self.state));
        self.changes.send_replace(());
        result
    }

    fn can_accept_output(&self) -> bool {
        lock(&self.state).can_accept_output()
    }
}

impl PtyState {
    /// Without a client, the oldest output is dropped instead of making the processes wait.
    fn can_accept_output(&self) -> bool {
        self.attachment.as_ref().is_none_or(|attachment| {
            let unacknowledged = self
                .scrollback
                .end_offset()
                .saturating_sub(attachment.acknowledged_offset);
            // A read must not push out output that the client hasn't received.
            unacknowledged + READ_BUFFER_SIZE as u64 <= PTY_SCROLLBACK_CAPACITY as u64
        })
    }
}

impl PtyAttachment {
    pub fn session(&self) -> &Arc<PtySession> {
        &self.session
    }

    /// Waits for the next update. Dropping the future loses nothing.
    pub async fn next_update(&mut self) -> Result<PtyUpdate> {
        loop {
            self.changes.mark_unchanged();
            {
                let state = lock(&self.session.state);
                if state.attachment.as_ref().map(|attachment| attachment.id) != Some(self.id) {
                    return Ok(PtyUpdate::Replaced);
                }
                let output = state.scrollback.read(self.sent_offset, READ_BUFFER_SIZE);
                if !output.is_empty() {
                    self.sent_offset += output.len() as u64;
                    return Ok(PtyUpdate::Output(output));
                }
                if let Some(exit) = state.exit {
                    return Ok(PtyUpdate::Exited(exit));
                }
            }
            self.changes
                .changed()
                .await
                .context("the terminal is gone")?;
        }
    }

    pub fn acknowledge(&self, offset: u64) {
        self.session.update(|state| {
            let end_offset = state.scrollback.end_offset();
            if let Some(attachment) = &mut state.attachment
                && attachment.id == self.id
            {
                attachment.acknowledged_offset =
                    offset.clamp(attachment.acknowledged_offset, end_offset);
            }
        });
    }
}

impl Drop for PtyAttachment {
    fn drop(&mut self) {
        self.session.update(|state| {
            if state.attachment.as_ref().map(|attachment| attachment.id) == Some(self.id) {
                state.attachment = None;
            }
        });
    }
}

/// The most recent output, addressed by its offset since the terminal was created.
struct Scrollback {
    bytes: VecDeque<u8>,
    start_offset: u64,
    capacity: usize,
}

impl Scrollback {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            start_offset: 0,
            capacity,
        }
    }

    fn push(&mut self, output: &[u8]) {
        self.bytes.extend(output);
        let excess = self.bytes.len().saturating_sub(self.capacity);
        self.bytes.drain(..excess);
        self.start_offset += excess as u64;
    }

    fn end_offset(&self) -> u64 {
        self.start_offset + self.bytes.len() as u64
    }

    fn contains_offset(&self, offset: u64) -> bool {
        (self.start_offset..=self.end_offset()).contains(&offset)
    }

    /// Where to start for a client that has nothing yet. Once output has been dropped, that is
    /// after a line break, so that it doesn't begin inside of a character or escape sequence.
    fn replay_offset(&self) -> u64 {
        if self.start_offset == 0 {
            return 0;
        }
        let partial_line_len = self
            .bytes
            .iter()
            .take(MAXIMUM_PARTIAL_LINE_LEN)
            .position(|byte| *byte == b'\n')
            .map_or(0, |position| position + 1);
        self.start_offset + partial_line_len as u64
    }

    fn read(&self, offset: u64, maximum_len: usize) -> Vec<u8> {
        let skipped = offset.saturating_sub(self.start_offset);
        self.bytes
            .iter()
            .skip(usize::try_from(skipped).unwrap_or(usize::MAX))
            .take(maximum_len)
            .copied()
            .collect()
    }
}

/// Forwards input and output until the process has exited and all of its output is read. Returns
/// `None` if the terminal was closed instead.
async fn run(
    session: &PtySession,
    mut pty: Pty,
    output: AsyncFd<File>,
    mut commands: mpsc::UnboundedReceiver<Command>,
) -> Result<Option<PtyExit>> {
    let mut changes = session.changes.subscribe();
    let mut child_signals =
        signal(SignalKind::child()).context("failed to listen for exiting processes")?;
    let mut child_poll = tokio::time::interval(CHILD_POLL_INTERVAL);
    child_poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pending_input = VecDeque::new();
    let mut buffer = vec![0; READ_BUFFER_SIZE];
    let mut has_output = true;
    let mut exit = None;
    loop {
        changes.mark_unchanged();
        let can_read = session.can_accept_output();
        if let Some(exit) = exit
            && can_read
        {
            // Processes that the shell left behind may keep the terminal open, so this only
            // waits for output that is already there.
            match has_output.then(|| read_output(output.get_ref(), &mut buffer)) {
                Some(Ok(ReadOutcome::Output(length))) => {
                    session.update(|state| state.scrollback.push(&buffer[..length]));
                    continue;
                }
                Some(Err(error)) => log::warn!("failed to read the last output: {error}"),
                Some(Ok(ReadOutcome::Ended | ReadOutcome::Empty)) | None => {}
            }
            return Ok(Some(exit));
        }

        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Input(input)) => pending_input.extend(input),
                Some(Command::Resize(size)) => pty.on_resize(window_size(size)),
                Some(Command::Close) | None => {
                    drop(output);
                    terminate(pty)
                        .await
                        .context("failed to end the terminal's processes")?;
                    return Ok(None);
                }
            },
            guard = output.readable(), if has_output && can_read && exit.is_none() => {
                let mut guard = guard?;
                match read_output(output.get_ref(), &mut buffer) {
                    Ok(ReadOutcome::Output(length)) => {
                        session.update(|state| state.scrollback.push(&buffer[..length]));
                    }
                    Ok(ReadOutcome::Empty) => guard.clear_ready(),
                    Ok(ReadOutcome::Ended) => has_output = false,
                    Err(error) => return Err(error).context("failed to read from the terminal"),
                }
            }
            guard = output.writable(), if !pending_input.is_empty() => {
                let mut guard = guard?;
                let (input, _) = pending_input.as_slices();
                match output.get_ref().write(input) {
                    Ok(length) => drop(pending_input.drain(..length)),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => guard.clear_ready(),
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => {
                        log::warn!("failed to write to terminal {}: {error}", session.id);
                        pending_input.clear();
                    }
                }
            }
            result = changes.changed(), if !can_read => result?,
            _ = child_signals.recv(), if exit.is_none() => exit = child_exit(&mut pty),
            _ = child_poll.tick(), if exit.is_none() => exit = child_exit(&mut pty),
        }
    }
}

enum ReadOutcome {
    Output(usize),
    Empty,
    Ended,
}

fn read_output(mut file: &File, buffer: &mut [u8]) -> std::io::Result<ReadOutcome> {
    loop {
        match file.read(buffer) {
            Ok(0) => return Ok(ReadOutcome::Ended),
            Ok(length) => return Ok(ReadOutcome::Output(length)),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(ReadOutcome::Empty),
            // Linux reports this once no process has the terminal open.
            Err(error) if error.raw_os_error() == Some(libc::EIO) => return Ok(ReadOutcome::Ended),
            Err(error) => return Err(error),
        }
    }
}

fn child_exit(pty: &mut Pty) -> Option<PtyExit> {
    match pty.next_child_event()? {
        ChildEvent::Exited(status) => Some(PtyExit {
            code: status.and_then(|status| status.code()),
        }),
    }
}

/// Hangs up like closing a terminal window does, and kills a shell that ignores it.
async fn terminate(pty: Pty) -> Result<()> {
    let process_id = libc::pid_t::try_from(pty.child().id())?;
    let foreground_group = unsafe { libc::tcgetpgrp(pty.file().as_raw_fd()) };
    if foreground_group > 0 {
        send_signal(-foreground_group, libc::SIGHUP);
    }
    // This sends the shell a hangup, and waits for it to exit.
    let mut hangup = tokio::task::spawn_blocking(move || drop(pty));
    if let Ok(result) = tokio::time::timeout(TERMINATION_TIMEOUT, &mut hangup).await {
        return Ok(result?);
    }
    send_signal(process_id, libc::SIGKILL);
    Ok(hangup.await?)
}

fn send_signal(process_id: libc::pid_t, signal: libc::c_int) {
    if unsafe { libc::kill(process_id, signal) } != 0 {
        // The process may just have exited.
        let error = std::io::Error::last_os_error();
        log::debug!("could not send signal {signal} to {process_id}: {error}");
    }
}

fn window_size(size: PtySize) -> WindowSize {
    WindowSize {
        num_lines: size.rows.max(1),
        num_cols: size.columns.max(1),
        cell_width: 0,
        cell_height: 0,
    }
}

/// The state stays consistent even if a thread panics while holding the lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: PtySize = PtySize {
        columns: 80,
        rows: 24,
    };

    fn shell_command(script: &str) -> PtyCommand {
        PtyCommand {
            program: Some("/bin/sh".into()),
            arguments: vec!["-c".into(), script.into()],
            ..PtyCommand::default()
        }
    }

    async fn next_update(attachment: &mut PtyAttachment) -> Result<PtyUpdate> {
        tokio::time::timeout(Duration::from_secs(20), attachment.next_update()).await?
    }

    /// Reads until the output contains `expected`, acknowledging all of it.
    async fn read_until(attachment: &mut PtyAttachment, expected: &str) -> Result<String> {
        let mut output = Vec::new();
        loop {
            match next_update(attachment).await? {
                PtyUpdate::Output(bytes) => output.extend(bytes),
                update => anyhow::bail!(
                    "expected {expected:?}, but got {update:?} after {:?}",
                    String::from_utf8_lossy(&output)
                ),
            }
            attachment.acknowledge(attachment.sent_offset);
            let text = String::from_utf8_lossy(&output);
            if text.contains(expected) {
                return Ok(text.into_owned());
            }
        }
    }

    fn manager() -> PtyManager {
        let directory_access = DirectoryAccess::new(None, Some(&std::env::temp_dir()))
            .expect("the temporary directory is accessible");
        PtyManager::new(Arc::new(directory_access))
    }

    #[test]
    fn test_scrollback_drops_oldest_output() {
        let mut scrollback = Scrollback::new(8);
        scrollback.push(b"ab\ncd");
        assert_eq!(scrollback.replay_offset(), 0);
        assert_eq!(scrollback.read(3, 100), b"cd");

        scrollback.push(b"\nefgh");
        assert_eq!(scrollback.end_offset(), 10);
        assert!(!scrollback.contains_offset(1));
        assert!(scrollback.contains_offset(2));
        assert!(scrollback.contains_offset(10));
        assert!(!scrollback.contains_offset(11));
        assert_eq!(scrollback.replay_offset(), 3);
        assert_eq!(scrollback.read(3, 4), b"cd\ne");
        assert_eq!(scrollback.read(10, 4), b"");

        scrollback.push(b"0123456789");
        assert_eq!(scrollback.replay_offset(), 12);
        assert_eq!(scrollback.read(12, 100), b"23456789");
    }

    #[tokio::test]
    async fn test_output_and_exit_code() -> Result<()> {
        let manager = manager();
        let session = manager
            .create(
                shell_command(
                    "printf '안녕 \\033[32mOK\\033[0m\\n'; echo $TERM $COLORTERM; exit 3",
                ),
                SIZE,
            )
            .await?;
        let mut attachment = session.attach(Some(0));
        let output = read_until(&mut attachment, "truecolor\r\n").await?;
        assert_eq!(
            output,
            "안녕 \u{1b}[32mOK\u{1b}[0m\r\nxterm-256color truecolor\r\n"
        );
        assert_eq!(
            next_update(&mut attachment).await?,
            PtyUpdate::Exited(PtyExit { code: Some(3) })
        );
        assert!(manager.list().is_empty());
        manager.close(session.id()).await;
        assert!(manager.get(session.id()).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_process_survives_detaching() -> Result<()> {
        let manager = manager();
        let session = manager
            .create(
                shell_command("echo ready; while read line; do echo \"<$line>\"; stty size; done"),
                SIZE,
            )
            .await?;
        let mut attachment = session.attach(Some(0));
        read_until(&mut attachment, "ready\r\n").await?;
        let offset = attachment.sent_offset;
        drop(attachment);
        assert!(!manager.list()[0].is_attached);

        session.resize(PtySize {
            columns: 100,
            rows: 30,
        });
        session.write("다시\n".into());

        let mut attachment = session.attach(Some(offset));
        assert_eq!(attachment.start_offset, offset);
        let output = read_until(&mut attachment, "30 100\r\n").await?;
        assert!(output.contains("<다시>\r\n"), "{output:?}");
        assert!(!output.contains("ready"), "{output:?}");

        // A client without any output receives all of it, and replaces the other one.
        let mut newer_attachment = session.attach(None);
        assert_eq!(newer_attachment.start_offset, 0);
        let output = read_until(&mut newer_attachment, "30 100\r\n").await?;
        assert!(output.starts_with("ready\r\n"), "{output:?}");
        assert_eq!(next_update(&mut attachment).await?, PtyUpdate::Replaced);
        drop(attachment);
        assert!(manager.list()[0].is_attached);

        manager.close_all().await;
        assert!(manager.list().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn test_output_waits_for_attached_client_only() -> Result<()> {
        let manager = manager();
        let session = manager
            .create(
                shell_command("head -c 2000000 /dev/zero | tr '\\0' x; echo; echo end; sleep 100"),
                SIZE,
            )
            .await?;
        let mut attachment = session.attach(Some(0));
        let mut received = 0;
        while let Ok(update) =
            tokio::time::timeout(Duration::from_millis(500), attachment.next_update()).await
        {
            let PtyUpdate::Output(bytes) = update? else {
                anyhow::bail!("the terminal ended early");
            };
            received += bytes.len();
        }
        assert!(received <= PTY_SCROLLBACK_CAPACITY, "{received}");
        attachment.acknowledge(attachment.sent_offset);
        assert!(matches!(
            next_update(&mut attachment).await?,
            PtyUpdate::Output(_)
        ));

        drop(attachment);
        tokio::time::timeout(Duration::from_secs(20), async {
            while lock(&session.state).scrollback.end_offset() < 2_000_007 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let mut attachment = session.attach(Some(0));
        assert!(attachment.start_offset > 0);
        read_until(&mut attachment, "end\r\n").await?;
        manager.close_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_closing_ends_processes_that_ignore_hangups() -> Result<()> {
        let manager = manager();
        let session = manager
            .create(
                shell_command("trap '' HUP; echo pid=$$; while true; do sleep 1; done"),
                SIZE,
            )
            .await?;
        let mut attachment = session.attach(Some(0));
        let output = read_until(&mut attachment, "\r\n").await?;
        let process_id = output
            .trim()
            .strip_prefix("pid=")
            .context("no process ID")?
            .parse()?;
        assert_eq!(unsafe { libc::kill(process_id, 0) }, 0);
        manager.close(session.id()).await;
        assert_eq!(unsafe { libc::kill(process_id, 0) }, -1);
        Ok(())
    }

    #[tokio::test]
    async fn test_invalid_commands_are_reported() -> Result<()> {
        let manager = manager();
        let missing_directory = PtyCommand {
            cwd: Some("/missing/directory".into()),
            ..PtyCommand::default()
        };
        assert!(manager.create(missing_directory, SIZE).await.is_err());
        let missing_program = PtyCommand {
            program: Some("/missing/program".into()),
            ..PtyCommand::default()
        };
        assert!(manager.create(missing_program, SIZE).await.is_err());
        assert!(manager.list().is_empty());
        Ok(())
    }
}
