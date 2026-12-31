use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use askpass::EncryptedPassword;
use futures::channel::oneshot;
use gpui::{AsyncApp, Entity, Task};
use project::Project;
use release_channel::ReleaseChannel;
use remote::{
    ConnectionIdentifier, RemoteClient, RemoteClientDelegate, RemoteConnectionOptions,
    RemotePlatform, WebConnectionOptions,
};
use semver::Version;
use workspace::AppState;

use crate::{configuration::Configuration, detected_agents};

/// Starts a session on the server, and opens the project at `path`, or an empty one without it.
pub async fn open(
    configuration: &Configuration,
    path: Option<&str>,
    app_state: &AppState,
    cx: &mut AsyncApp,
) -> Result<Entity<Project>> {
    let options = RemoteConnectionOptions::Web(WebConnectionOptions {
        url: web_transport::same_origin_url("/ws/rpc")?,
        session_id: uuid::Uuid::new_v4().to_string(),
        os: configuration.os.clone(),
        arch: configuration.arch.clone(),
    });
    let delegate = Arc::new(ConnectionDelegate);
    let connection = remote::connect(options, delegate.clone(), cx).await?;
    // Dropping the sender would cancel the connection.
    let (_cancellation_sender, cancellation) = oneshot::channel();
    let client = cx
        .update(|cx| {
            RemoteClient::new(
                ConnectionIdentifier::setup(),
                connection,
                cancellation,
                delegate,
                cx,
            )
        })
        .await?
        .context("the connection was cancelled")?;

    let project = cx.update(|cx| {
        Project::remote(
            client,
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            true,
            cx,
        )
    });
    cx.update(|cx| {
        detected_agents::register(&project, configuration.detected_agents.clone(), cx);
    });
    if let Some(path) = path {
        project
            .update(cx, |project, cx| project.create_worktree(path, true, cx))
            .await?;
    }
    Ok(project)
}

/// `zed_web_server` provides the remote server, and has authenticated this page.
struct ConnectionDelegate;

impl RemoteClientDelegate for ConnectionDelegate {
    fn ask_password(
        &self,
        prompt: String,
        _: oneshot::Sender<EncryptedPassword>,
        _: oneshot::Receiver<()>,
        _: &mut AsyncApp,
    ) {
        log::error!("ignoring an unexpected password prompt: {prompt}");
    }

    fn get_download_url(
        &self,
        _: RemotePlatform,
        _: ReleaseChannel,
        _: Option<Version>,
        _: &mut AsyncApp,
    ) -> Task<Result<Option<String>>> {
        Task::ready(Err(anyhow!("browsers cannot install the remote server")))
    }

    fn download_server_binary_locally(
        &self,
        _: RemotePlatform,
        _: ReleaseChannel,
        _: Option<Version>,
        _: &mut AsyncApp,
    ) -> Task<Result<PathBuf>> {
        Task::ready(Err(anyhow!("browsers cannot install the remote server")))
    }

    fn set_status(&self, status: Option<&str>, _: &mut AsyncApp) {
        if let Some(status) = status {
            log::info!("{status}");
        }
    }
}
