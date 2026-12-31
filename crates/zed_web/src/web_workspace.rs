use std::{any::TypeId, sync::Arc, time::Duration};

use acp_tools::AcpToolsToolbarItemView;
use agent_ui::{Agent, AgentDiffToolbar, AgentPanel};
use anyhow::{Context as _, Result};
use breadcrumbs::Breadcrumbs;
use command_palette_hooks::CommandPaletteFilter;
use git_ui::{
    GitBlameStatus, MergeConflictIndicator,
    branch_diff::BranchDiffToolbar,
    commit_view::CommitViewToolbar,
    git_panel::GitPanel,
    project_diff::ProjectDiffToolbar,
    solo_diff_view::{SoloDiffGitToolbar, SoloDiffStyleToolbar},
    staged_diff::StagedDiffToolbar,
    unstaged_diff::UnstagedDiffToolbar,
};
use git_ui_core::file_diff_view::FileDiffStyleToolbar;
use gpui::{
    App, AsyncWindowContext, Context, Entity, Focusable as _, Task, WeakEntity, Window, actions,
    prelude::*,
};
use project::{AgentServersUpdated, Project};
use project_panel::ProjectPanel;
use search::{BufferSearchBar, project_search::ProjectSearchBar};
use terminal_view::terminal_panel::TerminalPanel;
use util::ResultExt as _;
use workspace::{
    AppState, CloseWindow, MultiWorkspace, NewWindow, Open, Pane, PaneSearchBarCallbacks, Panel,
    Reload, Workspace,
};

use crate::{
    browser,
    configuration::Configuration,
    open_files::OpenFiles,
    project_picker::{OpenProject, ProjectPicker},
    projects, remote_project,
    status_items::{
        BranchStatus, ConnectionBanner, ConnectionStatus, ProjectStatus, RestrictedModeStatus,
    },
    terminal_keybar::{TerminalKeybar, TerminalKeybarButton},
    validation_view::ValidationView,
};

const DETACH_TIMEOUT: Duration = Duration::from_secs(1);

actions!(
    zed_web,
    [
        /// Opens a view for testing text input, shortcuts and the connection in this browser.
        OpenBrowserDiagnostics
    ]
);

/// Fills every new workspace like the desktop app's `initialize_workspace`, as far as browsers
/// support it.
pub fn init(cx: &mut App) {
    CommandPaletteFilter::update_global(cx, |filter, _| {
        filter.hide_action_types(&[
            TypeId::of::<CloseWindow>(),
            TypeId::of::<workspace::OpenFiles>(),
            TypeId::of::<Reload>(),
        ]);
    });
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        let pane = workspace.active_pane().clone();
        initialize_pane(workspace, &pane, window, cx);
        cx.subscribe_in(&cx.entity(), window, |workspace, _, event, window, cx| {
            if let workspace::Event::PaneAdded(pane) = event {
                initialize_pane(workspace, pane, window, cx);
            }
        })
        .detach();

        initialize_status_bar(workspace, window, cx);
        let panels_task = initialize_panels(window, cx);
        workspace.set_panels_task(panels_task);
        // The default handlers of these need further windows and the system's file dialogs.
        workspace
            .register_action(|workspace, _: &NewWindow, _, cx| {
                if let Err(error) = browser::open_tab("/") {
                    workspace.show_error(format!("{error:#}"), cx);
                }
            })
            .register_action(|workspace, _: &Open, window, cx| {
                ProjectPicker::toggle(workspace, window, cx)
            })
            .register_action(|workspace, _: &OpenProject, window, cx| {
                ProjectPicker::toggle(workspace, window, cx)
            })
            .register_action(|workspace, _: &workspace::OpenFiles, _, cx| {
                workspace.show_error("Browsers can only open folders of the server", cx)
            })
            // The registry changes the settings in the browser, but the agents run on the server.
            .register_action(|workspace, _: &zed_actions::AcpRegistry, _, cx| {
                explain_agent_configuration(workspace, cx)
            })
            .register_action(AgentPanel::toggle_focus)
            .register_action(AgentPanel::focus)
            .register_action(AgentPanel::toggle);
        workspace.register_action(|workspace, _: &OpenBrowserDiagnostics, window, cx| {
            let existing = workspace.items_of_type::<ValidationView>(cx).next();
            match existing {
                Some(view) => {
                    workspace.activate_item(&view, true, true, window, cx);
                }
                None => {
                    let view = cx.new(|cx| ValidationView::new(false, window, cx));
                    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
                }
            }
        });
    })
    .detach();
}

fn explain_agent_configuration(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    workspace.show_error(
        "Agents run on the server. Add them to `agent_servers` in the settings file of Zed there, \
         or install their ACP adapter on its PATH and reload this page",
        cx,
    );
}

fn initialize_status_bar(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let search_button = cx.new(|_| search::search_status_button::SearchButton::new());
    let diagnostic_summary =
        cx.new(|cx| diagnostics::items::DiagnosticIndicator::new(workspace, cx));
    let active_file_name = cx.new(|_| workspace::active_file_name::ActiveFileName::new());
    let project_status = cx.new(|_| ProjectStatus);
    let branch_status = cx.new(|cx| BranchStatus::new(workspace, cx));
    let git_blame_status = cx.new(|_| GitBlameStatus::default());
    let merge_conflict_indicator = cx.new(|cx| MergeConflictIndicator::new(workspace, cx));
    let restricted_mode_status = cx.new(|cx| RestrictedModeStatus::new(workspace, cx));
    let connection_status = cx.new(|cx| ConnectionStatus::new(workspace, cx));
    let connection_banner = cx.new(|cx| ConnectionBanner::new(connection_status.clone(), cx));
    workspace.set_titlebar_item(connection_banner.into(), window, cx);
    let active_buffer_language =
        cx.new(|_| language_selector::ActiveBufferLanguage::new(workspace));
    let cursor_position = cx.new(|_| go_to_line::cursor_position::CursorPosition::new(workspace));
    let terminal_keybar_button = cx.new(TerminalKeybarButton::new);
    let vim_mode_indicator = cx.new(|cx| vim::ModeIndicator::new(window, cx));
    workspace.status_bar().update(cx, |status_bar, cx| {
        status_bar.add_left_item(search_button, window, cx);
        status_bar.add_left_item(diagnostic_summary, window, cx);
        status_bar.add_left_item(project_status, window, cx);
        status_bar.add_left_item(branch_status, window, cx);
        status_bar.add_left_item(active_file_name, window, cx);
        status_bar.add_left_item(git_blame_status, window, cx);
        status_bar.add_left_item(merge_conflict_indicator, window, cx);
        status_bar.add_right_item(connection_status, window, cx);
        status_bar.add_right_item(restricted_mode_status, window, cx);
        status_bar.add_right_item(active_buffer_language, window, cx);
        status_bar.add_right_item(cursor_position, window, cx);
        status_bar.add_right_item(terminal_keybar_button, window, cx);
        status_bar.add_right_item(vim_mode_indicator, window, cx);
    });
}

fn initialize_pane(
    workspace: &Workspace,
    pane: &Entity<Pane>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let languages = workspace.project().read(cx).languages().clone();
    let toolbar = pane.read(cx).toolbar().clone();
    toolbar.update(cx, |toolbar, cx| {
        let solo_diff_style_toolbar = cx.new(SoloDiffStyleToolbar::new);
        toolbar.add_item(solo_diff_style_toolbar, window, cx);
        let file_diff_style_toolbar = cx.new(FileDiffStyleToolbar::new);
        toolbar.add_item(file_diff_style_toolbar, window, cx);
        let breadcrumbs = cx.new(|_| Breadcrumbs::new());
        toolbar.add_item(breadcrumbs, window, cx);
        let buffer_search_bar = cx.new(|cx| BufferSearchBar::new(Some(languages), window, cx));
        toolbar.add_item(buffer_search_bar, window, cx);
        let diagnostic_editor_controls = cx.new(|_| diagnostics::ToolbarControls::new());
        toolbar.add_item(diagnostic_editor_controls, window, cx);
        let project_search_bar = cx.new(|_| ProjectSearchBar::new());
        toolbar.add_item(project_search_bar, window, cx);
        let project_diff_toolbar = cx.new(|cx| ProjectDiffToolbar::new(workspace, cx));
        toolbar.add_item(project_diff_toolbar, window, cx);
        let staged_diff_toolbar = cx.new(|cx| StagedDiffToolbar::new(workspace, cx));
        toolbar.add_item(staged_diff_toolbar, window, cx);
        let unstaged_diff_toolbar = cx.new(|cx| UnstagedDiffToolbar::new(workspace, cx));
        toolbar.add_item(unstaged_diff_toolbar, window, cx);
        let branch_diff_toolbar = cx.new(BranchDiffToolbar::new);
        toolbar.add_item(branch_diff_toolbar, window, cx);
        let solo_diff_git_toolbar = cx.new(SoloDiffGitToolbar::new);
        toolbar.add_item(solo_diff_git_toolbar, window, cx);
        let commit_view_toolbar = cx.new(|_| CommitViewToolbar::new());
        toolbar.add_item(commit_view_toolbar, window, cx);
        let agent_diff_toolbar = cx.new(AgentDiffToolbar::new);
        toolbar.add_item(agent_diff_toolbar, window, cx);
        let acp_tools_toolbar = cx.new(|_| AcpToolsToolbarItemView::new());
        toolbar.add_item(acp_tools_toolbar, window, cx);
        let terminal_keybar = cx.new(TerminalKeybar::new);
        toolbar.add_item(terminal_keybar, window, cx);
    });
}

/// Adds what the toolbars of the terminal panel show, which it creates itself.
pub fn register_terminal_toolbar_items(cx: &mut App) {
    cx.set_global(PaneSearchBarCallbacks {
        setup_search_bar: |languages, toolbar, window, cx| {
            toolbar.update(cx, |toolbar, cx| {
                let search_bar = cx.new(|cx| BufferSearchBar::new(languages, window, cx));
                toolbar.add_item(search_bar, window, cx);
                let terminal_keybar = cx.new(TerminalKeybar::new);
                toolbar.add_item(terminal_keybar, window, cx);
            });
        },
        wrap_div_with_search_actions: search::buffer_search::register_pane_search_actions,
    });
}

fn initialize_panels(window: &mut Window, cx: &mut Context<Workspace>) -> Task<Result<()>> {
    cx.spawn_in(window, async move |workspace, cx| {
        let project_panel = ProjectPanel::load(workspace.clone(), cx.clone());
        let git_panel = GitPanel::load(workspace.clone(), cx.clone());
        let terminal_panel = TerminalPanel::load(workspace.clone(), cx.clone());
        let agent_panel = AgentPanel::load(workspace.clone(), cx.clone());
        futures::join!(
            add_panel_when_ready(project_panel, workspace.clone(), cx.clone()),
            add_panel_when_ready(git_panel, workspace.clone(), cx.clone()),
            add_panel_when_ready(terminal_panel, workspace.clone(), cx.clone()),
            add_panel_when_ready(agent_panel, workspace.clone(), cx.clone()),
        );
        workspace.update_in(cx, |workspace, window, cx| {
            open_project_panel_once_loaded(workspace, window, cx);
            if select_external_agent(workspace, window, cx) {
                return;
            }
            let store = workspace.project().read(cx).agent_server_store().clone();
            let mut is_selected = false;
            cx.subscribe_in(
                &store,
                window,
                move |workspace, _, _: &AgentServersUpdated, window, cx| {
                    if !is_selected {
                        is_selected = select_external_agent(workspace, window, cx);
                    }
                },
            )
            .detach();
        })?;
        workspace.update(cx, |workspace, cx| workspace.finish_dock_restoration(cx))?;
        restore_terminals(&workspace, cx)
            .await
            .context("could not restore the terminals")
            .log_err();
        Ok(())
    })
}

/// When it is added, the project panel only opens if the server has already sent the root directory.
fn open_project_panel_once_loaded(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if open_project_panel_if_loaded(workspace, window, cx) {
        return;
    }
    let mut is_done = false;
    let project = workspace.project().clone();
    cx.subscribe_in(&project, window, move |workspace, _, event, window, cx| {
        if !is_done && matches!(event, project::Event::WorktreeUpdatedEntries(..)) {
            is_done = open_project_panel_if_loaded(workspace, window, cx);
        }
    })
    .detach();
}

/// Returns whether the root directory has been loaded.
fn open_project_panel_if_loaded(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> bool {
    let is_loaded = workspace
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .any(|worktree| worktree.read(cx).root_entry().is_some());
    // The user may have opened another panel in the meantime.
    if is_loaded
        && !workspace.left_dock().read(cx).is_open()
        && let Some(project_panel) = workspace.panel::<ProjectPanel>(cx)
        && project_panel.read(cx).starts_open(window, cx)
    {
        workspace.open_panel::<ProjectPanel>(window, cx);
    }
    is_loaded
}

/// Starts new threads with an agent from the server, because Zed's own agent has no language models
/// in browsers. Returns whether there is one.
fn select_external_agent(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> bool {
    let Some(agent_panel) = workspace.panel::<AgentPanel>(cx) else {
        return false;
    };
    // The user's choice is kept when the workspace is opened again.
    if agent_panel.read(cx).selected_agent(cx) != Agent::NativeAgent {
        return true;
    }
    let store = workspace.project().read(cx).agent_server_store().clone();
    let Some(id) = store.read(cx).external_agents().min().cloned() else {
        return false;
    };
    agent_panel.update(cx, |agent_panel, cx| {
        agent_panel.select_agent(Agent::Custom { id }, window, cx)
    });
    true
}

/// Shows the project's terminals that were left running when the page was closed or lost its session.
async fn restore_terminals(
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let Some(project_path) =
        cx.update(|_, cx| projects::current_project(cx).map(str::to_string))?
    else {
        return Ok(());
    };
    let list_ptys = async || {
        let mut ptys = web_transport::list_ptys().await?;
        ptys.retain(|pty| projects::is_inside(&pty.cwd, &project_path));
        anyhow::Ok(ptys)
    };
    let mut ptys = list_ptys().await?;
    if ptys.iter().any(|pty| pty.is_attached) {
        // Either another tab shows them, or the server has yet to notice that this one was reloaded.
        web_transport::wait(DETACH_TIMEOUT).await;
        ptys = list_ptys().await?;
    }
    ptys.retain(|pty| !pty.is_attached);
    if ptys.is_empty() {
        return Ok(());
    }
    let terminal_panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<TerminalPanel>(cx))?
        .context("there is no terminal panel")?;
    for pty in ptys {
        let attaching = terminal_panel.update_in(cx, |terminal_panel, window, cx| {
            terminal_panel.attach_terminal(pty.pty_id, window, cx)
        })?;
        attaching.await.log_err();
    }
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_panel::<TerminalPanel>(window, cx)
    })
}

/// Keeps the terminals running for the workspace that replaces this one.
fn detach_terminals(workspace: &Workspace, cx: &mut App) {
    let terminals = workspace.project().read(cx).terminals().collect::<Vec<_>>();
    for terminal in terminals {
        terminal.update(cx, |terminal, _| terminal.detach_pty());
    }
}

async fn add_panel_when_ready(
    panel: impl Future<Output = Result<Entity<impl Panel>>>,
    workspace: WeakEntity<Workspace>,
    mut cx: AsyncWindowContext,
) {
    let result = async {
        let panel = panel.await.context("failed to load panel")?;
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel, window, cx)
        })
    }
    .await;
    result.log_err();
}

pub fn build(
    project: Entity<Project>,
    app_state: Arc<AppState>,
    window: &mut Window,
    cx: &mut Context<MultiWorkspace>,
) -> MultiWorkspace {
    // Without an ID, the workspace doesn't try to save its layout, which browsers have no
    // database for.
    let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
    let focus_handle = workspace.focus_handle(cx);
    window.focus(&focus_handle, cx);
    MultiWorkspace::new(workspace, window, cx)
}

/// Opens the project in a new session, and replaces the workspace once that succeeds.
pub async fn reopen(workspace: &WeakEntity<Workspace>, cx: &mut AsyncWindowContext) -> Result<()> {
    let app_state = workspace.read_with(cx, |workspace, _| workspace.app_state().clone())?;
    let configuration = Configuration::fetch().await?;
    let path = cx.update(|_, cx| projects::current_project(cx).map(str::to_string))?;
    let project = remote_project::open(&configuration, path.as_deref(), &app_state, cx).await?;
    // Captured as late as possible, because the editors stay usable in the meantime.
    let open_files = workspace.read_with(cx, OpenFiles::capture)?;
    workspace.update(cx, |workspace, cx| detach_terminals(workspace, cx))?;
    let workspace = cx.update(|window, cx| {
        let multi_workspace =
            window.replace_root(cx, |window, cx| build(project, app_state, window, cx));
        multi_workspace.read(cx).workspace().clone()
    })?;
    // The status item that called this is gone, so nothing else would report a failure.
    if let Err(error) = open_files.restore(&workspace, cx).await {
        log::error!("could not restore the open files: {error:#}");
        workspace.update(cx, |workspace, cx| {
            workspace.show_error(format!("Could not restore the open files: {error:#}"), cx)
        });
    }
    Ok(())
}
