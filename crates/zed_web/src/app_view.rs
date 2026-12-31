use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, Entity, Focusable as _, SharedString, Subscription,
    TaskExt as _, Window, div, prelude::*,
};
use theme::SystemAppearance;
use ui::prelude::*;
use workspace::AppState;

use crate::{
    configuration::Configuration,
    remote_project,
    validation_view::ValidationView,
    workspace_view::{OpenFiles, ReopenRequested, WorkspaceView},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Workspace,
    Diagnostics,
}

/// The root of the window, which switches between the workspace and the diagnostics.
pub struct AppView {
    app_state: Arc<AppState>,
    mode: Mode,
    workspace: WorkspaceState,
    /// Created on first use, since it connects to the echo endpoint.
    diagnostics: Option<Entity<ValidationView>>,
    _appearance_subscription: Subscription,
}

enum WorkspaceState {
    Loading,
    Unavailable,
    Failed(SharedString),
    Available {
        view: Entity<WorkspaceView>,
        is_reopening: bool,
        _subscription: Subscription,
    },
}

impl AppView {
    pub fn new(app_state: Arc<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            app_state,
            mode: Mode::Workspace,
            workspace: WorkspaceState::Loading,
            diagnostics: None,
            _appearance_subscription: cx.observe_window_appearance(window, |_, window, cx| {
                *SystemAppearance::global_mut(cx) = SystemAppearance(window.appearance().into());
                theme_settings::reload_theme(cx);
                theme_settings::reload_icon_theme(cx);
            }),
        };
        this.open_workspace(OpenFiles::default(), window, cx);
        this
    }

    /// Opens the server's workspace in a new session. An existing view stays until that succeeds.
    fn open_workspace(
        &mut self,
        open_files: OpenFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.workspace, WorkspaceState::Available { .. }) {
            self.workspace = WorkspaceState::Loading;
        }
        let app_state = self.app_state.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let configuration = Configuration::fetch().await?;
                let Some(path) = configuration
                    .workspace_path
                    .as_ref()
                    .filter(|_| configuration.rpc_available)
                else {
                    return anyhow::Ok(None);
                };
                remote_project::open(&configuration, path, &app_state, cx)
                    .await
                    .map(Some)
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                cx.notify();
                match result {
                    Ok(Some((project, worktree))) => {
                        let view = cx.new(|cx| {
                            WorkspaceView::new(project, worktree, open_files, window, cx)
                        });
                        let subscription = cx.subscribe_in(
                            &view,
                            window,
                            |this, _, _: &ReopenRequested, window, cx| {
                                this.reopen_workspace(window, cx)
                            },
                        );
                        this.workspace = WorkspaceState::Available {
                            view,
                            is_reopening: false,
                            _subscription: subscription,
                        };
                        if this.mode == Mode::Workspace {
                            this.select_mode(Mode::Workspace, window, cx);
                        }
                    }
                    Ok(None) => this.did_fail_to_open_workspace(None, window, cx),
                    Err(error) => {
                        log::error!("failed to open the workspace: {error:#}");
                        this.did_fail_to_open_workspace(Some(format!("{error:#}")), window, cx);
                    }
                }
            })
        })
        .detach_and_log_err(cx);
    }

    fn did_fail_to_open_workspace(
        &mut self,
        error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let WorkspaceState::Available {
            view, is_reopening, ..
        } = &mut self.workspace
        {
            *is_reopening = false;
            let error = error.unwrap_or_else(|| "The server has no workspace anymore".into());
            view.update(cx, |view, cx| view.show_error(error, cx));
            return;
        }
        match error {
            Some(error) => self.workspace = WorkspaceState::Failed(error.into()),
            None => {
                self.workspace = WorkspaceState::Unavailable;
                self.select_mode(Mode::Diagnostics, window, cx);
            }
        }
    }

    fn reopen_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let WorkspaceState::Available {
            view, is_reopening, ..
        } = &mut self.workspace
        else {
            return;
        };
        if std::mem::replace(is_reopening, true) {
            return;
        }
        let open_files = view.read(cx).open_files(cx);
        self.open_workspace(open_files, window, cx);
    }

    fn select_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = mode;
        match mode {
            Mode::Workspace => {
                if let WorkspaceState::Available { view, .. } = &self.workspace {
                    let focus_handle = view.focus_handle(cx);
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
            .border_color(if is_selected {
                cx.theme().colors().text_accent
            } else {
                gpui::transparent_black()
            })
            .child(Label::new(label).color(if is_selected {
                Color::Default
            } else {
                Color::Muted
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.select_mode(mode, window, cx)
            }))
    }

    fn render_workspace(&self, cx: &mut Context<Self>) -> AnyElement {
        let (message, color) = match &self.workspace {
            WorkspaceState::Available { view, .. } => return view.clone().into_any_element(),
            WorkspaceState::Loading => ("Connecting to the server…".into(), Color::Muted),
            WorkspaceState::Unavailable => (
                "Start zed_web_server with --workspace <PATH> to edit files here.".into(),
                Color::Muted,
            ),
            WorkspaceState::Failed(error) => (error.clone(), Color::Error),
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .p_3()
            .child(Label::new(message).color(color))
            .when(!matches!(self.workspace, WorkspaceState::Loading), |this| {
                this.child(Button::new("retry", "Retry").on_click(cx.listener(
                    |this, _: &ClickEvent, window, cx| {
                        this.open_workspace(OpenFiles::default(), window, cx);
                        cx.notify();
                    },
                )))
            })
            .into_any_element()
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Installed as a PWA, the page extends under the iPad's status bar.
        let safe_area = window.insets().safe_area;
        let ui_font = theme_settings::setup_ui_font(window, cx);
        let colors = cx.theme().colors().clone();
        v_flex()
            .size_full()
            .bg(colors.background)
            .text_color(colors.text)
            .text_ui(cx)
            .font(ui_font)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .bg(colors.title_bar_background)
                    .border_b_1()
                    .border_color(colors.border)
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
