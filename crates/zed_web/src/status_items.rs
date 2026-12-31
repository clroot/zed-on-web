use gpui::{
    Action as _, ClickEvent, Context, Empty, Entity, Subscription, TaskExt as _, WeakEntity,
    Window, prelude::*,
};
use project::{Project, trusted_worktrees::TrustedWorktrees};
use remote::ConnectionState;
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{HideStatusItem, ItemHandle, StatusItemView, ToggleWorktreeSecurity, Workspace};

use crate::{project_picker::OpenProject, projects, web_workspace};

/// Shows the connection to the server, and reconnects.
pub struct ConnectionStatus {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    is_reopening: bool,
    _subscription: Option<Subscription>,
}

impl ConnectionStatus {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let remote_client = project.read(cx).remote_client();
        Self {
            workspace: workspace.weak_handle(),
            project,
            is_reopening: false,
            _subscription: remote_client
                .map(|remote_client| cx.observe(&remote_client, |_, _, cx| cx.notify())),
        }
    }

    /// Describes what is wrong with the connection.
    fn problem(&self, cx: &App) -> Option<&'static str> {
        if self.is_reopening {
            return Some("Opening the project again…");
        }
        match self.project.read(cx).remote_connection_state(cx)? {
            ConnectionState::Connecting | ConnectionState::Connected => None,
            ConnectionState::HeartbeatMissed => Some("The server is not responding"),
            ConnectionState::Reconnecting => Some("The connection was lost. Reconnecting…"),
            ConnectionState::Disconnected => {
                Some("The session ended. Reconnecting keeps unsaved changes")
            }
        }
    }

    fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.project.read(cx).remote_connection_state(cx) {
            Some(ConnectionState::Disconnected) => self.reopen(window, cx),
            Some(ConnectionState::Connected | ConnectionState::HeartbeatMissed) => {
                if let Some(remote_client) = self.project.read(cx).remote_client() {
                    let reconnection = remote_client
                        .update(cx, |remote_client, cx| remote_client.force_disconnect(cx));
                    reconnection.detach_and_log_err(cx);
                }
            }
            Some(ConnectionState::Connecting | ConnectionState::Reconnecting) => {
                remote::retry_web_connections()
            }
            None => {}
        }
    }

    /// The remote server no longer has this project's state, so it has to be opened again.
    fn reopen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.is_reopening, true) {
            return;
        }
        cx.notify();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let Err(error) = web_workspace::reopen(&workspace, cx).await else {
                return;
            };
            log::error!("could not reopen the workspace: {error:#}");
            this.update(cx, |this, cx| {
                this.is_reopening = false;
                cx.notify();
            })
            .log_err();
            workspace
                .update(cx, |workspace, cx| {
                    workspace.show_error(format!("Could not reconnect: {error:#}"), cx)
                })
                .log_err();
        })
        .detach();
    }
}

impl Render for ConnectionStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (label, color, tooltip) = if self.is_reopening {
            ("Reopening…", Color::Warning, "Opening the project again")
        } else {
            match self.project.read(cx).remote_connection_state(cx) {
                Some(ConnectionState::Connecting) => {
                    ("Connecting…", Color::Warning, "Connecting to the server")
                }
                Some(ConnectionState::Connected) => {
                    ("Connected", Color::Success, "Click to reconnect")
                }
                Some(ConnectionState::HeartbeatMissed) => (
                    "Not Responding",
                    Color::Warning,
                    "The server is not responding. Click to reconnect",
                ),
                Some(ConnectionState::Reconnecting) => {
                    ("Reconnecting…", Color::Warning, "The connection was lost")
                }
                Some(ConnectionState::Disconnected) => (
                    "Disconnected: Click to Reconnect",
                    Color::Error,
                    "The session ended. It may have been opened elsewhere. Reconnecting keeps \
                     unsaved changes",
                ),
                None => return Empty.into_any_element(),
            }
        };
        Button::new("connection-status", label)
            .label_size(LabelSize::Small)
            .color(color)
            .tooltip(Tooltip::text(tooltip))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.reconnect(window, cx)))
            .into_any_element()
    }
}

/// Tells that the connection to the server is gone, which the status bar alone doesn't make obvious.
pub struct ConnectionBanner {
    connection_status: Entity<ConnectionStatus>,
    _subscription: Subscription,
}

impl ConnectionBanner {
    pub fn new(connection_status: Entity<ConnectionStatus>, cx: &mut Context<Self>) -> Self {
        Self {
            _subscription: cx.observe(&connection_status, |_, _, cx| cx.notify()),
            connection_status,
        }
    }
}

impl Render for ConnectionBanner {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connection_status = self.connection_status.read(cx);
        let Some(problem) = connection_status.problem(cx) else {
            return Empty.into_any_element();
        };
        let is_reopening = connection_status.is_reopening;
        h_flex()
            .id("connection-banner")
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .justify_center()
            .bg(cx.theme().status().warning_background)
            .border_b_1()
            .border_color(cx.theme().status().warning_border)
            .child(
                Icon::new(IconName::Warning)
                    .size(IconSize::Small)
                    .color(Color::Warning),
            )
            .child(Label::new(problem).size(LabelSize::Small))
            .child(
                Button::new("reconnect", "Reconnect")
                    .style(ButtonStyle::Filled)
                    .size(ButtonSize::Medium)
                    .disabled(is_reopening)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.connection_status.update(cx, |connection_status, cx| {
                            connection_status.reconnect(window, cx)
                        })
                    })),
            )
            .into_any_element()
    }
}

/// Shows which project is open, and leads to the others. The desktop app has this in its title bar.
pub struct ProjectStatus;

impl Render for ProjectStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let path = projects::current_project(cx);
        let label = path.map_or("Open Project", projects::project_name);
        let tooltip = path.map_or("Choose a folder on the server", |path| path);
        Button::new("project-status", label.to_string())
            .label_size(LabelSize::Small)
            .start_icon(
                Icon::new(IconName::Folder)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .tooltip(Tooltip::for_action_title(tooltip.to_string(), &OpenProject))
            .on_click(|_, window, cx| window.dispatch_action(OpenProject.boxed_clone(), cx))
    }
}

/// Shows the branch of the active repository. The desktop app has this in its title bar.
pub struct BranchStatus {
    project: Entity<Project>,
    _subscription: Subscription,
}

impl BranchStatus {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let git_store = project.read(cx).git_store().clone();
        Self {
            project,
            _subscription: cx.subscribe(&git_store, |_, _, _, cx| cx.notify()),
        }
    }
}

impl Render for BranchStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(repository) = self.project.read(cx).active_repository(cx) else {
            return Empty.into_any_element();
        };
        let repository = repository.read(cx);
        let label = match (&repository.branch, &repository.head_commit) {
            (Some(branch), _) => branch.name().to_string(),
            (None, Some(commit)) => commit.sha.chars().take(7).collect(),
            (None, None) => return Empty.into_any_element(),
        };
        Button::new("branch-status", label)
            .label_size(LabelSize::Small)
            .start_icon(
                Icon::new(IconName::GitBranch)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .tooltip(Tooltip::text("Switch Branch"))
            .on_click(|_, window, cx| {
                window.dispatch_action(zed_actions::git::Branch.boxed_clone(), cx)
            })
            .into_any_element()
    }
}

/// Leads to trusting the project. The desktop app has this in its title bar.
pub struct RestrictedModeStatus {
    project: Entity<Project>,
    _subscriptions: Vec<Subscription>,
}

impl RestrictedModeStatus {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let mut subscriptions = vec![cx.observe(&project, |_, _, cx| cx.notify())];
        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            subscriptions.push(cx.subscribe(&trusted_worktrees, |_, _, _, cx| cx.notify()));
        }
        Self {
            project,
            _subscriptions: subscriptions,
        }
    }
}

impl Render for RestrictedModeStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let worktree_store = self.project.read(cx).worktree_store();
        if !TrustedWorktrees::has_restricted_worktrees(&worktree_store, cx) {
            return Empty.into_any_element();
        }
        Button::new("restricted-mode-status", "Restricted Mode")
            .label_size(LabelSize::Small)
            .color(Color::Warning)
            .tooltip(Tooltip::text(
                "Language servers and project settings are off until you trust this project",
            ))
            .on_click(|_, window, cx| {
                window.dispatch_action(ToggleWorktreeSecurity.boxed_clone(), cx)
            })
            .into_any_element()
    }
}

macro_rules! impl_status_item {
    ($($name:ident),*) => {$(
        impl StatusItemView for $name {
            fn set_active_pane_item(
                &mut self,
                _: Option<&dyn ItemHandle>,
                _: &mut Window,
                _: &mut Context<Self>,
            ) {
            }

            fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
                None
            }
        }
    )*};
}

impl_status_item!(
    ConnectionStatus,
    ProjectStatus,
    BranchStatus,
    RestrictedModeStatus
);
