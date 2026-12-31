use std::collections::HashMap;

use anyhow::{Context as _, Result};
use futures::{StreamExt as _, channel::mpsc};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, FontWeight, KeyBinding,
    SharedString, Subscription, Task, Window, actions, div, prelude::*, px, rgb, uniform_list,
};
use proto::{
    REMOTE_SERVER_PROJECT_ID, create_buffer_for_peer::Variant as BufferVariant, envelope::Payload,
};
use web_transport::{
    Attachment, ConnectionState, IncomingMessage, RemoteBuffer, RpcSession, TextEdit,
};

use crate::{
    components::{
        BACKGROUND, BORDER, ERROR, MUTED_TEXT, PANEL_BACKGROUND, SUCCESS, TEXT, WARNING, button,
    },
    file_tree::{FileTree, FileTreeRow, file_name},
    text_input::{TextEdited, TextInput},
};

actions!(zed_web_workspace, [Save]);

const KEY_CONTEXT: &str = "WorkspaceView";
const NARROW_LAYOUT_WIDTH: f32 = 700.;
const FILE_TREE_WIDTH: f32 = 260.;
const ROW_HEIGHT: f32 = 28.;

pub fn bind_keys(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("cmd-s", Save, context),
        KeyBinding::new("ctrl-s", Save, context),
    ]);
}

/// Browses and edits the files of one worktree on the remote server.
pub struct WorkspaceView {
    focus_handle: FocusHandle,
    session: RpcSession,
    request_reconnect: Box<dyn Fn()>,
    connection_state: ConnectionState,
    workspace_path: String,
    /// The worktree that is shown, once the server has added it.
    worktree: Option<proto::AddWorktreeResponse>,
    worktree_error: Option<SharedString>,
    /// Includes worktrees that aren't shown, because updates can overtake the response that says
    /// which one to show.
    file_trees: HashMap<u64, FileTree>,
    known_worktrees: Vec<proto::WorktreeMetadata>,
    files: HashMap<String, OpenFile>,
    active_path: Option<String>,
    /// Buffers that the server has sent, but that no file has claimed yet.
    received_buffers: HashMap<u64, ReceivedBuffer>,
    /// The paths of the files that wait for a buffer.
    awaited_buffers: HashMap<u64, String>,
    _tasks: [Task<()>; 2],
}

struct ReceivedBuffer {
    buffer: RemoteBuffer,
    is_complete: bool,
}

enum OpenFile {
    Loading,
    Failed(SharedString),
    Open(OpenBuffer),
}

struct OpenBuffer {
    buffer: RemoteBuffer,
    editor: Entity<TextInput>,
    save_status: SaveStatus,
    _subscription: Subscription,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SaveStatus {
    Idle,
    Saving,
    Saved,
    Failed(SharedString),
    /// The file changed on disk, and there are unsaved changes.
    Conflict,
}

impl WorkspaceView {
    pub fn new(
        session: RpcSession,
        mut connection_states: mpsc::UnboundedReceiver<ConnectionState>,
        request_reconnect: impl Fn() + 'static,
        workspace_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut messages = session.subscribe();
        let handle_messages = cx.spawn_in(window, async move |this, cx| {
            while let Some(message) = messages.next().await {
                let result = this.update_in(cx, |this, window, cx| {
                    if let Err(error) = this.handle_message(message, window, cx) {
                        log::error!("failed to handle a message from the server: {error:#}");
                    }
                });
                if result.is_err() {
                    break;
                }
            }
        });
        let handle_connection_states = cx.spawn_in(window, async move |this, cx| {
            while let Some(state) = connection_states.next().await {
                let result = this.update_in(cx, |this, window, cx| {
                    this.set_connection_state(state, window, cx)
                });
                if result.is_err() {
                    break;
                }
            }
        });
        Self {
            focus_handle: cx.focus_handle(),
            session,
            request_reconnect: Box::new(request_reconnect),
            connection_state: ConnectionState::Connecting,
            workspace_path,
            worktree: None,
            worktree_error: None,
            file_trees: HashMap::new(),
            known_worktrees: Vec::new(),
            files: HashMap::new(),
            active_path: None,
            received_buffers: HashMap::new(),
            awaited_buffers: HashMap::new(),
            _tasks: [handle_messages, handle_connection_states],
        }
    }

    fn set_connection_state(
        &mut self,
        state: ConnectionState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let ConnectionState::Connected(attachment) = &state {
            if *attachment != Attachment::Resumed {
                self.worktree = None;
                self.received_buffers.clear();
                self.awaited_buffers.clear();
            }
            if self.worktree.is_none() {
                self.add_worktree(window, cx);
            }
        }
        self.connection_state = state;
        cx.notify();
    }

    fn is_connected(&self) -> bool {
        matches!(self.connection_state, ConnectionState::Connected(_))
    }

    fn add_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let request = self.session.request(proto::AddWorktree {
            path: self.workspace_path.clone(),
            project_id: REMOTE_SERVER_PROJECT_ID,
            visible: true,
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(worktree) => {
                        this.worktree_error = None;
                        this.show_worktree(worktree, window, cx);
                    }
                    Err(error) => this.worktree_error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    fn show_worktree(
        &mut self,
        worktree: proto::AddWorktreeResponse,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.worktree = Some(worktree);
        self.remove_duplicate_worktrees(cx);
        // After a reset, the server no longer knows the buffers of files that were open before.
        for path in self.files.keys().cloned().collect::<Vec<_>>() {
            self.request_buffer(path, window, cx);
        }
    }

    /// Every page load adds the workspace again, so the worktrees of earlier ones are removed.
    fn remove_duplicate_worktrees(&mut self, cx: &mut Context<Self>) {
        let Some(worktree) = &self.worktree else {
            return;
        };
        for duplicate in &self.known_worktrees {
            if duplicate.id != worktree.worktree_id
                && duplicate.abs_path == worktree.canonicalized_path
            {
                let request = self.session.request(proto::RemoveWorktree {
                    worktree_id: duplicate.id,
                });
                cx.spawn(async move |_, _| request.await.map(drop))
                    .detach_and_log_err(cx);
            }
        }
    }

    fn handle_message(
        &mut self,
        message: IncomingMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        match message.payload {
            Payload::UpdateWorktree(update) => {
                self.file_trees
                    .entry(update.worktree_id)
                    .or_default()
                    .apply_update(update);
            }
            Payload::UpdateProject(update) => {
                self.file_trees
                    .retain(|id, _| update.worktrees.iter().any(|worktree| worktree.id == *id));
                self.known_worktrees = update.worktrees;
                self.remove_duplicate_worktrees(cx);
            }
            Payload::CreateBufferForPeer(message) => match message.variant {
                Some(BufferVariant::State(state)) => {
                    let buffer = RemoteBuffer::new(state)?;
                    self.received_buffers.insert(
                        buffer.id(),
                        ReceivedBuffer {
                            buffer,
                            is_complete: false,
                        },
                    );
                }
                Some(BufferVariant::Chunk(chunk)) => {
                    let received = self
                        .received_buffers
                        .get_mut(&chunk.buffer_id)
                        .with_context(|| format!("unknown buffer {}", chunk.buffer_id))?;
                    received.buffer.apply_operations(chunk.operations)?;
                    received.is_complete |= chunk.is_last;
                    self.claim_buffer(chunk.buffer_id, window, cx);
                }
                None => {}
            },
            Payload::UpdateBuffer(update) => {
                if let Some(received) = self.received_buffers.get_mut(&update.buffer_id) {
                    received.buffer.apply_operations(update.operations)?;
                } else if let Some(open) = self.open_buffer_mut(update.buffer_id) {
                    let edits = open.buffer.apply_operations(update.operations)?;
                    open.editor.clone().update(cx, |editor, cx| {
                        for edit in edits {
                            editor.apply_external_edit(edit.range, &edit.new_text, window, cx);
                        }
                    });
                }
            }
            Payload::UpdateBufferFile(update) => {
                let file = update.file.context("missing file")?;
                if let Some(received) = self.received_buffers.get_mut(&update.buffer_id) {
                    received.buffer.did_update_file(&file);
                } else if let Some(open) = self.open_buffer_mut(update.buffer_id) {
                    open.buffer.did_update_file(&file);
                    self.handle_change_on_disk(update.buffer_id, cx);
                }
            }
            Payload::BufferSaved(saved) => {
                self.did_save(saved.buffer_id, &saved.version, saved.mtime)
            }
            Payload::BufferReloaded(reloaded) => {
                self.did_save(reloaded.buffer_id, &reloaded.version, reloaded.mtime)
            }
            Payload::RemoteStarted(_) | Payload::Ping(_) => {}
            // The server may be waiting for an answer, and ignores this if it isn't.
            _ => self.session.respond(
                message.id,
                proto::Error {
                    message: "zed_web does not support this message".into(),
                    ..Default::default()
                },
            )?,
        }
        cx.notify();
        Ok(())
    }

    /// Reloads the buffer if its file was changed by something else, unless that would mix those
    /// changes with unsaved ones.
    fn handle_change_on_disk(&mut self, buffer_id: u64, cx: &mut Context<Self>) {
        let Some(open) = self.open_buffer_mut(buffer_id) else {
            return;
        };
        // While saving, the change is most likely the save itself. This runs again afterwards.
        if open.save_status == SaveStatus::Saving || !open.buffer.has_changed_on_disk() {
            return;
        }
        if open.buffer.is_dirty() {
            open.save_status = SaveStatus::Conflict;
            return;
        }
        let request = self.session.request(proto::ReloadBuffers {
            project_id: REMOTE_SERVER_PROJECT_ID,
            buffer_ids: vec![buffer_id],
        });
        cx.spawn(async move |_, _| request.await.map(drop))
            .detach_and_log_err(cx);
    }

    fn did_save(
        &mut self,
        buffer_id: u64,
        version: &[proto::VectorClockEntry],
        mtime: Option<proto::Timestamp>,
    ) {
        if let Some(received) = self.received_buffers.get_mut(&buffer_id) {
            received.buffer.did_save(version, mtime);
        } else if let Some(open) = self.open_buffer_mut(buffer_id) {
            open.buffer.did_save(version, mtime);
        }
    }

    fn open_buffer_mut(&mut self, buffer_id: u64) -> Option<&mut OpenBuffer> {
        self.files.values_mut().find_map(|file| match file {
            OpenFile::Open(open) if open.buffer.id() == buffer_id => Some(open),
            _ => None,
        })
    }

    fn open_file(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        self.active_path = Some(path.clone());
        match self.files.get(&path) {
            Some(OpenFile::Open(open)) => {
                let focus_handle = open.editor.focus_handle(cx);
                window.focus(&focus_handle, cx);
            }
            Some(OpenFile::Loading) => {}
            Some(OpenFile::Failed(_)) | None => {
                self.files.insert(path.clone(), OpenFile::Loading);
                self.request_buffer(path, window, cx);
            }
        }
        cx.notify();
    }

    fn request_buffer(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = &self.worktree else {
            self.did_fail_to_open(&path, "The workspace is not available".into());
            return;
        };
        let worktree_id = worktree.worktree_id;
        let request = self.session.request(proto::OpenBufferByPath {
            project_id: REMOTE_SERVER_PROJECT_ID,
            worktree_id,
            path: path.clone(),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(response) => {
                        this.awaited_buffers.insert(response.buffer_id, path);
                        this.claim_buffer(response.buffer_id, window, cx);
                    }
                    Err(error) => this.did_fail_to_open(&path, format!("{error:#}").into()),
                }
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    fn did_fail_to_open(&mut self, path: &str, error: SharedString) {
        match self.files.get_mut(path) {
            // Unsaved changes must stay accessible when a file can't be opened again.
            Some(OpenFile::Open(open)) => open.save_status = SaveStatus::Failed(error),
            Some(file) => *file = OpenFile::Failed(error),
            None => {}
        }
    }

    /// Shows a buffer once it has been received entirely and its file is known. These can happen
    /// in either order.
    fn claim_buffer(&mut self, buffer_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let is_complete = self
            .received_buffers
            .get(&buffer_id)
            .is_some_and(|received| received.is_complete);
        if !is_complete || !self.awaited_buffers.contains_key(&buffer_id) {
            return;
        }
        let (Some(received), Some(path)) = (
            self.received_buffers.remove(&buffer_id),
            self.awaited_buffers.remove(&buffer_id),
        ) else {
            return;
        };
        let buffer = received.buffer;
        if let Some(OpenFile::Open(open)) = self.files.get_mut(&path) {
            if let Err(error) = open.replace_buffer(buffer, window, cx) {
                open.save_status = SaveStatus::Failed(format!("{error:#}").into());
            }
            return;
        }

        let editor = cx.new(|cx| TextInput::multi_line(buffer.text(), cx));
        let subscription = cx.subscribe(&editor, {
            let path = path.clone();
            move |this, _, edit: &TextEdited, cx| this.did_edit(&path, edit, cx)
        });
        if self.active_path.as_ref() == Some(&path) {
            let focus_handle = editor.focus_handle(cx);
            window.focus(&focus_handle, cx);
        }
        self.files.insert(
            path,
            OpenFile::Open(OpenBuffer {
                buffer,
                editor,
                save_status: SaveStatus::Idle,
                _subscription: subscription,
            }),
        );
    }

    fn did_edit(&mut self, path: &str, edit: &TextEdited, cx: &mut Context<Self>) {
        if let Some(OpenFile::Open(open)) = self.files.get_mut(path) {
            match open.buffer.edit(edit.range.clone(), &edit.new_text) {
                Ok(()) => {
                    if matches!(open.save_status, SaveStatus::Saved | SaveStatus::Failed(_)) {
                        open.save_status = SaveStatus::Idle;
                    }
                }
                Err(error) => {
                    log::error!("failed to edit {path}: {error:#}");
                    open.save_status = SaveStatus::Failed(format!("{error:#}").into());
                }
            }
            cx.notify();
        }
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        self.save_active_file(window, cx);
    }

    fn save_active_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_connected = self.is_connected();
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
        if !is_connected || self.worktree.is_none() {
            open.save_status = SaveStatus::Failed("Not connected to the server".into());
            return;
        }
        if !open.buffer.is_dirty() {
            open.save_status = SaveStatus::Saved;
            return;
        }

        open.save_status = SaveStatus::Saving;
        let buffer_id = open.buffer.id();
        let operations = open.buffer.pending_operations().to_vec();
        let operation_count = operations.len();
        let update = self.session.request(proto::UpdateBuffer {
            project_id: REMOTE_SERVER_PROJECT_ID,
            buffer_id,
            operations,
        });
        // The version makes the server wait for the operations above before it saves.
        let save = self.session.request(proto::SaveBuffer {
            project_id: REMOTE_SERVER_PROJECT_ID,
            buffer_id,
            version: open.buffer.version(),
            new_path: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                update.await?;
                this.update(cx, |this, _| {
                    if let Some(open) = this.open_buffer_mut(buffer_id) {
                        open.buffer.acknowledge_operations(operation_count);
                    }
                })?;
                save.await
            }
            .await;
            this.update(cx, |this, cx| {
                // The buffer has been replaced if the server was restarted meanwhile.
                if let Some(OpenFile::Open(open)) = this.files.get_mut(&path) {
                    open.save_status = match result {
                        Ok(saved) if open.buffer.id() == buffer_id => {
                            open.buffer.did_save(&saved.version, saved.mtime);
                            SaveStatus::Saved
                        }
                        Ok(_) => SaveStatus::Idle,
                        Err(error) => SaveStatus::Failed(format!("{error:#}").into()),
                    };
                }
                this.handle_change_on_disk(buffer_id, cx);
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    fn click_row(&mut self, row: &FileTreeRow, window: &mut Window, cx: &mut Context<Self>) {
        if !row.is_dir {
            self.open_file(row.path.clone(), window, cx);
            return;
        }
        let Some(worktree_id) = self.worktree.as_ref().map(|worktree| worktree.worktree_id) else {
            return;
        };
        let needs_loading = self
            .file_trees
            .get_mut(&worktree_id)
            .is_some_and(|file_tree| file_tree.toggle_expanded(row.id));
        if needs_loading {
            let request = self.session.request(proto::ExpandProjectEntry {
                project_id: REMOTE_SERVER_PROJECT_ID,
                entry_id: row.id,
            });
            cx.spawn(async move |_, _| request.await.map(drop))
                .detach_and_log_err(cx);
        }
        cx.notify();
    }

    fn render_header(&self, is_narrow: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let (label, color, detail) = match &self.connection_state {
            ConnectionState::Connecting => ("Connecting", WARNING, None),
            ConnectionState::Connected(_) => ("Connected", SUCCESS, None),
            ConnectionState::Reconnecting { reason } => ("Reconnecting", WARNING, Some(reason)),
            ConnectionState::Disconnected { reason } => ("Disconnected", ERROR, Some(reason)),
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(rgb(BORDER))
            .when(is_narrow && self.active_path.is_some(), |this| {
                this.child(button("show-files", "Files").on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.active_path = None;
                        cx.notify();
                    },
                )))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(MUTED_TEXT))
                    .child(match detail {
                        Some(detail) => SharedString::from(detail.clone()),
                        None => self.workspace_path.clone().into(),
                    }),
            )
            .child(div().flex_none().text_color(rgb(color)).child(label))
            .child(
                button("reconnect-workspace", "Reconnect")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, _| (this.request_reconnect)())),
            )
    }

    fn render_file_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let message = |text: SharedString, color| {
            div()
                .p_3()
                .text_color(rgb(color))
                .child(text)
                .into_any_element()
        };
        if let Some(error) = &self.worktree_error {
            return message(error.clone(), ERROR);
        }
        let rows = self
            .worktree
            .as_ref()
            .and_then(|worktree| self.file_trees.get(&worktree.worktree_id))
            .map(FileTree::visible_rows)
            .unwrap_or_default();
        if rows.is_empty() {
            return message("Loading files…".into(), MUTED_TEXT);
        }

        let row_count = rows.len();
        uniform_list(
            "file-tree",
            row_count,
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
        let is_active = self.active_path.as_ref() == Some(&row.path);
        let is_dirty = matches!(
            self.files.get(&row.path),
            Some(OpenFile::Open(open)) if open.buffer.is_dirty()
        );
        // The embedded fonts have no glyphs for arrows.
        let icon = match (row.is_dir, row.is_expanded) {
            (true, true) => "-",
            (true, false) => "+",
            (false, _) => "",
        };
        div()
            .id(("file-tree-row", row.id as usize))
            .flex()
            .items_center()
            .gap_1()
            .w_full()
            .h(px(ROW_HEIGHT))
            .pl(px(8. + 14. * row.depth as f32))
            .pr_2()
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x363c46)))
            .when(is_active, |this| this.bg(rgb(0x454a56)))
            .when(row.is_ignored, |this| this.text_color(rgb(MUTED_TEXT)))
            .child(div().flex_none().w(px(14.)).child(icon))
            .child(div().flex_1().min_w_0().truncate().child(row.name.clone()))
            .when(is_dirty, |this| {
                this.child(div().flex_none().text_color(rgb(WARNING)).child("●"))
            })
            .on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.click_row(&row, window, cx)
                }),
            )
    }

    fn render_active_file(&self, cx: &mut Context<Self>) -> AnyElement {
        let message = |text: SharedString, color| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p_3()
                .text_color(rgb(color))
                .child(text)
                .into_any_element()
        };
        let Some(path) = &self.active_path else {
            return message("Select a file to edit".into(), MUTED_TEXT);
        };
        let open = match self.files.get(path) {
            Some(OpenFile::Open(open)) => open,
            Some(OpenFile::Failed(error)) => {
                return message(format!("Could not open {path}: {error}").into(), ERROR);
            }
            Some(OpenFile::Loading) | None => {
                return message(format!("Opening {path}…").into(), MUTED_TEXT);
            }
        };
        let (status, color) = open.status();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::BOLD)
                            .child(file_name(path).to_string()),
                    )
                    .child(
                        div()
                            .id("save-status")
                            .flex_1()
                            .min_w_0()
                            .text_color(rgb(color))
                            .child(status),
                    )
                    .child(button("save", "Save").on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| this.save_active_file(window, cx),
                    ))),
            )
            .child(div().flex_1().min_h_0().child(open.editor.clone()))
            .into_any_element()
    }
}

impl OpenBuffer {
    /// Continues with a buffer from a server that has lost track of the current one. Unsaved
    /// changes are kept.
    fn replace_buffer(
        &mut self,
        mut buffer: RemoteBuffer,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<()> {
        let editor_text = self.editor.read(cx).content().clone();
        let text_on_disk = buffer.text();
        let mut save_status = SaveStatus::Idle;
        if self.buffer.is_dirty() {
            if text_on_disk != self.buffer.saved_text() && text_on_disk != editor_text.as_ref() {
                save_status = SaveStatus::Conflict;
            }
            if let Some(edit) = TextEdit::between(&text_on_disk, &editor_text) {
                buffer.edit(edit.range, &edit.new_text)?;
            }
        } else if let Some(edit) = TextEdit::between(&editor_text, &text_on_disk) {
            self.editor.update(cx, |editor, cx| {
                editor.apply_external_edit(edit.range, &edit.new_text, window, cx)
            });
        }
        self.buffer = buffer;
        self.save_status = save_status;
        Ok(())
    }

    fn status(&self) -> (SharedString, u32) {
        match &self.save_status {
            SaveStatus::Saving => ("Saving…".into(), MUTED_TEXT),
            SaveStatus::Failed(error) => (format!("Error: {error}").into(), ERROR),
            SaveStatus::Conflict => (
                "Changed on disk. Saving overwrites those changes.".into(),
                WARNING,
            ),
            SaveStatus::Idle | SaveStatus::Saved if self.buffer.is_dirty() => {
                ("Unsaved changes".into(), WARNING)
            }
            SaveStatus::Saved => ("Saved".into(), SUCCESS),
            SaveStatus::Idle => (SharedString::default(), MUTED_TEXT),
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
        let safe_area = window.insets().safe_area;
        let viewport_size = window.viewport_size();
        // Keeps the editor above both the home indicator and the software keyboard.
        let covered_height = viewport_size.height - window.fully_visible_bounds().bottom();
        let is_narrow = viewport_size.width < px(NARROW_LAYOUT_WIDTH);
        let shows_file_tree = !is_narrow || self.active_path.is_none();
        let shows_editor = !is_narrow || self.active_path.is_some();

        div()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::save))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .font_family("IBM Plex Sans")
            .text_size(px(14.))
            .pr(safe_area.right)
            .pb(covered_height)
            .pl(safe_area.left)
            .child(self.render_header(is_narrow, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .when(shows_file_tree, |this| {
                        this.child(
                            div()
                                .h_full()
                                .bg(rgb(PANEL_BACKGROUND))
                                .border_r_1()
                                .border_color(rgb(BORDER))
                                .map(|this| {
                                    if is_narrow {
                                        this.w_full()
                                    } else {
                                        this.flex_none().w(px(FILE_TREE_WIDTH))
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
                                .child(self.render_active_file(cx)),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use proto::{Envelope, EnvelopedMessage};

    const WORKSPACE_PATH: &str = "/workspace";
    const FILE_PATH: &str = "hello.txt";

    /// Plays the part of the remote server.
    struct TestServer {
        session: RpcSession,
        states: mpsc::UnboundedSender<ConnectionState>,
        requests: mpsc::UnboundedReceiver<Vec<u8>>,
        next_message_id: u32,
    }

    impl TestServer {
        fn connect(&mut self, attachment: Attachment) {
            let (sender, receiver) = mpsc::unbounded();
            // The view only learns about the attachment through the connection state.
            drop(self.session.attach(sender));
            self.requests = receiver;
            self.requests.try_recv().expect("attaching sends a request");
            self.states
                .unbounded_send(ConnectionState::Connected(attachment))
                .expect("the view observes the state");
        }

        fn receive<T: EnvelopedMessage>(&mut self) -> (u32, T) {
            let bytes = self.requests.try_recv().expect("nothing was sent");
            let envelope = Envelope::decode_from_slice(&bytes).expect("malformed envelope");
            let id = envelope.id;
            let payload = format!("{:?}", envelope.payload);
            let message = T::from_envelope(envelope)
                .unwrap_or_else(|| panic!("expected {}, but got {payload}", T::NAME));
            (id, message)
        }

        fn send(&mut self, responding_to: Option<u32>, message: impl EnvelopedMessage) {
            let envelope = message.into_envelope(self.next_message_id, responding_to, None);
            self.next_message_id += 1;
            let mut bytes = Vec::new();
            envelope.encode_to_buffer(&mut bytes).expect("encode");
            self.session.handle_message(&bytes).expect("handle message");
        }

        fn add_worktree(&mut self, worktree_id: u64, cx: &mut VisualTestContext) {
            cx.run_until_parked();
            let (request_id, request) = self.receive::<proto::AddWorktree>();
            assert_eq!(request.path, WORKSPACE_PATH);
            self.send(
                Some(request_id),
                proto::AddWorktreeResponse {
                    worktree_id,
                    canonicalized_path: WORKSPACE_PATH.into(),
                    ..Default::default()
                },
            );
            self.send(
                None,
                proto::UpdateWorktree {
                    worktree_id,
                    updated_entries: vec![proto::Entry {
                        id: 1,
                        path: FILE_PATH.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            );
            cx.run_until_parked();
        }

        fn serve_buffer(&mut self, buffer_id: u64, text: &str, cx: &mut VisualTestContext) {
            cx.run_until_parked();
            let (request_id, request) = self.receive::<proto::OpenBufferByPath>();
            assert_eq!(request.path, FILE_PATH);
            self.send(Some(request_id), proto::OpenBufferResponse { buffer_id });
            for variant in [
                BufferVariant::State(proto::BufferState {
                    id: buffer_id,
                    base_text: text.into(),
                    saved_version: vec![proto::VectorClockEntry {
                        replica_id: 0,
                        timestamp: 1,
                    }],
                    ..Default::default()
                }),
                BufferVariant::Chunk(proto::BufferChunk {
                    buffer_id,
                    operations: Vec::new(),
                    is_last: true,
                }),
            ] {
                self.send(
                    None,
                    proto::CreateBufferForPeer {
                        variant: Some(variant),
                        ..Default::default()
                    },
                );
            }
            cx.run_until_parked();
        }
    }

    fn build_view(
        cx: &mut TestAppContext,
    ) -> (TestServer, Entity<WorkspaceView>, &mut VisualTestContext) {
        cx.update(|cx| {
            crate::text_input::bind_keys(cx);
            bind_keys(cx);
        });
        let session = RpcSession::new(1000);
        let (states, state_receiver) = mpsc::unbounded();
        let mut server = TestServer {
            session: session.clone(),
            states,
            requests: mpsc::unbounded().1,
            next_message_id: 10,
        };
        let (view, cx) = cx.add_window_view(|window, cx| {
            WorkspaceView::new(
                session,
                state_receiver,
                || {},
                WORKSPACE_PATH.into(),
                window,
                cx,
            )
        });
        server.connect(Attachment::New);
        server.add_worktree(1, cx);
        (server, view, cx)
    }

    fn open_file(
        server: &mut TestServer,
        view: &Entity<WorkspaceView>,
        text: &str,
        cx: &mut VisualTestContext,
    ) {
        view.update_in(cx, |view, window, cx| {
            let file_tree = view.file_trees.get(&1).expect("no file tree");
            let row = file_tree.visible_rows().remove(0);
            view.click_row(&row, window, cx);
        });
        server.serve_buffer(7, text, cx);
    }

    fn with_open_file<R>(
        view: &Entity<WorkspaceView>,
        cx: &mut VisualTestContext,
        read: impl FnOnce(&OpenBuffer, &str) -> R,
    ) -> R {
        view.read_with(cx, |view, cx| {
            let Some(OpenFile::Open(open)) = view.files.get(FILE_PATH) else {
                panic!("the file is not open");
            };
            assert_eq!(open.editor.read(cx).content().as_ref(), open.buffer.text());
            read(open, open.editor.read(cx).content())
        })
    }

    #[gpui::test]
    fn test_editing_and_saving(cx: &mut TestAppContext) {
        let (mut server, view, cx) = build_view(cx);
        open_file(&mut server, &view, "안녕\n", cx);
        with_open_file(&view, cx, |open, text| {
            assert_eq!(text, "안녕\n");
            assert!(!open.buffer.is_dirty());
        });

        // Opening the file focused its editor.
        cx.simulate_keystrokes("end enter cmd-s");
        cx.run_until_parked();
        let (update_id, update) = server.receive::<proto::UpdateBuffer>();
        assert_eq!((update.buffer_id, update.operations.len()), (7, 1));
        let (save_id, save) = server.receive::<proto::SaveBuffer>();
        server.send(Some(update_id), proto::Ack {});
        server.send(
            Some(save_id),
            proto::BufferSaved {
                buffer_id: 7,
                version: save.version,
                ..Default::default()
            },
        );
        cx.run_until_parked();
        with_open_file(&view, cx, |open, text| {
            assert_eq!(text, "안녕\n\n");
            assert_eq!(open.save_status, SaveStatus::Saved);
            assert!(!open.buffer.is_dirty());
            assert!(open.buffer.pending_operations().is_empty());
        });
    }

    #[gpui::test]
    fn test_changes_on_disk_reload_only_unmodified_files(cx: &mut TestAppContext) {
        let (mut server, view, cx) = build_view(cx);
        open_file(&mut server, &view, "one", cx);
        let file_update = |seconds| proto::UpdateBufferFile {
            buffer_id: 7,
            file: Some(proto::File {
                mtime: Some(proto::Timestamp { seconds, nanos: 0 }),
                ..Default::default()
            }),
            ..Default::default()
        };
        server.send(None, file_update(5));
        cx.run_until_parked();
        let (_, request) = server.receive::<proto::ReloadBuffers>();
        assert_eq!(request.buffer_ids, [7]);

        cx.simulate_keystrokes("enter");
        server.send(None, file_update(6));
        cx.run_until_parked();
        server
            .requests
            .try_recv()
            .expect_err("reloading would discard the changes");
        with_open_file(&view, cx, |open, _| {
            assert_eq!(open.save_status, SaveStatus::Conflict);
        });
    }

    #[gpui::test]
    fn test_failed_save_is_shown_and_can_be_retried(cx: &mut TestAppContext) {
        let (mut server, view, cx) = build_view(cx);
        open_file(&mut server, &view, "a", cx);
        cx.simulate_keystrokes("enter cmd-s");
        cx.run_until_parked();
        let (update_id, _) = server.receive::<proto::UpdateBuffer>();
        let (save_id, _) = server.receive::<proto::SaveBuffer>();
        server.send(Some(update_id), proto::Ack {});
        server.send(
            Some(save_id),
            proto::Error {
                message: "disk full".into(),
                ..Default::default()
            },
        );
        cx.run_until_parked();
        with_open_file(&view, cx, |open, _| {
            assert!(open.status().0.contains("disk full"));
            assert!(open.buffer.is_dirty());
        });

        cx.simulate_keystrokes("ctrl-s");
        cx.run_until_parked();
        server.receive::<proto::UpdateBuffer>();
        server.receive::<proto::SaveBuffer>();
    }

    #[gpui::test]
    fn test_reset_keeps_unsaved_changes(cx: &mut TestAppContext) {
        let (mut server, view, cx) = build_view(cx);
        open_file(&mut server, &view, "one", cx);
        cx.simulate_keystrokes("end enter");

        server.connect(Attachment::Reset);
        server.add_worktree(2, cx);
        server.serve_buffer(8, "one", cx);
        with_open_file(&view, cx, |open, text| {
            assert_eq!(text, "one\n");
            assert_eq!(open.buffer.id(), 8);
            assert!(open.buffer.is_dirty());
            assert_eq!(open.save_status, SaveStatus::Idle);
        });

        server.connect(Attachment::Reset);
        server.add_worktree(3, cx);
        server.serve_buffer(9, "changed elsewhere", cx);
        with_open_file(&view, cx, |open, text| {
            assert_eq!(text, "one\n");
            assert_eq!(open.save_status, SaveStatus::Conflict);
        });
    }

    #[gpui::test]
    fn test_reset_reloads_unmodified_files(cx: &mut TestAppContext) {
        let (mut server, view, cx) = build_view(cx);
        open_file(&mut server, &view, "one", cx);
        server.connect(Attachment::Reset);
        server.add_worktree(2, cx);
        server.serve_buffer(8, "two", cx);
        with_open_file(&view, cx, |open, text| {
            assert_eq!(text, "two");
            assert!(!open.buffer.is_dirty());
        });
    }

    #[gpui::test]
    fn test_resuming_keeps_buffers(cx: &mut TestAppContext) {
        let (mut server, view, cx) = build_view(cx);
        open_file(&mut server, &view, "one", cx);
        server.connect(Attachment::Resumed);
        cx.run_until_parked();
        server
            .requests
            .try_recv()
            .expect_err("resuming needs no requests");
        with_open_file(&view, cx, |open, _| assert_eq!(open.buffer.id(), 7));
    }

    #[gpui::test]
    fn test_worktrees_of_earlier_pages_are_removed(cx: &mut TestAppContext) {
        let (mut server, _view, cx) = build_view(cx);
        let worktree = |id, path: &str| proto::WorktreeMetadata {
            id,
            abs_path: path.into(),
            ..Default::default()
        };
        server.send(
            None,
            proto::UpdateProject {
                worktrees: vec![
                    worktree(1, WORKSPACE_PATH),
                    worktree(5, WORKSPACE_PATH),
                    worktree(6, "/other"),
                ],
                ..Default::default()
            },
        );
        cx.run_until_parked();
        let (_, request) = server.receive::<proto::RemoveWorktree>();
        assert_eq!(request.worktree_id, 5);
        server
            .requests
            .try_recv()
            .expect_err("only one worktree is removed");
    }
}
