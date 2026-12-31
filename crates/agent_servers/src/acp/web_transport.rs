//! Stands in for the native `transport` module in browsers. The agent runs next to the project's
//! files, and `zed_web_server` connects its pipes to a WebSocket.

use super::debug_log::{AcpDebugLog, AcpDebugMessageDirection};
use super::runtime::ProcessStatus;
use ::web_transport::{ProcessClient, ProcessCommand, ProcessExit, ProcessGuard};
use anyhow::{Context as _, Result, ensure};
use futures::{
    FutureExt as _, Sink, StreamExt as _, channel::oneshot, future::BoxFuture, stream::BoxStream,
};
use gpui::{AsyncApp, Entity};
use project::{
    Project,
    agent_server_store::{AgentInstallationLease, AgentServerCommand},
};
use std::{io, pin::Pin};
use terminal::ExitStatus;

pub(super) struct RemoteChild {
    exit: Option<oneshot::Receiver<Result<ProcessExit>>>,
    _guard: ProcessGuard,
}

pub(super) struct OwnedChild(pub RemoteChild);

impl OwnedChild {
    pub(super) fn exit_status(
        &mut self,
        installation_lease: Option<AgentInstallationLease>,
    ) -> ProcessStatus {
        let exit = self.0.exit.take();
        async move {
            let exit = exit
                .context("the agent's exit is already awaited")?
                .await
                .context("the agent was stopped")?;
            drop(installation_lease);
            Ok(ExitStatus::from_code(exit?.code))
        }
        .boxed_local()
    }
}

pub(super) struct StdioProcess {
    pub child: RemoteChild,
    pub incoming: BoxStream<'static, io::Result<String>>,
    pub outgoing: Pin<Box<dyn Sink<String, Error = io::Error> + Send>>,
    pub stderr: BoxFuture<'static, Result<()>>,
    pub debug_log: AcpDebugLog,
}

pub(super) fn spawn_stdio(
    project: &Entity<Project>,
    command: AgentServerCommand,
    cx: &AsyncApp,
) -> Result<StdioProcess> {
    let working_directory = project.read_with(cx, |project, cx| {
        ensure!(
            project.remote_client().is_some(),
            "browsers can only run agents on the server"
        );
        Ok(project
            .default_path_list(cx)
            .ordered_paths()
            .next()
            .map(|path| path.display().to_string()))
    })?;
    // The environment is the server's, which has no place in the console of a browser.
    log::debug!(
        "Starting external agent server: {} {:?}",
        command.path.display(),
        command.args
    );
    let ProcessClient {
        input,
        output,
        mut error_output,
        exit,
        guard,
    } = ProcessClient::spawn(ProcessCommand {
        program: command.path.display().to_string(),
        arguments: command.args,
        environment: command.env.unwrap_or_default().into_iter().collect(),
        cwd: working_directory,
    });

    let debug_log = AcpDebugLog::default();
    let incoming = output
        .map({
            let debug_log = debug_log.clone();
            move |line| {
                let line = String::from_utf8(line).map_err(|error| {
                    log::warn!("ACP transport read error: {error}");
                    io::Error::new(io::ErrorKind::InvalidData, error)
                })?;
                debug_log.record_line(AcpDebugMessageDirection::Incoming, &line);
                Ok(line)
            }
        })
        .boxed();
    let outgoing = Box::pin(futures::sink::unfold(
        (input, debug_log.clone()),
        async move |(input, debug_log), line: String| {
            debug_log.record_line(AcpDebugMessageDirection::Outgoing, &line);
            let mut bytes = line.into_bytes();
            bytes.push(b'\n');
            input
                .unbounded_send(bytes)
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
            Ok::<_, io::Error>((input, debug_log))
        },
    ));
    let stderr = {
        let debug_log = debug_log.clone();
        async move {
            while let Some(line) = error_output.next().await {
                log::warn!("agent stderr: {line}");
                debug_log.record_line(AcpDebugMessageDirection::Stderr, &line);
            }
            Ok(())
        }
        .boxed()
    };

    Ok(StdioProcess {
        child: RemoteChild {
            exit: Some(exit),
            _guard: guard,
        },
        incoming,
        outgoing,
        stderr,
        debug_log,
    })
}
