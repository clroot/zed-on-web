//! Drives the real `remote-server` through `zed_web_server`, the way a browser does. Build it with
//! `cargo build -p remote_server --features gpui_platform/runtime_shaders` first.

use std::{
    collections::VecDeque,
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use async_tungstenite::{
    tokio::connect_async,
    tungstenite::{
        self, Message,
        client::IntoClientRequest as _,
        http::{HeaderValue, StatusCode},
    },
};
use futures::{FutureExt as _, StreamExt as _, channel::mpsc, select_biased};
use proto::{REMOTE_SERVER_PROJECT_ID, envelope::Payload};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpStream,
    process::{Child, Command},
    task::{JoinHandle, LocalSet},
};
use web_transport::{
    Attachment, CLOSE_CODE_REPLACED, CLOSE_CODE_SESSION_LOST, IncomingMessage, LineSplitter,
    ProcessClientMessage, ProcessCommand, ProcessServerMessage, PtyClientMessage, PtyCommand,
    PtyServerMessage, PtySize, RemoteBuffer, RpcSession,
};

const TIMEOUT: Duration = Duration::from_secs(30);
const TOKEN: &str = "test-token";
const FILE_NAME: &str = "hello.txt";
const FILE_CONTENT: &str = "안녕하세요, Zed!\nhello from disk\n";

async fn with_timeout<T>(description: &str, future: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .with_context(|| format!("timed out: {description}"))?
        .with_context(|| description.to_string())
}

struct TestServer {
    child: Child,
    host: String,
    /// Where the `remote-server` processes that were started so far keep their sockets.
    runtime_dirs: Arc<Mutex<Vec<PathBuf>>>,
    workspace: TempDir,
    home: TempDir,
}

impl TestServer {
    async fn start(extra_arguments: &[&str]) -> Result<Self> {
        let workspace = tempfile::tempdir()?;
        let path = workspace.path().to_string_lossy().into_owned();
        let arguments = [&["--workspace", &path], extra_arguments].concat();
        Self::start_in(workspace, &arguments).await
    }

    /// `workspace` only becomes the default if the arguments say so.
    async fn start_in(workspace: TempDir, arguments: &[&str]) -> Result<Self> {
        std::fs::write(workspace.path().join(FILE_NAME), FILE_CONTENT)?;
        std::fs::create_dir(workspace.path().join("source"))?;
        std::fs::write(workspace.path().join("source/main.rs"), "fn main() {}\n")?;

        // Keeps the server away from the user's own settings.
        let home = tempfile::tempdir()?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_zed_web_server"))
            .args(["--port", "0"])
            .args(arguments)
            .env("HOME", home.path())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env("RUST_LOG", "info")
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        let stderr = child.stderr.take().context("stderr is piped")?;
        let mut lines = BufReader::new(stderr).lines();
        let runtime_dirs = Arc::<Mutex<Vec<PathBuf>>>::default();
        let mut output = String::new();
        let host = with_timeout("starting zed_web_server", async {
            loop {
                let Some(line) = lines.next_line().await? else {
                    bail!("zed_web_server exited:\n{output}");
                };
                if let Some((_, host)) = line.split_once("listening on http://") {
                    return Ok(host.to_string());
                }
                output.push_str(&line);
                output.push('\n');
            }
        })
        .await?;
        // Keeps the pipe from filling up or breaking.
        tokio::spawn({
            let runtime_dirs = runtime_dirs.clone();
            async move {
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.contains("started ")
                        && let Some((_, path)) = line.rsplit_once(" in ")
                        && path.contains("zed-web-")
                    {
                        runtime_dirs
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(path.into());
                    }
                    eprintln!("{line}");
                }
            }
        });
        Ok(Self {
            child,
            host,
            runtime_dirs,
            workspace,
            home,
        })
    }

    fn runtime_dirs(&self) -> Vec<PathBuf> {
        self.runtime_dirs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn workspace_path(&self) -> Result<String> {
        Ok(self
            .workspace
            .path()
            .canonicalize()?
            .to_string_lossy()
            .into_owned())
    }

    async fn stop(mut self) -> Result<()> {
        let process_id = self.child.id().context("zed_web_server is not running")?;
        send_signal("TERM", &process_id.to_string()).await?;
        let status = with_timeout("stopping zed_web_server", async {
            Ok(self.child.wait().await?)
        })
        .await?;
        ensure!(status.success(), "zed_web_server exited with {status}");
        for runtime_dir in self.runtime_dirs() {
            ensure!(
                !runtime_dir.exists(),
                "{} was not removed",
                runtime_dir.display()
            );
        }
        Ok(())
    }

    /// Returns the status code, the headers in lowercase, and the body.
    async fn get(&self, path: &str, headers: &str) -> Result<(u16, String, String)> {
        self.get_from_host(path, &self.host, headers).await
    }

    async fn get_from_host(
        &self,
        path: &str,
        host: &str,
        headers: &str,
    ) -> Result<(u16, String, String)> {
        with_timeout(path, async {
            let mut stream = TcpStream::connect(&self.host).await?;
            stream
                .write_all(
                    format!(
                        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{headers}\r\n"
                    )
                    .as_bytes(),
                )
                .await?;
            let mut response = String::new();
            stream.read_to_string(&mut response).await?;
            let (head, body) = response.split_once("\r\n\r\n").context("no body")?;
            let status = head.split(' ').nth(1).context("no status")?.parse()?;
            Ok((status, head.to_lowercase(), body.to_string()))
        })
        .await
    }

    async fn websocket_status(&self, path: &str, headers: &[(&'static str, &str)]) -> Result<u16> {
        match self.open_websocket(path, headers).await {
            Ok(_) => Ok(StatusCode::SWITCHING_PROTOCOLS.as_u16()),
            Err(error) => match error.downcast::<tungstenite::Error>()? {
                tungstenite::Error::Http(response) => Ok(response.status().as_u16()),
                error => Err(error.into()),
            },
        }
    }

    async fn open_websocket(
        &self,
        path: &str,
        headers: &[(&'static str, &str)],
    ) -> Result<async_tungstenite::WebSocketStream<async_tungstenite::tokio::TokioAdapter<TcpStream>>>
    {
        let mut request = format!("ws://{}{path}", self.host).into_client_request()?;
        for (name, value) in headers {
            request
                .headers_mut()
                .insert(*name, HeaderValue::from_str(value)?);
        }
        let stream = TcpStream::connect(&self.host).await?;
        let (socket, _) = async_tungstenite::tokio::client_async(request, stream).await?;
        Ok(socket)
    }

    /// Attaches the session through a new WebSocket. The task ends with the close code.
    async fn attach(
        &self,
        session: &RpcSession,
        headers: &[(&'static str, &str)],
    ) -> Result<(Attachment, JoinHandle<Result<Option<u16>>>)> {
        self.attach_to("/ws/rpc", session, headers).await
    }

    async fn attach_to(
        &self,
        path: &str,
        session: &RpcSession,
        headers: &[(&'static str, &str)],
    ) -> Result<(Attachment, JoinHandle<Result<Option<u16>>>)> {
        let mut socket = self.open_websocket(path, headers).await?;
        let (outgoing_sender, mut outgoing) = mpsc::unbounded();
        let attachment = session.attach(outgoing_sender);
        let connection = tokio::task::spawn_local({
            let session = session.clone();
            async move {
                loop {
                    select_biased! {
                        message = socket.next().fuse() => match message.transpose()? {
                            Some(Message::Binary(bytes)) => session.handle_message(&bytes)?,
                            Some(Message::Close(frame)) => {
                                return Ok(frame.map(|frame| frame.code.into()));
                            }
                            Some(_) => {}
                            None => return Ok(None),
                        },
                        message = outgoing.next() => match message {
                            Some(message) => {
                                socket.send(Message::Binary(message.into())).await?;
                            }
                            None => {
                                socket.close(None).await?;
                                return Ok(None);
                            }
                        },
                    }
                }
            }
        });
        let attachment = with_timeout("attaching", attachment).await?;
        Ok((attachment, connection))
    }
}

async fn send_signal(signal: &str, process_id: &str) -> Result<()> {
    let status = Command::new("kill")
        .args([&format!("-{signal}"), process_id])
        .status()
        .await?;
    ensure!(status.success(), "could not signal process {process_id}");
    Ok(())
}

async fn add_worktree(session: &RpcSession, path: String) -> Result<u64> {
    let response = with_timeout(
        "adding the worktree",
        session.request(proto::AddWorktree {
            path,
            project_id: REMOTE_SERVER_PROJECT_ID,
            visible: true,
        }),
    )
    .await?;
    Ok(response.worktree_id)
}

async fn wait_for_entry(
    messages: &mut mpsc::UnboundedReceiver<IncomingMessage>,
    worktree_id: u64,
    path: &str,
) -> Result<()> {
    with_timeout(&format!("waiting for the entry {path}"), async {
        while let Some(message) = messages.next().await {
            if let Payload::UpdateWorktree(update) = message.payload
                && update.worktree_id == worktree_id
                && update
                    .updated_entries
                    .iter()
                    .any(|entry| entry.path == path && !entry.is_dir)
            {
                return Ok(());
            }
        }
        bail!("the session ended")
    })
    .await
}

async fn open_buffer(
    session: &RpcSession,
    messages: &mut mpsc::UnboundedReceiver<IncomingMessage>,
    worktree_id: u64,
    path: &str,
) -> Result<RemoteBuffer> {
    let request = session.request(proto::OpenBufferByPath {
        project_id: REMOTE_SERVER_PROJECT_ID,
        worktree_id,
        path: path.into(),
    });
    let buffer_id = with_timeout("opening the buffer", request).await?.buffer_id;
    with_timeout("receiving the buffer", async {
        use proto::create_buffer_for_peer::Variant;
        let mut buffer = None;
        while let Some(message) = messages.next().await {
            let Payload::CreateBufferForPeer(message) = message.payload else {
                continue;
            };
            match message.variant {
                Some(Variant::State(state)) if state.id == buffer_id => {
                    buffer = Some(RemoteBuffer::new(state)?);
                }
                Some(Variant::Chunk(chunk)) if chunk.buffer_id == buffer_id => {
                    let buffer = buffer.as_mut().context("chunk before state")?;
                    buffer.apply_operations(chunk.operations)?;
                    if chunk.is_last {
                        break;
                    }
                }
                _ => {}
            }
        }
        buffer.context("the session ended")
    })
    .await
}

async fn save_buffer(session: &RpcSession, buffer: &mut RemoteBuffer) -> Result<()> {
    let operations = buffer.pending_operations().to_vec();
    let operation_count = operations.len();
    let update = session.request(proto::UpdateBuffer {
        project_id: REMOTE_SERVER_PROJECT_ID,
        buffer_id: buffer.id(),
        operations,
    });
    with_timeout("updating the buffer", update).await?;
    buffer.acknowledge_operations(operation_count);

    let save = session.request(proto::SaveBuffer {
        project_id: REMOTE_SERVER_PROJECT_ID,
        buffer_id: buffer.id(),
        version: buffer.version(),
        new_path: None,
    });
    let saved = with_timeout("saving the buffer", save).await?;
    buffer.did_save(&saved.version, saved.mtime);
    ensure!(!buffer.is_dirty(), "the buffer is still dirty after saving");
    Ok(())
}

fn read_file(server: &TestServer, path: impl AsRef<Path>) -> Result<String> {
    Ok(std::fs::read_to_string(server.workspace.path().join(path))?)
}

#[tokio::test]
async fn test_edits_reach_disk_and_session_survives_reconnecting() -> Result<()> {
    LocalSet::new()
        .run_until(async {
            let server = TestServer::start(&["--auth-token", TOKEN]).await?;
            let authorization = format!("Bearer {TOKEN}");
            let headers = [("authorization", authorization.as_str())];

            let session = RpcSession::new(1000);
            let mut messages = session.subscribe();
            let (attachment, connection) = server.attach(&session, &headers).await?;
            assert_eq!(attachment, Attachment::New);

            let worktree_id = add_worktree(&session, server.workspace_path()?).await?;
            wait_for_entry(&mut messages, worktree_id, FILE_NAME).await?;
            let mut buffer = open_buffer(&session, &mut messages, worktree_id, FILE_NAME).await?;
            assert_eq!(buffer.text(), FILE_CONTENT);

            let greeting_end = "안녕하세요".len();
            buffer.edit(greeting_end..greeting_end, " 여러분")?;
            buffer.edit(0..0, "# ")?;
            buffer.edit(0..1, "##")?;
            save_buffer(&session, &mut buffer).await?;
            let first_save = "## 안녕하세요 여러분, Zed!\nhello from disk\n";
            assert_eq!(read_file(&server, FILE_NAME)?, first_save);

            let missing = session.request(proto::OpenBufferByPath {
                project_id: REMOTE_SERVER_PROJECT_ID,
                worktree_id,
                path: "../outside.txt".into(),
            });
            assert!(
                with_timeout("opening an invalid path", missing)
                    .await
                    .is_err()
            );

            // The page loses its connection. A file that appears meanwhile must still show up.
            session.detach();
            with_timeout("closing the socket", async { connection.await? }).await?;
            std::fs::write(server.workspace.path().join("while-away.txt"), "")?;

            let (attachment, connection) = server.attach(&session, &headers).await?;
            assert_eq!(attachment, Attachment::Resumed);
            wait_for_entry(&mut messages, worktree_id, "while-away.txt").await?;

            // The buffer opened through the first connection is still usable.
            let text_len = buffer.text().len();
            buffer.edit(text_len..text_len, "다시 연결됨\n")?;
            save_buffer(&session, &mut buffer).await?;
            assert_eq!(
                read_file(&server, FILE_NAME)?,
                format!("{first_save}다시 연결됨\n")
            );

            // Changes that other programs make to the file reach the buffer.
            let changed_text = "changed by another program\n";
            std::fs::write(server.workspace.path().join(FILE_NAME), changed_text)?;
            with_timeout("waiting for the changed file", async {
                while buffer.text() != changed_text {
                    let message = messages.next().await.context("the session ended")?;
                    match message.payload {
                        Payload::UpdateBuffer(update) if update.buffer_id == buffer.id() => {
                            buffer.apply_operations(update.operations)?;
                        }
                        Payload::BufferReloaded(reloaded) => {
                            buffer.did_save(&reloaded.version, reloaded.mtime);
                        }
                        Payload::UpdateBufferFile(update) if update.buffer_id == buffer.id() => {
                            buffer.did_update_file(&update.file.context("no file")?);
                            if buffer.has_changed_on_disk() {
                                session
                                    .request(proto::ReloadBuffers {
                                        project_id: REMOTE_SERVER_PROJECT_ID,
                                        buffer_ids: vec![buffer.id()],
                                    })
                                    .await?;
                            }
                        }
                        _ => {}
                    }
                }
                Ok(())
            })
            .await?;

            // Another page takes over while the first one is still connected.
            let other_session = RpcSession::new(2000);
            let mut other_messages = other_session.subscribe();
            let (attachment, _other_connection) = server.attach(&other_session, &headers).await?;
            assert_eq!(attachment, Attachment::New);
            let close_code = with_timeout("being replaced", async { connection.await? }).await?;
            assert_eq!(close_code, Some(CLOSE_CODE_REPLACED));

            let other_worktree_id = add_worktree(&other_session, server.workspace_path()?).await?;
            assert_ne!(other_worktree_id, worktree_id);
            let other_buffer = open_buffer(
                &other_session,
                &mut other_messages,
                other_worktree_id,
                FILE_NAME,
            )
            .await?;
            assert_eq!(other_buffer.text(), buffer.text());

            // The first page can take the session back, but has to start over.
            session.detach();
            let (attachment, _connection) = server.attach(&session, &headers).await?;
            assert_eq!(attachment, Attachment::Reset);

            server.stop().await
        })
        .await
}

#[tokio::test]
async fn test_remote_server_is_restarted_after_it_exits() -> Result<()> {
    LocalSet::new()
        .run_until(async {
            let server = TestServer::start(&[]).await?;
            let session = RpcSession::new(1000);
            let mut messages = session.subscribe();
            let (_, connection) = server.attach(&session, &[]).await?;
            let worktree_id = add_worktree(&session, server.workspace_path()?).await?;
            wait_for_entry(&mut messages, worktree_id, FILE_NAME).await?;

            let runtime_dirs = server.runtime_dirs();
            let runtime_dir = runtime_dirs.first().context("no remote server started")?;
            let process_id = std::fs::read_to_string(runtime_dir.join("server.pid"))?;
            send_signal("KILL", process_id.trim()).await?;
            let close_code = with_timeout("losing the server", async { connection.await? }).await?;
            assert_eq!(close_code, Some(1011));
            session.detach();

            let (attachment, _connection) = server.attach(&session, &[]).await?;
            assert_eq!(attachment, Attachment::Reset);
            let worktree_id = add_worktree(&session, server.workspace_path()?).await?;
            let buffer =
                open_buffer(&session, &mut messages, worktree_id, "source/main.rs").await?;
            assert_eq!(buffer.text(), "fn main() {}\n");
            server.stop().await
        })
        .await
}

#[tokio::test]
async fn test_identified_sessions_have_their_own_state() -> Result<()> {
    LocalSet::new()
        .run_until(async {
            let server = TestServer::start(&[]).await?;
            let session = RpcSession::new(1000);
            let mut messages = session.subscribe();
            let (_, connection) = server
                .attach_to("/ws/rpc?session=first", &session, &[])
                .await?;
            let worktree_id = add_worktree(&session, server.workspace_path()?).await?;
            wait_for_entry(&mut messages, worktree_id, FILE_NAME).await?;

            session.detach();
            with_timeout("closing the socket", async { connection.await? }).await?;
            let resume_first = "/ws/rpc?session=first&resume=true";
            let (attachment, connection) = server.attach_to(resume_first, &session, &[]).await?;
            assert_eq!(attachment, Attachment::Resumed);
            open_buffer(&session, &mut messages, worktree_id, FILE_NAME).await?;

            // A new page finds none of the state of the first one, which keeps running.
            let other_session = RpcSession::new(2000);
            let (attachment, _other_connection) = server
                .attach_to("/ws/rpc?session=second", &other_session, &[])
                .await?;
            assert_eq!(attachment, Attachment::New);
            let request = other_session.request(proto::OpenBufferByPath {
                project_id: REMOTE_SERVER_PROJECT_ID,
                worktree_id,
                path: FILE_NAME.into(),
            });
            assert!(
                with_timeout("opening a file of the first session", request)
                    .await
                    .is_err()
            );
            open_buffer(&session, &mut messages, worktree_id, "source/main.rs").await?;

            // The same session can only be connected once.
            let resumed_session = RpcSession::new(3000);
            server
                .attach_to(resume_first, &resumed_session, &[])
                .await?;
            let close_code = with_timeout("being replaced", async { connection.await? }).await?;
            assert_eq!(close_code, Some(CLOSE_CODE_REPLACED));

            let mut socket = server
                .open_websocket("/ws/rpc?session=unknown&resume=true", &[])
                .await?;
            let message = with_timeout("being refused", async {
                Ok(socket.next().await.context("the socket closed")??)
            })
            .await?;
            let Message::Close(Some(frame)) = message else {
                bail!("expected a close frame, but got {message:?}");
            };
            assert_eq!(u16::from(frame.code), CLOSE_CODE_SESSION_LOST);
            assert_eq!(server.runtime_dirs().len(), 2);
            server.stop().await
        })
        .await
}

#[tokio::test]
async fn test_two_projects_are_edited_at_the_same_time() -> Result<()> {
    LocalSet::new()
        .run_until(async {
            let directory = tempfile::tempdir()?;
            for name in ["project-a", "project-b"] {
                std::fs::create_dir(directory.path().join(name))?;
                std::fs::write(directory.path().join(name).join(FILE_NAME), name)?;
            }
            let server = TestServer::start_in(directory, &[]).await?;
            assert!(server.runtime_dirs().is_empty());

            let mut tabs = Vec::new();
            for (index, name) in ["project-a", "project-b"].into_iter().enumerate() {
                let session = RpcSession::new(1000 * (index as u32 + 1));
                let mut messages = session.subscribe();
                let path = format!("/ws/rpc?session=tab-{index}");
                let (attachment, connection) = server.attach_to(&path, &session, &[]).await?;
                assert_eq!(attachment, Attachment::New);
                let project = format!("{}/{name}", server.workspace_path()?);
                let worktree_id = add_worktree(&session, project).await?;
                let buffer = open_buffer(&session, &mut messages, worktree_id, FILE_NAME).await?;
                assert_eq!(buffer.text(), name);
                tabs.push((name, session, buffer, connection));
            }
            assert_eq!(server.runtime_dirs().len(), 2);

            // Alternates between the tabs, so that each is used after the other one was.
            for round in ["first ", "second "] {
                for (name, session, buffer, connection) in &mut tabs {
                    buffer.edit(0..0, round)?;
                    save_buffer(session, buffer).await?;
                    assert_eq!(
                        read_file(&server, format!("{name}/{FILE_NAME}"))?,
                        buffer.text()
                    );
                    assert!(!connection.is_finished(), "{name} was disconnected");
                }
            }
            assert_eq!(
                read_file(&server, "project-a/hello.txt")?,
                "second first project-a"
            );
            assert_eq!(
                read_file(&server, "project-b/hello.txt")?,
                "second first project-b"
            );
            server.stop().await
        })
        .await
}

fn encode_query(value: &str) -> String {
    value
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect::<String>()
}

async fn list_directory(server: &TestServer, query: &str) -> Result<(u16, Value)> {
    let (status, _, body) = server.get(&format!("/api/fs/list{query}"), "").await?;
    Ok((status, serde_json::from_str(&body).unwrap_or(Value::Null)))
}

fn entry_names(listing: &Value) -> Vec<&str> {
    listing["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["name"].as_str())
        .collect()
}

#[tokio::test]
async fn test_directories_can_be_browsed_without_a_workspace() -> Result<()> {
    let server = TestServer::start_in(tempfile::tempdir()?, &[]).await?;
    let home = server.home.path().canonicalize()?;
    for path in ["zebra", "Apple/.git", "mango 망고/inner", ".config"] {
        std::fs::create_dir_all(home.join(path))?;
    }
    std::fs::write(home.join("file.txt"), "")?;
    let home = home.to_string_lossy().into_owned();

    let (_, _, body) = server.get("/api/config", "").await?;
    let configuration = serde_json::from_str::<Value>(&body)?;
    assert_eq!(configuration["workspace_path"], Value::Null);
    assert_eq!(configuration["home_dir"], json!(home));
    assert_eq!(configuration["rpc_available"], true);

    let (status, listing) = list_directory(&server, "").await?;
    assert_eq!(status, 200);
    assert_eq!(listing["path"], json!(home));
    assert_eq!(listing["root_dir"], Value::Null);
    assert_eq!(entry_names(&listing), ["Apple", "mango 망고", "zebra"]);
    assert_eq!(
        listing["entries"][0],
        json!({ "name": "Apple", "path": format!("{home}/Apple"), "is_git_repo": true })
    );
    assert_eq!(listing["entries"][1]["is_git_repo"], false);

    let (_, listing) = list_directory(&server, "?path=~&include_hidden=true").await?;
    assert_eq!(
        entry_names(&listing),
        [".config", "Apple", "mango 망고", "zebra"]
    );
    let path = encode_query("~/mango 망고");
    let (_, listing) = list_directory(&server, &format!("?path={path}")).await?;
    assert_eq!(listing["parent"], json!(home));
    assert_eq!(entry_names(&listing), ["inner"]);

    for (path, expected_status) in [("~/missing", 404), ("~/file.txt", 400), ("relative", 400)] {
        let (status, _) = list_directory(&server, &format!("?path={path}")).await?;
        assert_eq!(status, expected_status, "{path}");
    }

    // Nothing says where to start, so these start in the home directory.
    let mut connection = ProcessConnection::spawn_shell(&server, "pwd -P").await?;
    assert_eq!(connection.next_line().await?, home);
    server.stop().await
}

async fn create_terminal(server: &TestServer, cwd: String) -> Result<TerminalConnection> {
    let mut connection = TerminalConnection::open(server).await?;
    connection
        .send(&PtyClientMessage::Create {
            command: PtyCommand {
                cwd: Some(cwd),
                program: Some("/bin/sh".into()),
                arguments: vec!["-c".into(), "pwd -P; sleep 100".into()],
                ..PtyCommand::default()
            },
            size: PTY_SIZE,
        })
        .await?;
    Ok(connection)
}

#[tokio::test]
async fn test_root_dir_applies_to_everything_that_opens_a_directory() -> Result<()> {
    LocalSet::new()
        .run_until(async {
            let directory = tempfile::tempdir()?;
            let base = directory.path().canonicalize()?;
            for path in ["root/project-a", "root/project-b", "outside/secret"] {
                std::fs::create_dir_all(base.join(path))?;
            }
            std::os::unix::fs::symlink(base.join("outside"), base.join("root/escape"))?;
            let root = base.join("root").to_string_lossy().into_owned();
            let server = TestServer::start_in(directory, &["--root-dir", &root]).await?;

            let (status, listing) = list_directory(&server, "").await?;
            assert_eq!(status, 200);
            assert_eq!(listing["path"], json!(root));
            assert_eq!(listing["root_dir"], json!(root));
            assert_eq!(listing["parent"], Value::Null);
            assert_eq!(entry_names(&listing), ["project-a", "project-b"]);

            let session = RpcSession::new(1000);
            let (_, _connection) = server
                .attach_to("/ws/rpc?session=tab", &session, &[])
                .await?;
            for path in [
                format!("{root}/.."),
                format!("{root}/project-a/../../outside"),
                format!("{root}/escape"),
                format!("{root}/escape/secret"),
                "/".to_string(),
                "~".to_string(),
            ] {
                let query = format!("?path={}", encode_query(&path));
                assert_eq!(list_directory(&server, &query).await?.0, 403, "{path}");

                let mut terminal = create_terminal(&server, path.clone()).await?;
                let PtyServerMessage::Failed { message } = terminal.receive_message().await? else {
                    bail!("a terminal was started in {path}");
                };
                assert!(message.contains("--root-dir"), "{message}");

                let command = ProcessCommand {
                    program: "/bin/pwd".into(),
                    cwd: Some(path.clone()),
                    ..ProcessCommand::default()
                };
                let message = ProcessConnection::spawn(&server, command)
                    .await?
                    .err()
                    .with_context(|| format!("a process was started in {path}"))?;
                assert!(message.contains("--root-dir"), "{message}");

                assert!(
                    add_worktree(&session, path.clone()).await.is_err(),
                    "{path} was opened"
                );
                let request = session.request(proto::ListRemoteDirectory {
                    dev_server_id: REMOTE_SERVER_PROJECT_ID,
                    path: path.clone(),
                    config: None,
                });
                assert!(
                    with_timeout("being refused", request).await.is_err(),
                    "{path} was listed"
                );
            }

            // Being refused doesn't affect the rest of the session.
            for name in ["project-a", "project-b"] {
                let path = format!("{root}/{name}");
                add_worktree(&session, path.clone()).await?;
                let mut terminal = create_terminal(&server, path.clone()).await?;
                terminal.receive_message().await?;
                terminal.read_until(&format!("{path}\r\n")).await?;
                let mut process = ProcessConnection::spawn(
                    &server,
                    ProcessCommand {
                        program: "/bin/pwd".into(),
                        cwd: Some(path.clone()),
                        ..ProcessCommand::default()
                    },
                )
                .await?
                .map_err(|message| anyhow::anyhow!(message))?;
                let (output, _) = process.finish().await?;
                assert_eq!(String::from_utf8(output)?, format!("{path}\n"));
            }
            server.stop().await
        })
        .await
}

#[tokio::test]
async fn test_workspace_has_to_be_inside_of_root_dir() -> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = tempfile::tempdir()?;
    let output = with_timeout("refusing to start", async {
        Ok(Command::new(env!("CARGO_BIN_EXE_zed_web_server"))
            .args(["--port", "0", "--root-dir"])
            .arg(root.path())
            .arg("--workspace")
            .arg(workspace.path())
            .kill_on_drop(true)
            .output()
            .await?)
    })
    .await?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("outside of --root-dir"));
    Ok(())
}

const PTY_SIZE: PtySize = PtySize {
    columns: 90,
    rows: 20,
};

struct TerminalConnection {
    socket: async_tungstenite::WebSocketStream<async_tungstenite::tokio::TokioAdapter<TcpStream>>,
}

impl TerminalConnection {
    async fn open(server: &TestServer) -> Result<Self> {
        let socket = server.open_websocket("/ws/pty", &[]).await?;
        Ok(Self { socket })
    }

    async fn send(&mut self, message: &PtyClientMessage) -> Result<()> {
        let message = serde_json::to_string(message)?;
        Ok(self.socket.send(Message::Text(message.into())).await?)
    }

    async fn write(&mut self, input: &str) -> Result<()> {
        let input = input.as_bytes().to_vec();
        Ok(self.socket.send(Message::Binary(input.into())).await?)
    }

    async fn receive(&mut self) -> Result<Message> {
        with_timeout("receiving from the terminal", async {
            loop {
                match self.socket.next().await.context("the socket closed")?? {
                    Message::Ping(_) => {}
                    message => return Ok(message),
                }
            }
        })
        .await
    }

    async fn receive_message(&mut self) -> Result<PtyServerMessage> {
        match self.receive().await? {
            Message::Text(text) => Ok(serde_json::from_str(&text)?),
            message => bail!("expected text, but got {message:?}"),
        }
    }

    /// Returns the output up to the one that contains `expected`.
    async fn read_until(&mut self, expected: &str) -> Result<String> {
        let mut output = Vec::new();
        loop {
            let Message::Binary(bytes) = self.receive().await? else {
                bail!("the output ended: {:?}", String::from_utf8_lossy(&output));
            };
            output.extend(&bytes[..]);
            let text = String::from_utf8_lossy(&output);
            if text.contains(expected) {
                return Ok(text.into_owned());
            }
        }
    }
}

async fn process_exists(process_id: &str) -> Result<bool> {
    let status = Command::new("kill")
        .args(["-0", process_id])
        .stderr(Stdio::null())
        .status()
        .await?;
    Ok(status.success())
}

#[tokio::test]
async fn test_terminal_survives_reconnecting() -> Result<()> {
    let server = TestServer::start(&[]).await?;
    let mut connection = TerminalConnection::open(&server).await?;
    connection
        .send(&PtyClientMessage::Create {
            command: PtyCommand {
                program: Some("/bin/sh".into()),
                environment: [("PS1".to_string(), "$ ".to_string())].into(),
                ..PtyCommand::default()
            },
            size: PTY_SIZE,
        })
        .await?;
    let PtyServerMessage::Created { pty_id } = connection.receive_message().await? else {
        bail!("the terminal was not created");
    };
    connection
        .write("marker=kept; echo \"안녕 terminal\" && printf '\\033[32mOK\\033[0m\\n' && pwd\r")
        .await?;
    let workspace = format!("\n{}\r\n", server.workspace_path()?);
    let output = connection.read_until(&workspace).await?;
    assert!(output.contains("\n안녕 terminal\r\n"), "{output:?}");
    assert!(output.contains("\u{1b}[32mOK\u{1b}[0m\r\n"), "{output:?}");
    connection
        .send(&PtyClientMessage::Resize {
            size: PtySize {
                columns: 120,
                rows: 40,
            },
        })
        .await?;
    connection.write("stty size\r").await?;
    connection.read_until("\n40 120\r\n").await?;

    // The shell keeps running while nothing is connected.
    connection.write("sleep 1; echo aw''ay\r").await?;
    connection.read_until("aw''ay").await?;
    drop(connection);
    tokio::time::sleep(Duration::from_secs(2)).await;

    let mut connection = TerminalConnection::open(&server).await?;
    connection.send(&PtyClientMessage::List).await?;
    let PtyServerMessage::Listed { ptys } = connection.receive_message().await? else {
        bail!("the terminals were not listed");
    };
    assert_eq!(ptys.len(), 1);
    assert_eq!(ptys[0].pty_id, pty_id);
    assert_eq!(ptys[0].cwd, server.workspace_path()?);
    assert!(!ptys[0].is_attached);

    let attach = PtyClientMessage::Attach {
        pty_id: pty_id.clone(),
        size: PTY_SIZE,
        offset: None,
    };
    connection.send(&attach).await?;
    let PtyServerMessage::Attached {
        offset: 0,
        replay_length,
        ..
    } = connection.receive_message().await?
    else {
        bail!("the terminal was not attached");
    };
    let replay = connection.read_until("\naway\r\n").await?;
    assert!(replay.contains("안녕 terminal"), "{replay:?}");
    assert!(replay_length >= "안녕 terminal".len() as u64);
    connection.write("echo \"<$marker>\"; stty size\r").await?;
    let output = connection.read_until("\n20 90\r\n").await?;
    assert!(output.contains("\n<kept>\r\n"), "{output:?}");

    // A newer connection takes over, and can end the shell.
    let mut newer_connection = TerminalConnection::open(&server).await?;
    newer_connection.send(&attach).await?;
    newer_connection.receive_message().await?;
    newer_connection.read_until("<kept>").await?;
    loop {
        match connection.receive().await? {
            Message::Close(Some(frame)) => {
                assert_eq!(u16::from(frame.code), CLOSE_CODE_REPLACED);
                break;
            }
            Message::Binary(_) => {}
            message => bail!("expected to be replaced, but got {message:?}"),
        }
    }
    newer_connection.write("exit 7\r").await?;
    loop {
        match newer_connection.receive().await? {
            Message::Binary(_) => {}
            Message::Text(text) => {
                assert_eq!(
                    serde_json::from_str::<PtyServerMessage>(&text)?,
                    PtyServerMessage::Exited { exit_code: Some(7) }
                );
                break;
            }
            message => bail!("expected the exit code, but got {message:?}"),
        }
    }
    let mut connection = TerminalConnection::open(&server).await?;
    connection.send(&attach).await?;
    assert_eq!(
        connection.receive_message().await?,
        PtyServerMessage::NotFound { pty_id }
    );
    server.stop().await
}

#[tokio::test]
async fn test_terminals_end_when_closed_and_with_the_server() -> Result<()> {
    let server = TestServer::start(&[]).await?;
    let mut process_ids = Vec::new();
    let mut connections = Vec::new();
    for _ in 0..2 {
        let mut connection = TerminalConnection::open(&server).await?;
        connection
            .send(&PtyClientMessage::Create {
                command: PtyCommand {
                    program: Some("/bin/sh".into()),
                    arguments: vec!["-c".into(), "echo $$; sleep 100".into()],
                    ..PtyCommand::default()
                },
                size: PTY_SIZE,
            })
            .await?;
        connection.receive_message().await?;
        let output = connection.read_until("\r\n").await?;
        process_ids.push(output.trim().to_string());
        connections.push(connection);
    }
    for process_id in &process_ids {
        assert!(process_exists(process_id).await?);
    }

    let mut connection = connections.remove(0);
    connection.send(&PtyClientMessage::Close).await?;
    assert!(matches!(connection.receive().await?, Message::Close(_)));
    assert!(!process_exists(&process_ids[0]).await?);
    assert!(process_exists(&process_ids[1]).await?);

    server.stop().await?;
    assert!(!process_exists(&process_ids[1]).await?);
    Ok(())
}

/// Starts the shell that users get, instead of one that the client asks for.
#[tokio::test]
async fn test_default_shell_is_interactive() -> Result<()> {
    let server = TestServer::start(&[]).await?;
    let mut connection = TerminalConnection::open(&server).await?;
    connection
        .send(&PtyClientMessage::Create {
            command: PtyCommand::default(),
            size: PTY_SIZE,
        })
        .await?;
    connection.receive_message().await?;
    connection
        .write("case $- in *i*) echo inter''active $TERM;; esac\r")
        .await?;
    connection
        .read_until("interactive xterm-256color\r\n")
        .await?;
    connection.send(&PtyClientMessage::Close).await?;
    server.stop().await
}

struct ProcessConnection {
    socket: async_tungstenite::WebSocketStream<async_tungstenite::tokio::TokioAdapter<TcpStream>>,
    output: LineSplitter,
    lines: VecDeque<String>,
    error_output: Vec<String>,
}

impl ProcessConnection {
    /// Returns the message of the error if the process could not be started.
    async fn spawn(
        server: &TestServer,
        command: ProcessCommand,
    ) -> Result<std::result::Result<Self, String>> {
        let mut connection = Self {
            socket: server.open_websocket("/ws/process", &[]).await?,
            output: LineSplitter::default(),
            lines: VecDeque::new(),
            error_output: Vec::new(),
        };
        connection
            .send_message(&ProcessClientMessage::Spawn { command })
            .await?;
        let Message::Text(text) = connection.receive().await? else {
            bail!("expected text");
        };
        match serde_json::from_str(&text)? {
            ProcessServerMessage::Spawned => Ok(Ok(connection)),
            ProcessServerMessage::Failed { message } => Ok(Err(message)),
            message => bail!("unexpected message {message:?}"),
        }
    }

    async fn spawn_shell(server: &TestServer, script: &str) -> Result<Self> {
        let command = ProcessCommand {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), script.into()],
            ..ProcessCommand::default()
        };
        Self::spawn(server, command)
            .await?
            .map_err(|message| anyhow::anyhow!(message))
    }

    async fn send_message(&mut self, message: &ProcessClientMessage) -> Result<()> {
        let message = serde_json::to_string(message)?;
        Ok(self.socket.send(Message::Text(message.into())).await?)
    }

    async fn write(&mut self, input: Vec<u8>) -> Result<()> {
        Ok(self.socket.send(Message::Binary(input.into())).await?)
    }

    async fn receive(&mut self) -> Result<Message> {
        with_timeout("receiving from the process", async {
            loop {
                match self.socket.next().await.context("the socket closed")?? {
                    Message::Ping(_) => {}
                    message => return Ok(message),
                }
            }
        })
        .await
    }

    async fn next_line(&mut self) -> Result<String> {
        loop {
            if let Some(line) = self.lines.pop_front() {
                return Ok(line);
            }
            match self.receive().await? {
                Message::Binary(bytes) => {
                    for line in self.output.push(&bytes) {
                        self.lines.push_back(String::from_utf8(line)?);
                    }
                }
                Message::Text(text) => match serde_json::from_str(&text)? {
                    ProcessServerMessage::ErrorOutput { line } => self.error_output.push(line),
                    message => bail!("unexpected message {message:?}"),
                },
                message => bail!("unexpected message {message:?}"),
            }
        }
    }

    /// Returns the rest of the output, and the exit code.
    async fn finish(&mut self) -> Result<(Vec<u8>, Option<i32>)> {
        let mut output = Vec::new();
        loop {
            match self.receive().await? {
                Message::Binary(bytes) => output.extend(&bytes[..]),
                Message::Text(text) => match serde_json::from_str(&text)? {
                    ProcessServerMessage::ErrorOutput { line } => self.error_output.push(line),
                    ProcessServerMessage::Exited { exit_code } => return Ok((output, exit_code)),
                    message => bail!("unexpected message {message:?}"),
                },
                message => bail!("unexpected message {message:?}"),
            }
        }
    }

    async fn send_json(&mut self, message: Value) -> Result<()> {
        self.write(format!("{message}\n").into_bytes()).await
    }

    async fn next_json(&mut self) -> Result<Value> {
        Ok(serde_json::from_str(&self.next_line().await?)?)
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.send_json(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        self.next_json().await
    }
}

#[tokio::test]
async fn test_process_pipes_are_transparent() -> Result<()> {
    let server = TestServer::start(&[]).await?;

    // A terminal would echo, translate or act on these bytes.
    let input = (0..=u8::MAX).cycle().take(3_000_000).collect::<Vec<_>>();
    let mut connection = ProcessConnection::spawn_shell(&server, "cat; exit 7").await?;
    for chunk in input.chunks(700_000) {
        connection.write(chunk.to_vec()).await?;
    }
    connection
        .send_message(&ProcessClientMessage::CloseInput)
        .await?;
    let (output, exit_code) = connection.finish().await?;
    assert!(output == input, "received {} bytes", output.len());
    assert_eq!(exit_code, Some(7));

    let mut connection = ProcessConnection::spawn(
        &server,
        ProcessCommand {
            program: "sh".into(),
            arguments: vec![
                "-c".into(),
                "pwd -P; echo \"$GREETING\"; test -t 0 || echo pipe; echo '경고' >&2".into(),
            ],
            environment: [("GREETING".to_string(), "안녕 $HOME".to_string())].into(),
            cwd: Some(format!("{}/source", server.workspace_path()?)),
        },
    )
    .await?
    .map_err(|message| anyhow::anyhow!(message))?;
    let (output, exit_code) = connection.finish().await?;
    assert_eq!(
        String::from_utf8(output)?,
        format!("{}/source\n안녕 $HOME\npipe\n", server.workspace_path()?)
    );
    assert_eq!(connection.error_output, ["경고"]);
    assert_eq!(exit_code, Some(0));

    for command in [
        ProcessCommand {
            program: "/missing/program".into(),
            ..ProcessCommand::default()
        },
        ProcessCommand {
            program: "/bin/sh".into(),
            cwd: Some("/missing/directory".into()),
            ..ProcessCommand::default()
        },
    ] {
        let message = ProcessConnection::spawn(&server, command)
            .await?
            .err()
            .context("the process was started")?;
        assert!(message.contains("/missing/"), "{message}");
    }
    server.stop().await
}

#[tokio::test]
async fn test_processes_end_with_connection_and_server() -> Result<()> {
    let server = TestServer::start(&[]).await?;
    // Neither the program nor what it started ends voluntarily.
    let script = "trap '' TERM HUP; (while true; do sleep 1; done) & echo $! $$; wait; sleep 100";
    let mut connections = Vec::new();
    let mut process_ids = Vec::new();
    for _ in 0..2 {
        let mut connection = ProcessConnection::spawn_shell(&server, script).await?;
        let line = connection.next_line().await?;
        let ids = line.split(' ').map(str::to_string).collect::<Vec<_>>();
        assert_eq!(ids.len(), 2);
        for id in &ids {
            assert!(process_exists(id).await?);
        }
        process_ids.push(ids);
        connections.push(connection);
    }

    drop(connections.remove(0));
    with_timeout("ending the processes", async {
        while process_exists(&process_ids[0][0]).await?
            || process_exists(&process_ids[0][1]).await?
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    })
    .await?;
    for id in &process_ids[1] {
        assert!(process_exists(id).await?);
    }

    server.stop().await?;
    for id in &process_ids[1] {
        assert!(!process_exists(id).await?);
    }
    Ok(())
}

#[tokio::test]
async fn test_agent_turn_over_process_endpoint() -> Result<()> {
    let server = TestServer::start(&[]).await?;
    let workspace = server.workspace_path()?;
    let mut agent = ProcessConnection::spawn(
        &server,
        ProcessCommand {
            program: env!("CARGO_BIN_EXE_mock_acp_agent").into(),
            ..ProcessCommand::default()
        },
    )
    .await?
    .map_err(|message| anyhow::anyhow!(message))?;

    let initialized = agent
        .request(
            0,
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        )
        .await?;
    assert_eq!(initialized["result"]["protocolVersion"], 1);
    let session = agent
        .request(
            1,
            "session/new",
            json!({ "cwd": workspace, "mcpServers": [] }),
        )
        .await?;
    let session_id = session["result"]["sessionId"].clone();

    for (prompt_id, option, expected_status) in [(2, "allow", "completed"), (3, "reject", "failed")]
    {
        agent
            .send_json(json!({
                "jsonrpc": "2.0",
                "id": prompt_id,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [
                        { "type": "text", "text": "한 줄 추가해 줘" },
                        {
                            "type": "resource_link",
                            "name": "main.rs",
                            "uri": format!("file://{workspace}/source/main.rs"),
                        },
                    ],
                },
            }))
            .await?;
        let mut text = String::new();
        let mut status = String::new();
        let mut written = None;
        let result = loop {
            let message = agent.next_json().await?;
            let params = &message["params"];
            let result = match message["method"].as_str() {
                Some("session/update") => {
                    let update = &params["update"];
                    if let Some(chunk) = update["content"]["text"].as_str() {
                        text.push_str(chunk);
                    }
                    if let Some(new_status) = update["status"].as_str() {
                        status = new_status.to_string();
                    }
                    continue;
                }
                Some("session/request_permission") => {
                    json!({ "outcome": { "outcome": "selected", "optionId": option } })
                }
                Some("fs/read_text_file") => json!({ "content": "fn main() {}\n" }),
                Some("fs/write_text_file") => {
                    written = Some(params.clone());
                    json!({})
                }
                Some(method) => bail!("unexpected request {method}"),
                None => break message,
            };
            agent
                .send_json(json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }))
                .await?;
        };
        assert_eq!(result["id"], prompt_id);
        assert_eq!(result["result"]["stopReason"], "end_turn");
        assert!(
            text.starts_with("## 안녕하세요\n\n**모의 에이전트**"),
            "{text}"
        );
        assert_eq!(status, expected_status);
        match written {
            Some(written) => {
                assert_eq!(option, "allow");
                assert_eq!(written["path"], format!("{workspace}/source/main.rs"));
                assert_eq!(
                    written["content"],
                    "fn main() {}\n모의 에이전트가 추가한 줄\n"
                );
            }
            None => assert_eq!(option, "reject"),
        }
    }

    agent
        .send_message(&ProcessClientMessage::CloseInput)
        .await?;
    assert_eq!(agent.finish().await?.1, Some(0));
    assert_eq!(agent.error_output, ["mock agent started"]);
    server.stop().await
}

#[tokio::test]
async fn test_requests_need_token_and_same_origin() -> Result<()> {
    let server = TestServer::start(&["--auth-token", TOKEN]).await?;

    assert_eq!(server.get("/health", "").await?.0, 200);
    assert_eq!(server.get("/api/config", "").await?.0, 401);
    assert_eq!(server.get("/api/fs/list", "").await?.0, 401);
    for path in ["/ws", "/ws/rpc", "/ws/pty", "/ws/process"] {
        assert_eq!(server.websocket_status(path, &[]).await?, 401);
    }
    for path in ["/?token=wrong", "/api/auth?token=wrong", "/api/auth"] {
        let (status, headers, _) = server.get(path, "").await?;
        assert_eq!(status, 401, "{path}");
        assert!(!headers.contains("set-cookie"), "{headers}");
    }

    let (status, headers, _) = server.get(&format!("/?token={TOKEN}"), "").await?;
    assert_eq!(status, 303);
    assert!(headers.contains("location: /\r\n"), "{headers}");
    let (_, headers, _) = server
        .get(&format!("/?folder=%2Ftmp&token={TOKEN}"), "")
        .await?;
    assert!(
        headers.contains("location: /?folder=%2ftmp\r\n"),
        "{headers}"
    );
    let (status, headers, _) = server
        .get(
            &format!("/api/auth?token={TOKEN}"),
            "X-Forwarded-Proto: https\r\n",
        )
        .await?;
    assert_eq!(status, 204);
    let cookie = headers
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "))
        .context("no cookie was set")?;
    assert!(
        cookie.contains("httponly; samesite=strict; secure"),
        "{cookie}"
    );
    let (cookie, _) = cookie.split_once(';').context("no cookie attributes")?;

    let (status, _, body) = server
        .get("/api/config", &format!("Cookie: {cookie}\r\n"))
        .await?;
    assert_eq!(status, 200);
    let mut configuration = serde_json::from_str::<serde_json::Value>(&body)?;
    // Which agents are installed depends on the computer.
    let detected_agents = configuration["detected_agents"].take();
    assert!(detected_agents.is_array(), "{body}");
    assert_eq!(
        configuration,
        serde_json::json!({
            "detected_agents": null,
            "workspace_path": server.workspace_path()?,
            "home_dir": server.home.path().canonicalize()?,
            "root_dir": null,
            "rpc_available": true,
            "auth_required": true,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        })
    );

    let (status, _, _) = server
        .get("/api/fs/list", &format!("Cookie: {cookie}\r\n"))
        .await?;
    assert_eq!(status, 200);

    let origin = format!("http://{}", server.host);
    for path in ["/ws", "/ws/rpc", "/ws/pty", "/ws/process"] {
        let status = server
            .websocket_status(path, &[("cookie", cookie), ("origin", &origin)])
            .await?;
        assert_eq!(status, 101, "{path}");
        let status = server
            .websocket_status(
                path,
                &[("cookie", cookie), ("origin", "https://evil.example")],
            )
            .await?;
        assert_eq!(status, 403, "{path}");
    }
    server.stop().await
}

#[tokio::test]
async fn test_echo_endpoint_works_without_token() -> Result<()> {
    let server = TestServer::start(&[]).await?;
    assert_eq!(server.get("/api/config", "").await?.0, 200);
    let (_, headers, _) = server.get("/", "").await?;
    assert!(headers.contains("cache-control: no-cache"), "{headers}");
    let rebound_host = [("host", "evil.example"), ("origin", "http://evil.example")];
    for path in ["/ws/rpc", "/ws/pty", "/ws/process"] {
        assert_eq!(server.websocket_status(path, &rebound_host).await?, 403);
    }

    for path in ["/api/config", "/api/fs/list"] {
        let (status, _, _) = server.get_from_host(path, "evil.example", "").await?;
        assert_eq!(status, 403, "{path}");
    }

    let (mut socket, _) = connect_async(format!("ws://{}/ws", server.host)).await?;
    socket.send(Message::Text("한글".into())).await?;
    let reply = with_timeout("waiting for the echo", async {
        Ok(socket.next().await.context("the socket closed")??)
    })
    .await?;
    assert_eq!(reply, Message::Text("echo: 한글".into()));
    server.stop().await
}

#[tokio::test]
async fn test_files_are_not_exposed_to_network_without_token() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let workspace_path = workspace.path().to_string_lossy().into_owned();
    for extra_arguments in [&[][..], &["--workspace", &workspace_path]] {
        let output = with_timeout("refusing to start", async {
            Ok(Command::new(env!("CARGO_BIN_EXE_zed_web_server"))
                .args(["--bind", "0.0.0.0", "--port", "0"])
                .args(extra_arguments)
                .kill_on_drop(true)
                .output()
                .await?)
        })
        .await?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("--auth-token is required"));
    }
    Ok(())
}

#[tokio::test]
async fn test_client_files_are_negotiated_and_cached() -> Result<()> {
    let client = tempfile::tempdir()?;
    let script = "zed_web-0123456789abcdef.js";
    std::fs::write(client.path().join("index.html"), "the client")?;
    std::fs::write(client.path().join(script), "plain")?;
    std::fs::write(client.path().join(format!("{script}.br")), "as brotli")?;
    std::fs::write(client.path().join(format!("{script}.gz")), "as gzip")?;
    let directory = client.path().to_str().context("not UTF-8")?;
    let server = TestServer::start(&["--dist-dir", directory, "--auth-token", TOKEN]).await?;

    let (status, headers, body) = server.get("/", "Accept-Encoding: br\r\n").await?;
    assert_eq!((status, body.as_str()), (200, "the client"));
    assert!(headers.contains("cache-control: no-cache\r\n"), "{headers}");
    assert!(headers.contains("content-type: text/html"), "{headers}");
    assert!(
        headers.contains("cross-origin-embedder-policy: require-corp"),
        "{headers}"
    );
    for (accepted, body, encoding) in [
        ("gzip, br", "as brotli", Some("br")),
        ("gzip", "as gzip", Some("gzip")),
        ("identity", "plain", None),
    ] {
        let reply = server
            .get(
                &format!("/{script}"),
                &format!("Accept-Encoding: {accepted}\r\n"),
            )
            .await?;
        assert_eq!((reply.0, reply.2.as_str()), (200, body));
        let headers = reply.1;
        assert!(headers.contains("immutable"), "{headers}");
        assert!(headers.contains("vary: accept-encoding"), "{headers}");
        assert!(
            headers.contains("content-type: application/javascript"),
            "{headers}"
        );
        match encoding {
            Some(encoding) => assert!(
                headers.contains(&format!("content-encoding: {encoding}\r\n")),
                "{headers}"
            ),
            None => assert!(!headers.contains("content-encoding"), "{headers}"),
        }
    }

    for path in ["/does-not-exist.wasm", "/some/route", "/api/unknown"] {
        let (status, headers, _) = server.get(path, "").await?;
        assert_eq!(status, 404, "{path}");
        assert!(!headers.contains("immutable"), "{headers}");
    }
    // The session cookie must not end up in a cache.
    let (_, headers, _) = server.get(&format!("/?token={TOKEN}"), "").await?;
    assert!(headers.contains("cache-control: no-store"), "{headers}");
    server.stop().await
}

#[cfg(feature = "embed-web")]
#[tokio::test]
async fn test_client_is_embedded_by_default() -> Result<()> {
    let is_built = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../web/dist/index.html")
        .is_file();
    let server = TestServer::start(&[]).await?;
    let (status, headers, body) = server.get("/", "").await?;
    if is_built {
        assert_eq!(status, 200);
        assert!(headers.contains("content-type: text/html"), "{headers}");
        assert!(body.contains("zed-on-web"), "{body}");
    } else {
        assert_eq!(status, 404);
    }
    server.stop().await
}
