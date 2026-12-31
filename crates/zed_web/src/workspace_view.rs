use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use editor::{Editor, EditorEvent};
use file_icons::FileIcons;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyBinding,
    SharedString, Subscription, TaskExt as _, Window, div, prelude::*, px, uniform_list,
};
use language::Buffer;
use project::{
    Project, ProjectPath,
    trusted_worktrees::{PathTrust, TrustedWorktrees},
};
use remote::ConnectionState;
use ui::{Banner, ListItem, ListItemSpacing, prelude::*};
use util::rel_path::RelPath;
use workspace::{
    Save,
    item::{Item as _, SaveOptions},
};
use worktree::Worktree;

use crate::file_tree::{FileTree, FileTreeRow, file_name};

/// Shares its name with the desktop app's workspace, which the default keymap refers to.
const KEY_CONTEXT: &str = "Workspace";
const NARROW_LAYOUT_WIDTH: Pixels = px(700.);
const FILE_TREE_WIDTH: Pixels = px(260.);

pub fn bind_keys(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    let save = || Save { save_intent: None };
    cx.bind_keys([
        KeyBinding::new("cmd-s", save(), context),
        KeyBinding::new("ctrl-s", save(), context),
    ]);
}

/// Browses and edits the files of one worktree.
pub struct WorkspaceView {
    focus_handle: FocusHandle,
    project: Entity<Project>,
    worktree: Entity<Worktree>,
    file_tree: FileTree,
    files: HashMap<Arc<RelPath>, OpenFile>,
    active_path: Option<Arc<RelPath>>,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

/// The remote server no longer has this project's state, so it has to be opened again.
pub struct ReopenRequested;

impl EventEmitter<ReopenRequested> for WorkspaceView {}

/// What carries over when the project is opened again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenFiles {
    active_path: Option<Arc<RelPath>>,
    /// The contents of files that have unsaved changes come with their paths.
    files: Vec<(Arc<RelPath>, Option<String>)>,
}

enum OpenFile {
    Loading {
        unsaved_text: Option<String>,
    },
    Failed {
        error: SharedString,
        unsaved_text: Option<String>,
    },
    Open(OpenEditor),
}

struct OpenEditor {
    editor: Entity<Editor>,
    buffer: Entity<Buffer>,
    save_status: SaveStatus,
    _subscription: Subscription,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SaveStatus {
    Idle,
    /// Unsaved changes were carried over, and may be based on an older version of the file.
    Restored,
    Saving,
    Saved,
    Failed(SharedString),
}

impl WorkspaceView {
    pub fn new(
        project: Entity<Project>,
        worktree: Entity<Worktree>,
        open_files: OpenFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![
            cx.subscribe(&worktree, |_, _, _: &worktree::Event, cx| cx.notify()),
            cx.observe(&project, |_, _, cx| cx.notify()),
        ];
        if let Some(remote_client) = project.read(cx).remote_client() {
            subscriptions.push(cx.observe(&remote_client, |_, _, cx| cx.notify()));
        }
        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            subscriptions.push(cx.subscribe(&trusted_worktrees, |_, _, _, cx| cx.notify()));
        }

        let mut this = Self {
            focus_handle: cx.focus_handle(),
            project,
            worktree,
            file_tree: FileTree::default(),
            files: HashMap::new(),
            active_path: open_files.active_path,
            error: None,
            _subscriptions: subscriptions,
        };
        for (path, unsaved_text) in open_files.files {
            this.load_file(path, unsaved_text, window, cx);
        }
        this
    }

    pub fn open_files(&self, cx: &App) -> OpenFiles {
        let files =
            self.files
                .iter()
                .map(|(path, file)| {
                    let unsaved_text = match file {
                        OpenFile::Loading { unsaved_text }
                        | OpenFile::Failed { unsaved_text, .. } => unsaved_text.clone(),
                        OpenFile::Open(open) => {
                            let buffer = open.buffer.read(cx);
                            // Not `is_dirty`, which ignores the changes once losing the
                            // connection has made the buffer read-only.
                            buffer.has_unsaved_edits().then(|| buffer.text())
                        }
                    };
                    (path.clone(), unsaved_text)
                })
                .collect();
        OpenFiles {
            active_path: self.active_path.clone(),
            files,
        }
    }

    #[cfg(target_family = "wasm")]
    pub fn show_error(&mut self, error: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.error = Some(error.into());
        cx.notify();
    }

    fn open_file(&mut self, path: Arc<RelPath>, window: &mut Window, cx: &mut Context<Self>) {
        self.active_path = Some(path.clone());
        match self.files.get_mut(&path) {
            Some(OpenFile::Open(open)) => {
                let focus_handle = open.editor.focus_handle(cx);
                window.focus(&focus_handle, cx);
            }
            Some(OpenFile::Loading { .. }) => {}
            Some(OpenFile::Failed { unsaved_text, .. }) => {
                let unsaved_text = unsaved_text.take();
                self.load_file(path, unsaved_text, window, cx);
            }
            None => self.load_file(path, None, window, cx),
        }
        cx.notify();
    }

    fn load_file(
        &mut self,
        path: Arc<RelPath>,
        unsaved_text: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.files
            .insert(path.clone(), OpenFile::Loading { unsaved_text });
        let project_path = ProjectPath {
            worktree_id: self.worktree.read(cx).id(),
            path: path.clone(),
        };
        let buffer = self
            .project
            .update(cx, |project, cx| project.open_buffer(project_path, cx));
        cx.spawn_in(window, async move |this, cx| {
            let buffer = buffer.await;
            this.update_in(cx, |this, window, cx| {
                this.did_load_file(path, buffer, window, cx)
            })
        })
        .detach_and_log_err(cx);
    }

    fn did_load_file(
        &mut self,
        path: Arc<RelPath>,
        buffer: Result<Entity<Buffer>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
        let unsaved_text = match self.files.get_mut(&path) {
            Some(OpenFile::Loading { unsaved_text }) => unsaved_text.take(),
            Some(OpenFile::Failed { .. } | OpenFile::Open(_)) | None => return,
        };
        let buffer = match buffer {
            Ok(buffer) => buffer,
            Err(error) => {
                let error = format!("{error:#}").into();
                self.files.insert(
                    path,
                    OpenFile::Failed {
                        error,
                        unsaved_text,
                    },
                );
                return;
            }
        };

        let mut save_status = SaveStatus::Idle;
        if let Some(unsaved_text) = unsaved_text
            && buffer.read(cx).text() != unsaved_text
        {
            buffer.update(cx, |buffer, cx| buffer.set_text(unsaved_text, cx));
            save_status = SaveStatus::Restored;
        }
        let project = self.project.clone();
        let editor = cx.new(|cx| Editor::for_buffer(buffer.clone(), Some(project), window, cx));
        let subscription = cx.subscribe(&editor, {
            let path = path.clone();
            move |this, _, event: &EditorEvent, cx| this.handle_editor_event(&path, event, cx)
        });
        if self.active_path.as_ref() == Some(&path) {
            let focus_handle = editor.focus_handle(cx);
            window.focus(&focus_handle, cx);
        }
        self.files.insert(
            path,
            OpenFile::Open(OpenEditor {
                editor,
                buffer,
                save_status,
                _subscription: subscription,
            }),
        );
    }

    fn handle_editor_event(
        &mut self,
        path: &Arc<RelPath>,
        event: &EditorEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::BufferEdited => {
                if let Some(OpenFile::Open(open)) = self.files.get_mut(path)
                    && matches!(open.save_status, SaveStatus::Saved | SaveStatus::Failed(_))
                {
                    open.save_status = SaveStatus::Idle;
                    cx.notify();
                }
            }
            EditorEvent::DirtyChanged | EditorEvent::Saved | EditorEvent::FileHandleChanged => {
                cx.notify()
            }
            _ => {}
        }
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        self.save_active_file(window, cx);
    }

    fn save_active_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.active_path.clone() else {
            return;
        };
        let Some(OpenFile::Open(open)) = self.files.get_mut(&path) else {
            return;
        };
        if open.save_status == SaveStatus::Saving {
            return;
        }
        cx.notify();
        if self.project.read(cx).is_disconnected(cx) {
            open.save_status = SaveStatus::Failed("Not connected to the server".into());
            return;
        }

        open.save_status = SaveStatus::Saving;
        let project = self.project.clone();
        let save = open.editor.update(cx, |editor, cx| {
            editor.save(SaveOptions::default(), project, window, cx)
        });
        cx.spawn(async move |this, cx| {
            let result = save.await;
            this.update(cx, |this, cx| {
                if let Some(OpenFile::Open(open)) = this.files.get_mut(&path) {
                    open.save_status = match result {
                        Ok(()) => SaveStatus::Saved,
                        Err(error) => SaveStatus::Failed(format!("{error:#}").into()),
                    };
                }
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    fn click_row(&mut self, row: &FileTreeRow, window: &mut Window, cx: &mut Context<Self>) {
        if !row.is_directory {
            self.open_file(row.path.clone(), window, cx);
            return;
        }
        // The server only loads the contents of directories that git ignores on request.
        if self.file_tree.toggle_expanded(row.id)
            && let Some(expansion) = self
                .worktree
                .update(cx, |worktree, cx| worktree.expand_entry(row.id, cx))
        {
            expansion.detach_and_log_err(cx);
        }
        cx.notify();
    }

    fn connection_state(&self, cx: &App) -> ConnectionState {
        self.project
            .read(cx)
            .remote_connection_state(cx)
            .unwrap_or(ConnectionState::Connected)
    }

    fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        cx.notify();
        match self.connection_state(cx) {
            ConnectionState::Disconnected => cx.emit(ReopenRequested),
            ConnectionState::Connecting | ConnectionState::Reconnecting => {}
            ConnectionState::Connected | ConnectionState::HeartbeatMissed => {
                if let Some(remote_client) = self.project.read(cx).remote_client() {
                    remote_client
                        .update(cx, |remote_client, cx| remote_client.force_disconnect(cx))
                        .detach_and_log_err(cx);
                }
            }
        }
    }

    fn trust_worktree(&mut self, cx: &mut Context<Self>) {
        let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) else {
            return;
        };
        let worktree_store = self.project.read(cx).worktree_store();
        let paths = [PathTrust::Worktree(self.worktree.read(cx).id())];
        trusted_worktrees.update(cx, |trusted_worktrees, cx| {
            trusted_worktrees.trust(&worktree_store, paths.into_iter().collect(), cx)
        });
    }

    fn render_header(&self, is_narrow: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let (label, color) = match self.connection_state(cx) {
            ConnectionState::Connecting => ("Connecting", Color::Warning),
            ConnectionState::Connected => ("Connected", Color::Success),
            ConnectionState::HeartbeatMissed => ("Not responding", Color::Warning),
            ConnectionState::Reconnecting => ("Reconnecting", Color::Warning),
            ConnectionState::Disconnected => ("Disconnected", Color::Error),
        };
        let detail = match (&self.error, label) {
            (Some(error), _) => Label::new(error.clone()).color(Color::Error),
            (None, "Disconnected") => Label::new(
                "The session ended. It may have been opened elsewhere. Reconnecting keeps \
                 unsaved changes.",
            )
            .color(Color::Error),
            (None, _) => Label::new(self.worktree.read(cx).abs_path().display().to_string())
                .color(Color::Muted),
        };
        h_flex()
            .flex_none()
            .gap_3()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .when(is_narrow && self.active_path.is_some(), |this| {
                this.child(Button::new("show-files", "Files").on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.active_path = None;
                        cx.notify();
                    },
                )))
            })
            .child(div().flex_1().min_w_0().child(detail.truncate()))
            .child(Label::new(label).color(color))
            .child(
                Button::new("reconnect-workspace", "Reconnect")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.reconnect(cx))),
            )
    }

    fn render_trust_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let worktree_store = self.project.read(cx).worktree_store();
        TrustedWorktrees::has_restricted_worktrees(&worktree_store, cx).then(|| {
            Banner::new()
                .severity(Severity::Warning)
                .child(Label::new(
                    "Restricted mode: language servers and project settings are off until you \
                     trust this workspace.",
                ))
                .action_slot(
                    Button::new("trust-workspace", "Trust").on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.trust_worktree(cx)),
                    ),
                )
        })
    }

    fn render_file_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = self
            .file_tree
            .visible_rows(&self.worktree.read(cx).snapshot());
        if rows.is_empty() {
            return div()
                .p_3()
                .child(Label::new("No files").color(Color::Muted))
                .into_any_element();
        }
        uniform_list(
            "file-tree",
            rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                rows.get(range)
                    .unwrap_or_default()
                    .iter()
                    .map(|row| this.render_file_tree_row(row.clone(), cx))
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .into_any_element()
    }

    fn render_file_tree_row(
        &self,
        row: FileTreeRow,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let is_dirty = matches!(
            self.files.get(&row.path),
            Some(OpenFile::Open(open)) if open.buffer.read(cx).has_unsaved_edits()
        );
        let icon = if row.is_directory {
            FileIcons::get_folder_icon(row.is_expanded, row.path.as_std_path(), cx)
        } else {
            FileIcons::get_icon(row.path.as_std_path(), cx)
        };
        let color = if row.is_ignored {
            Color::Ignored
        } else {
            Color::Default
        };
        ListItem::new(row.id.to_usize())
            .spacing(ListItemSpacing::Sparse)
            .indent_level(row.depth)
            .indent_step_size(px(14.))
            .toggle_state(self.active_path.as_ref() == Some(&row.path))
            .start_slot::<Icon>(icon.map(|icon| Icon::from_path(icon).color(Color::Muted)))
            .child(Label::new(row.name().to_string()).color(color).truncate())
            .end_slot::<ui::Indicator>(is_dirty.then(|| ui::Indicator::dot().color(Color::Warning)))
            .on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.click_row(&row, window, cx)
                }),
            )
    }

    fn render_active_file(&self, cx: &mut Context<Self>) -> AnyElement {
        let message = |text: String, color| {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .p_3()
                .child(Label::new(text).color(color))
                .into_any_element()
        };
        let Some(path) = &self.active_path else {
            return message("Select a file to edit".into(), Color::Muted);
        };
        let open = match self.files.get(path) {
            Some(OpenFile::Open(open)) => open,
            Some(OpenFile::Failed { error, .. }) => {
                return message(
                    format!("Could not open {}: {error}", path.as_unix_str()),
                    Color::Error,
                );
            }
            Some(OpenFile::Loading { .. }) | None => {
                return message(format!("Opening {}…", path.as_unix_str()), Color::Muted);
            }
        };
        let (status, color) = open.status(cx);
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .gap_3()
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(Label::new(file_name(path).to_string()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(status).color(color).truncate()),
                    )
                    .child(Button::new("save", "Save").on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| this.save_active_file(window, cx),
                    ))),
            )
            .child(div().flex_1().min_h_0().child(open.editor.clone()))
            .into_any_element()
    }
}

impl OpenEditor {
    fn status(&self, cx: &App) -> (SharedString, Color) {
        let buffer = self.buffer.read(cx);
        match &self.save_status {
            SaveStatus::Saving => ("Saving…".into(), Color::Muted),
            SaveStatus::Failed(error) => (format!("Error: {error}").into(), Color::Error),
            _ if buffer.has_conflict() => (
                "Changed on disk. Saving overwrites those changes.".into(),
                Color::Warning,
            ),
            SaveStatus::Restored if buffer.has_unsaved_edits() => (
                "Restored unsaved changes. Saving overwrites the file.".into(),
                Color::Warning,
            ),
            _ if buffer.has_unsaved_edits() => ("Unsaved changes".into(), Color::Warning),
            SaveStatus::Saved => ("Saved".into(), Color::Success),
            SaveStatus::Idle | SaveStatus::Restored => (SharedString::default(), Color::Muted),
        }
    }
}

impl Focusable for WorkspaceView {
    /// The editor of the active file, if there is one.
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        let active_file = self
            .active_path
            .as_ref()
            .and_then(|path| self.files.get(path));
        match active_file {
            Some(OpenFile::Open(open)) => open.editor.focus_handle(cx),
            _ => self.focus_handle.clone(),
        }
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_font = theme_settings::setup_ui_font(window, cx);
        let safe_area = window.insets().safe_area;
        let viewport_size = window.viewport_size();
        // Keeps the editor above both the home indicator and the software keyboard.
        let covered_height = viewport_size.height - window.fully_visible_bounds().bottom();
        let is_narrow = viewport_size.width < NARROW_LAYOUT_WIDTH;
        let shows_file_tree = !is_narrow || self.active_path.is_none();
        let shows_editor = !is_narrow || self.active_path.is_some();
        let colors = cx.theme().colors().clone();

        v_flex()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::save))
            .size_full()
            .bg(colors.background)
            .text_color(colors.text)
            .text_ui(cx)
            .font(ui_font)
            .pr(safe_area.right)
            .pb(covered_height)
            .pl(safe_area.left)
            .child(self.render_header(is_narrow, cx))
            .children(self.render_trust_banner(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .when(shows_file_tree, |this| {
                        this.child(
                            div()
                                .h_full()
                                .bg(colors.panel_background)
                                .border_r_1()
                                .border_color(colors.border)
                                .map(|this| {
                                    if is_narrow {
                                        this.w_full()
                                    } else {
                                        this.flex_none().w(FILE_TREE_WIDTH)
                                    }
                                })
                                .child(self.render_file_tree(cx)),
                        )
                    })
                    .when(shows_editor, |this| {
                        this.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .bg(colors.editor_background)
                                .child(self.render_active_file(cx)),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use fs::{FakeFs, Fs as _};
    use gpui::{TestAppContext, VisualTestContext};
    use language::Capability;
    use serde_json::json;
    use settings::SettingsStore;
    use util::{path, rel_path::rel_path};

    const FILE_PATH: &str = path!("/workspace/hello.txt");

    async fn open_project(
        file_system: &Arc<FakeFs>,
        cx: &mut TestAppContext,
    ) -> (Entity<Project>, Entity<Worktree>) {
        let project =
            Project::test(file_system.clone(), [Path::new(path!("/workspace"))], cx).await;
        let worktree = project.read_with(cx, |project, cx| {
            project.visible_worktrees(cx).next().expect("no worktree")
        });
        cx.run_until_parked();
        (project, worktree)
    }

    async fn build_view(
        cx: &mut TestAppContext,
    ) -> (Arc<FakeFs>, Entity<WorkspaceView>, &mut VisualTestContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            bind_keys(cx);
        });
        let file_system = FakeFs::new(cx.executor());
        file_system
            .insert_tree(
                path!("/workspace"),
                json!({
                    "hello.txt": "안녕\n",
                    "Apple.txt": "",
                    "source": { "nested": { "main.rs": "" } },
                }),
            )
            .await;
        let (project, worktree) = open_project(&file_system, cx).await;
        let (view, cx) = cx.add_window_view(|window, cx| {
            WorkspaceView::new(project, worktree, OpenFiles::default(), window, cx)
        });
        (file_system, view, cx)
    }

    fn row_names(view: &Entity<WorkspaceView>, cx: &mut VisualTestContext) -> Vec<String> {
        view.read_with(cx, |view, cx| {
            let worktree = view.worktree.read(cx).snapshot();
            let rows = view.file_tree.visible_rows(&worktree);
            rows.iter()
                .map(|row| format!("{}{}", "  ".repeat(row.depth), row.name()))
                .collect()
        })
    }

    fn click(view: &Entity<WorkspaceView>, name: &str, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            let worktree = view.worktree.read(cx).snapshot();
            let rows = view.file_tree.visible_rows(&worktree);
            let row = rows
                .iter()
                .find(|row| row.name() == name)
                .expect("no such row");
            view.click_row(row, window, cx);
        });
        cx.run_until_parked();
    }

    fn status(view: &Entity<WorkspaceView>, cx: &mut VisualTestContext) -> String {
        view.read_with(cx, |view, cx| match view.files.get(rel_path("hello.txt")) {
            Some(OpenFile::Open(open)) => open.status(cx).0.to_string(),
            _ => panic!("the file is not open"),
        })
    }

    #[gpui::test]
    async fn test_directories_expand_in_place(cx: &mut TestAppContext) {
        let (_, view, cx) = build_view(cx).await;
        assert_eq!(row_names(&view, cx), ["source", "Apple.txt", "hello.txt"]);
        click(&view, "source", cx);
        click(&view, "nested", cx);
        assert_eq!(
            row_names(&view, cx),
            [
                "source",
                "  nested",
                "    main.rs",
                "Apple.txt",
                "hello.txt"
            ]
        );
        click(&view, "source", cx);
        assert_eq!(row_names(&view, cx), ["source", "Apple.txt", "hello.txt"]);
    }

    #[gpui::test]
    async fn test_editing_and_saving(cx: &mut TestAppContext) {
        let (file_system, view, cx) = build_view(cx).await;
        click(&view, "hello.txt", cx);
        assert_eq!(status(&view, cx), "");

        // Opening the file focused its editor.
        cx.simulate_input("한글 ");
        assert_eq!(status(&view, cx), "Unsaved changes");
        cx.simulate_keystrokes("cmd-s");
        cx.run_until_parked();
        assert_eq!(status(&view, cx), "Saved");
        let text = file_system.load(Path::new(FILE_PATH)).await;
        assert_eq!(text.expect("no file"), "한글 안녕\n");

        cx.simulate_input("a");
        cx.simulate_keystrokes("ctrl-s");
        cx.run_until_parked();
        let text = file_system.load(Path::new(FILE_PATH)).await;
        assert_eq!(text.expect("no file"), "한글 a안녕\n");
    }

    #[gpui::test]
    async fn test_changes_on_disk_conflict_with_unsaved_ones(cx: &mut TestAppContext) {
        let (file_system, view, cx) = build_view(cx).await;
        click(&view, "hello.txt", cx);
        let write = async |text: &str| {
            file_system
                .save(Path::new(FILE_PATH), &text.into(), text::LineEnding::Unix)
                .await
                .expect("could not write the file");
        };
        write("changed").await;
        cx.run_until_parked();
        assert_eq!(status(&view, cx), "");

        cx.simulate_input("a");
        write("changed again").await;
        cx.run_until_parked();
        assert!(status(&view, cx).starts_with("Changed on disk"));
    }

    #[gpui::test]
    async fn test_unsaved_changes_survive_reopening_the_project(cx: &mut TestAppContext) {
        let (file_system, view, cx) = build_view(cx).await;
        click(&view, "Apple.txt", cx);
        click(&view, "hello.txt", cx);
        cx.simulate_input("한글 ");
        // The project does this when it loses its connection.
        view.update(cx, |view, cx| {
            for file in view.files.values() {
                if let OpenFile::Open(open) = file {
                    open.buffer.update(cx, |buffer, cx| {
                        buffer.set_capability(Capability::ReadOnly, cx)
                    });
                }
            }
        });
        assert_eq!(status(&view, cx), "Unsaved changes");
        let open_files = view.read_with(cx, |view, cx| view.open_files(cx));

        let (project, worktree) = open_project(&file_system, cx).await;
        let (view, cx) = cx.add_window_view(|window, cx| {
            WorkspaceView::new(project, worktree, open_files.clone(), window, cx)
        });
        cx.run_until_parked();
        assert!(status(&view, cx).starts_with("Restored"));
        view.read_with(cx, |view, cx| {
            let mut restored = view.open_files(cx);
            let mut expected = open_files;
            restored.files.sort();
            expected.files.sort();
            assert_eq!(restored, expected);
        });
        cx.simulate_keystrokes("cmd-s");
        cx.run_until_parked();
        let text = file_system.load(Path::new(FILE_PATH)).await;
        assert_eq!(text.expect("no file"), "한글 안녕\n");
    }
}
