//! Connects to the remote server that `zed_web_server` runs, through a WebSocket.

use crate::{
    RemoteArch, RemoteOs, RemotePlatform,
    proxy::ProxyLaunchError,
    remote_client::{
        CommandTemplate, Interactive, RemoteClientDelegate, RemoteConnection,
        RemoteConnectionOptions,
    },
};
use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use collections::HashMap;
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{
        mpsc::{Sender, UnboundedReceiver, UnboundedSender},
        oneshot,
    },
    future::Shared,
    select_biased,
};
use gpui::{App, AsyncApp, Task};
use parking_lot::Mutex;
use rpc::proto::Envelope;
use std::{path::PathBuf, sync::Arc, time::Duration};
use util::paths::{PathStyle, RemotePathBuf};
use web_transport::{
    CLOSE_CODE_REPLACED, CLOSE_CODE_SESSION_LOST, WebSocketChannel, WebSocketMessage,
};

const MINIMUM_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAXIMUM_RETRY_DELAY: Duration = Duration::from_secs(10);

/// Interrupts the connections that are waiting to be retried.
static RETRY_SENDERS: Mutex<Vec<oneshot::Sender<()>>> = Mutex::new(Vec::new());

/// Makes lost connections try again right away, instead of waiting for a pending attempt or delay.
pub fn retry_web_connections() {
    for sender in RETRY_SENDERS.lock().drain(..) {
        // Fails for connections that were established or dropped in the meantime.
        sender.send(()).ok();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WebConnectionOptions {
    /// The WebSocket endpoint, without a query.
    pub url: String,
    /// Identifies the server-side state that reconnecting resumes. Every project needs its own.
    pub session_id: String,
    /// The server's operating system, as named by [`std::env::consts::OS`].
    pub os: String,
    /// The server's architecture, as named by [`std::env::consts::ARCH`].
    pub arch: String,
}

impl WebConnectionOptions {
    fn platform(&self) -> Result<RemotePlatform> {
        let os = match self.os.as_str() {
            "linux" => RemoteOs::Linux,
            "macos" => RemoteOs::MacOs,
            "windows" => RemoteOs::Windows,
            os => bail!("the server's operating system {os:?} is not supported"),
        };
        let arch = match self.arch.as_str() {
            "x86_64" => RemoteArch::X86_64,
            "aarch64" => RemoteArch::Aarch64,
            arch => bail!("the server's architecture {arch:?} is not supported"),
        };
        Ok(RemotePlatform { os, arch })
    }
}

pub(crate) struct WebRemoteConnection {
    options: WebConnectionOptions,
    platform: RemotePlatform,
    /// Taken by the one proxy that this connection can serve.
    channel: Mutex<Option<WebSocketChannel>>,
    /// Dropping it ends the proxy.
    kill_sender: Mutex<Option<oneshot::Sender<()>>>,
    killed: Shared<oneshot::Receiver<()>>,
}

impl WebRemoteConnection {
    /// When resuming, this keeps trying for as long as the server is unreachable, because
    /// `RemoteClient` gives up after a few attempts and doesn't pause between them.
    pub(crate) async fn new(
        options: WebConnectionOptions,
        is_resuming: bool,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        let platform = options.platform()?;
        let mut url = format!("{}?session={}", options.url, options.session_id);
        if is_resuming {
            url.push_str("&resume=true");
        }

        delegate.set_status(Some("Connecting to the server"), cx);
        let mut retry_delay = MINIMUM_RETRY_DELAY;
        let channel = loop {
            let (retry_sender, mut retry_requested) = oneshot::channel();
            let mut retry_sender = Some(retry_sender);
            // The first connection starts a session, which must not happen twice.
            if is_resuming {
                let mut retry_senders = RETRY_SENDERS.lock();
                retry_senders.retain(|sender| !sender.is_canceled());
                retry_senders.extend(retry_sender.take());
            }
            let result = select_biased! {
                result = WebSocketChannel::connect(url.clone()).fuse() => result,
                _ = retry_requested => {
                    retry_delay = MINIMUM_RETRY_DELAY;
                    continue;
                }
            };
            match result {
                Ok(channel) => break channel,
                Err(error) if is_resuming => {
                    log::info!("retrying in {retry_delay:?}: {error:#}");
                    delegate.set_status(Some(&format!("{error:#}")), cx);
                    select_biased! {
                        _ = retry_requested => retry_delay = MINIMUM_RETRY_DELAY,
                        _ = web_transport::wait(retry_delay).fuse() => {
                            retry_delay = (retry_delay * 2).min(MAXIMUM_RETRY_DELAY);
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        };
        delegate.set_status(None, cx);

        let (kill_sender, killed) = oneshot::channel();
        Ok(Self {
            options,
            platform,
            channel: Mutex::new(Some(channel)),
            kill_sender: Mutex::new(Some(kill_sender)),
            killed: killed.shared(),
        })
    }
}

async fn forward_messages(
    channel: WebSocketChannel,
    killed: Shared<oneshot::Receiver<()>>,
    incoming_tx: UnboundedSender<Envelope>,
    mut outgoing_rx: UnboundedReceiver<Envelope>,
    mut connection_activity_tx: Sender<()>,
) -> Result<i32> {
    let WebSocketChannel {
        mut incoming,
        outgoing,
    } = channel;
    let mut killed = killed.fuse();
    loop {
        select_biased! {
            message = incoming.next() => {
                match message.context("the connection was lost")? {
                    WebSocketMessage::Binary(bytes) => {
                        // Fails when activity is already signaled, which is just as good.
                        connection_activity_tx.try_send(()).ok();
                        incoming_tx.unbounded_send(Envelope::decode_from_slice(&bytes)?)?;
                    }
                    WebSocketMessage::Closed {
                        code: CLOSE_CODE_REPLACED | CLOSE_CODE_SESSION_LOST,
                        reason,
                    } => {
                        log::warn!("the server ended the session: {reason}");
                        return Ok(ProxyLaunchError::ServerNotRunning.to_exit_code());
                    }
                    WebSocketMessage::Closed { code, reason } => {
                        bail!("the connection was closed with code {code}: {reason}")
                    }
                }
            }
            envelope = outgoing_rx.next() => match envelope {
                Some(envelope) => {
                    let mut bytes = Vec::new();
                    envelope.encode_to_buffer(&mut bytes)?;
                    outgoing.unbounded_send(bytes).context("the connection was lost")?;
                }
                None => return Ok(0),
            },
            _ = killed => bail!("the connection was killed"),
        }
    }
}

#[async_trait(?Send)]
impl RemoteConnection for WebRemoteConnection {
    fn start_proxy(
        &self,
        _unique_identifier: String,
        _reconnect: bool,
        incoming_tx: UnboundedSender<Envelope>,
        outgoing_rx: UnboundedReceiver<Envelope>,
        connection_activity_tx: Sender<()>,
        _delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Task<Result<i32>> {
        let Some(channel) = self.channel.lock().take() else {
            return Task::ready(Err(anyhow!("this connection is already in use")));
        };
        let killed = self.killed.clone();
        cx.spawn(async move |_| {
            forward_messages(
                channel,
                killed,
                incoming_tx,
                outgoing_rx,
                connection_activity_tx,
            )
            .await
        })
    }

    fn upload_directory(
        &self,
        _src_path: PathBuf,
        _dest_path: RemotePathBuf,
        _cx: &App,
    ) -> Task<Result<()>> {
        Task::ready(Err(anyhow!("browsers cannot upload directories")))
    }

    async fn kill(&self) -> Result<()> {
        self.kill_sender.lock().take();
        Ok(())
    }

    fn has_been_killed(&self) -> bool {
        self.kill_sender.lock().is_none()
    }

    fn build_command(
        &self,
        _program: Option<String>,
        _args: &[String],
        _env: &HashMap<String, String>,
        _working_dir: Option<String>,
        _port_forward: Option<(u16, String, u16)>,
        _interactive: Interactive,
    ) -> Result<CommandTemplate> {
        Err(anyhow!("browsers cannot start commands"))
    }

    fn build_forward_ports_command(
        &self,
        _forwards: Vec<(u16, String, u16)>,
    ) -> Result<CommandTemplate> {
        Err(anyhow!("browsers cannot forward ports"))
    }

    fn connection_options(&self) -> RemoteConnectionOptions {
        RemoteConnectionOptions::Web(self.options.clone())
    }

    fn path_style(&self) -> PathStyle {
        if self.platform.os.is_windows() {
            PathStyle::Windows
        } else {
            PathStyle::Unix
        }
    }

    fn remote_platform(&self) -> RemotePlatform {
        self.platform
    }

    fn remote_os_version(&self) -> Option<String> {
        None
    }

    fn shell(&self) -> String {
        self.default_system_shell()
    }

    fn default_system_shell(&self) -> String {
        "/bin/sh".to_string()
    }

    fn has_wsl_interop(&self) -> bool {
        false
    }
}
