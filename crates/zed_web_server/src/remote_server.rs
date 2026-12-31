use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use tempfile::TempDir;
use tokio::{
    net::UnixStream,
    process::{Child, Command},
    sync::Mutex,
    time::Instant,
};

const BINARY_NAME: &str = "remote-server";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Runs Zed's `remote-server`, whose project state outlives individual connections to it.
pub struct RemoteServer {
    binary: PathBuf,
    process: Mutex<Option<RemoteServerProcess>>,
}

struct RemoteServerProcess {
    child: Child,
    runtime_dir: TempDir,
    /// The session that this process holds the state of, once there is one.
    session: ProcessSession,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProcessSession {
    /// Nothing has connected yet.
    Unused,
    /// Clients that don't identify themselves have connected.
    Shared,
    Exclusive(String),
}

/// The state that a client expects to find on the remote server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionRequest {
    /// Whatever state there is. The client synchronizes with it on its own.
    Shared,
    /// None, because the client has just started.
    New(String),
    /// The state of its earlier connections.
    Resume(String),
}

pub struct RemoteServerStreams {
    pub stdin: UnixStream,
    pub stdout: UnixStream,
    pub stderr: UnixStream,
}

impl RemoteServer {
    /// The process only starts with the first connection.
    pub fn new(binary: PathBuf) -> Self {
        Self {
            binary,
            process: Mutex::new(None),
        }
    }

    pub async fn is_running(&self) -> bool {
        match self.process.lock().await.as_mut() {
            Some(process) => match process.child.try_wait() {
                Ok(status) => status.is_none(),
                Err(error) => {
                    log::warn!("failed to check on remote-server: {error}");
                    false
                }
            },
            None => false,
        }
    }

    /// Opens a connection. The server handles one at a time, so the previous one must be closed.
    /// Returns `None` if the session to resume is gone.
    pub async fn connect(&self, request: SessionRequest) -> Result<Option<RemoteServerStreams>> {
        let mut process = self.process.lock().await;
        // The server exits on its own after ten minutes without a connection.
        let is_running = match process.as_mut() {
            Some(process) => process.child.try_wait()?.is_none(),
            None => false,
        };
        let current_session = process
            .as_ref()
            .filter(|_| is_running)
            .map(|process| &process.session);
        let (session, needs_restart) = match request {
            SessionRequest::Shared => (ProcessSession::Shared, current_session.is_none()),
            SessionRequest::New(id) => (
                ProcessSession::Exclusive(id),
                current_session != Some(&ProcessSession::Unused),
            ),
            SessionRequest::Resume(id) => {
                let session = ProcessSession::Exclusive(id);
                if current_session != Some(&session) {
                    return Ok(None);
                }
                (session, false)
            }
        };
        if needs_restart {
            if let Some(process) = process.take() {
                log::info!("starting remote-server again");
                process.stop().await?;
            }
            *process = Some(RemoteServerProcess::spawn(&self.binary).await?);
        }
        let process = process.as_mut().context("remote-server is not running")?;
        process.session = session;
        process.connect().await.map(Some)
    }

    pub async fn stop(&self) -> Result<()> {
        match self.process.lock().await.take() {
            Some(process) => process.stop().await,
            None => Ok(()),
        }
    }
}

impl RemoteServerProcess {
    async fn stop(mut self) -> Result<()> {
        if self.child.try_wait()?.is_none() {
            self.child
                .kill()
                .await
                .context("failed to stop remote-server")?;
        }
        self.runtime_dir
            .close()
            .context("failed to remove the runtime directory of remote-server")
    }

    async fn spawn(binary: &Path) -> Result<Self> {
        // Unlike the directory's parent, which other users may share, it is only accessible to
        // the current user.
        let runtime_dir = tempfile::Builder::new()
            .prefix("zed-web-")
            .tempdir()
            .context("failed to create a runtime directory for remote-server")?;
        let path = runtime_dir.path();
        let mut child = Command::new(binary)
            .arg("run")
            .arg("--log-file")
            .arg(path.join("server.log"))
            .arg("--pid-file")
            .arg(path.join("server.pid"))
            .arg("--stdin-socket")
            .arg(path.join("stdin.sock"))
            .arg("--stdout-socket")
            .arg(path.join("stdout.sock"))
            .arg("--stderr-socket")
            .arg(path.join("stderr.sock"))
            // It removes outdated installations of itself relative to the working directory.
            .current_dir(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed to run {}", binary.display()))?;

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while !["stdin.sock", "stdout.sock", "stderr.sock"]
            .iter()
            .all(|socket| path.join(socket).exists())
        {
            if let Some(status) = child.try_wait()? {
                bail!(
                    "remote-server exited during startup with {status}\n{}",
                    read_log(path).await
                );
            }
            ensure!(
                Instant::now() < deadline,
                "remote-server did not open its sockets within {STARTUP_TIMEOUT:?}\n{}",
                read_log(path).await
            );
            tokio::time::sleep(STARTUP_POLL_INTERVAL).await;
        }
        log::info!(
            "started {} in {}",
            binary.display(),
            runtime_dir.path().display()
        );
        Ok(Self {
            child,
            runtime_dir,
            session: ProcessSession::Unused,
        })
    }

    async fn connect(&self) -> Result<RemoteServerStreams> {
        let connect = async |socket: &str| {
            UnixStream::connect(self.runtime_dir.path().join(socket))
                .await
                .with_context(|| format!("failed to connect to {socket} of remote-server"))
        };
        Ok(RemoteServerStreams {
            stdin: connect("stdin.sock").await?,
            stdout: connect("stdout.sock").await?,
            stderr: connect("stderr.sock").await?,
        })
    }
}

async fn read_log(runtime_dir: &Path) -> String {
    match tokio::fs::read_to_string(runtime_dir.join("server.log")).await {
        Ok(log) => log,
        Err(error) => format!("(its log is not available: {error})"),
    }
}

/// Finds a `remote-server` next to this executable, or in the working directory's build output.
pub fn find_binary() -> Result<PathBuf> {
    let sibling = std::env::current_exe()
        .context("failed to locate this executable")?
        .with_file_name(BINARY_NAME);
    let candidates = [
        sibling,
        Path::new("target/debug").join(BINARY_NAME),
        Path::new("target/release").join(BINARY_NAME),
    ];
    for candidate in &candidates {
        if candidate.is_file() {
            return resolve_binary(candidate);
        }
    }
    bail!(
        "could not find {BINARY_NAME}; build it with `cargo build -p remote_server` or pass \
         `--remote-server-bin` (looked at {})",
        candidates
            .iter()
            .map(|candidate| candidate.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Makes the path absolute, because `remote-server` runs in a different working directory.
pub fn resolve_binary(path: &Path) -> Result<PathBuf> {
    path.canonicalize()
        .with_context(|| format!("could not find {}", path.display()))
}
