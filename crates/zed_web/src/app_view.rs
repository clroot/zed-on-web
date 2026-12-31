use gpui::{
    AnyElement, ClickEvent, Context, Entity, Focusable as _, SharedString, Window, div, prelude::*,
    px, rgb,
};
use web_transport::{WebSocketRpcClient, same_origin_url};

use crate::{
    components::{BACKGROUND, BORDER, ERROR, MUTED_TEXT, PANEL_BACKGROUND, TEXT, button},
    configuration::Configuration,
    validation_view::ValidationView,
    workspace_view::WorkspaceView,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Workspace,
    Diagnostics,
}

/// The root of the window, which switches between the workspace and the diagnostics.
pub struct AppView {
    mode: Mode,
    workspace: WorkspaceState,
    /// Created on first use, since it connects to the echo endpoint.
    diagnostics: Option<Entity<ValidationView>>,
}

enum WorkspaceState {
    Loading,
    Unavailable,
    Failed(SharedString),
    Available(Entity<WorkspaceView>),
}

impl AppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            mode: Mode::Workspace,
            workspace: WorkspaceState::Loading,
            diagnostics: None,
        };
        this.load_configuration(window, cx);
        this
    }

    fn load_configuration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace = WorkspaceState::Loading;
        cx.spawn_in(window, async move |this, cx| {
            let configuration = Configuration::fetch().await;
            this.update_in(cx, |this, window, cx| {
                let workspace =
                    configuration.and_then(|configuration| match configuration.workspace_path {
                        Some(path) if configuration.rpc_available => {
                            open_workspace(path, window, cx).map(WorkspaceState::Available)
                        }
                        _ => Ok(WorkspaceState::Unavailable),
                    });
                this.workspace = workspace.unwrap_or_else(|error| {
                    log::error!("failed to open the workspace: {error:#}");
                    WorkspaceState::Failed(format!("{error:#}").into())
                });
                if matches!(this.workspace, WorkspaceState::Unavailable) {
                    this.select_mode(Mode::Diagnostics, window, cx);
                }
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    fn select_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = mode;
        match mode {
            Mode::Workspace => {
                if let WorkspaceState::Available(workspace) = &self.workspace {
                    let focus_handle = workspace.focus_handle(cx);
                    window.focus(&focus_handle, cx);
                }
            }
            Mode::Diagnostics => match &self.diagnostics {
                Some(diagnostics) => {
                    let focus_handle = diagnostics.focus_handle(cx);
                    window.focus(&focus_handle, cx);
                }
                None => {
                    self.diagnostics = Some(cx.new(|cx| ValidationView::new(window, cx)));
                }
            },
        }
        cx.notify();
    }

    fn render_tab(
        &self,
        id: &'static str,
        label: &'static str,
        mode: Mode,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let is_selected = self.mode == mode;
        div()
            .id(id)
            .px_4()
            .py_2()
            .cursor_pointer()
            .border_b_2()
            .border_color(rgb(if is_selected {
                0x74ade8
            } else {
                PANEL_BACKGROUND
            }))
            .text_color(rgb(if is_selected { TEXT } else { MUTED_TEXT }))
            .child(label)
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.select_mode(mode, window, cx)
            }))
    }

    fn render_workspace(&self, cx: &mut Context<Self>) -> AnyElement {
        let (message, color) = match &self.workspace {
            WorkspaceState::Available(workspace) => return workspace.clone().into_any_element(),
            WorkspaceState::Loading => ("Connecting to the server…".into(), MUTED_TEXT),
            WorkspaceState::Unavailable => (
                "Start zed_web_server with --workspace <PATH> to edit files here.".into(),
                MUTED_TEXT,
            ),
            WorkspaceState::Failed(error) => (error.clone(), ERROR),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .p_3()
            .child(div().text_color(rgb(color)).child(message))
            .when(!matches!(self.workspace, WorkspaceState::Loading), |this| {
                this.child(button("retry", "Retry").on_click(cx.listener(
                    |this, _: &ClickEvent, window, cx| {
                        this.load_configuration(window, cx);
                        cx.notify();
                    },
                )))
            })
            .into_any_element()
    }
}

fn open_workspace(
    path: String,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> anyhow::Result<Entity<WorkspaceView>> {
    let (client, connection_states) = WebSocketRpcClient::connect(same_origin_url("/ws/rpc")?);
    let session = client.session().clone();
    let workspace = cx.new(|cx| {
        WorkspaceView::new(
            session,
            connection_states,
            // Owning the client keeps the connection open for as long as the view exists.
            move || client.reconnect(),
            path,
            window,
            cx,
        )
    });
    let focus_handle = workspace.focus_handle(cx);
    window.focus(&focus_handle, cx);
    Ok(workspace)
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Installed as a PWA, the page extends under the iPad's status bar.
        let safe_area = window.insets().safe_area;
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .font_family("IBM Plex Sans")
            .text_size(px(14.))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .bg(rgb(PANEL_BACKGROUND))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .pt(safe_area.top)
                    .pr(safe_area.right)
                    .pl(safe_area.left)
                    .child(self.render_tab("workspace-tab", "Workspace", Mode::Workspace, cx))
                    .child(self.render_tab(
                        "diagnostics-tab",
                        "Diagnostics",
                        Mode::Diagnostics,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(match (self.mode, &self.diagnostics) {
                        (Mode::Diagnostics, Some(diagnostics)) => {
                            diagnostics.clone().into_any_element()
                        }
                        _ => self.render_workspace(cx),
                    }),
            )
    }
}
