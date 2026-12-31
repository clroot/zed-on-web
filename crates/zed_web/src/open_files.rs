use std::{collections::HashSet, path::PathBuf};

use anyhow::Result;
use editor::Editor;
use gpui::{App, AppContext as _, AsyncWindowContext, Entity, Focusable as _};
use language::Buffer;
use project::ProjectPath;
use workspace::{ItemHandle, OpenOptions, OpenVisible, Workspace};

/// What carries over when the project is opened again, because the server lost its state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenFiles {
    files: Vec<OpenFile>,
    active_index: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenFile {
    /// `None` for buffers that were never saved.
    path: Option<PathBuf>,
    unsaved_text: Option<String>,
}

impl OpenFiles {
    pub fn capture(workspace: &Workspace, cx: &App) -> Self {
        let project = workspace.project().read(cx);
        let absolute_path = |buffer: &Buffer| {
            let file = buffer.file()?;
            let path = ProjectPath {
                worktree_id: file.worktree_id(cx),
                path: file.path().clone(),
            };
            project.absolute_path(&path, cx)
        };
        let active_buffer = workspace
            .active_item(cx)
            .and_then(|item| singleton_buffer(&*item, cx));

        let mut this = Self::default();
        let mut captured = HashSet::new();
        let tabs = workspace
            .items(cx)
            .filter_map(|item| singleton_buffer(&**item, cx));
        // Edits made in search results and diffs belong to files that may have no tab.
        let edited = project
            .opened_buffers(cx)
            .into_iter()
            .filter(|buffer| buffer.read(cx).file().is_some())
            .filter(|buffer| buffer.read(cx).has_unsaved_edits());
        for buffer in tabs.chain(edited) {
            if !captured.insert(buffer.entity_id()) {
                continue;
            }
            let path = absolute_path(buffer.read(cx));
            // Not `is_dirty`, which ignores the changes once losing the connection has made the
            // buffer read-only.
            let unsaved_text = buffer
                .read(cx)
                .has_unsaved_edits()
                .then(|| buffer.read(cx).text());
            if path.is_none() && unsaved_text.is_none() {
                continue;
            }
            if active_buffer.as_ref() == Some(&buffer) {
                this.active_index = Some(this.files.len());
            }
            this.files.push(OpenFile { path, unsaved_text });
        }
        this
    }

    /// Opens the files in a new workspace. Files that can't be opened are reported there, and
    /// their unsaved changes end up in new, untitled buffers.
    pub async fn restore(
        self,
        workspace: &Entity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let mut active_item = None;
        for (index, file) in self.files.into_iter().enumerate() {
            let item = restore_file(file, workspace, cx).await?;
            if Some(index) == self.active_index {
                active_item = item;
            }
        }
        workspace.update_in(cx, |workspace, window, cx| {
            if let Some(item) = active_item {
                workspace.activate_item(&*item, true, true, window, cx);
            } else {
                let focus_handle = workspace.active_pane().focus_handle(cx);
                window.focus(&focus_handle, cx);
            }
        })
    }
}

async fn restore_file(
    file: OpenFile,
    workspace: &Entity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<Option<Box<dyn ItemHandle>>> {
    if let Some(path) = file.path {
        let opening = workspace.update_in(cx, |workspace, window, cx| {
            let options = OpenOptions {
                visible: Some(OpenVisible::None),
                focus: Some(false),
                ..Default::default()
            };
            workspace.open_abs_path(path.clone(), options, window, cx)
        })?;
        match opening.await {
            Ok(item) => {
                let buffer = cx.update(|_, cx| singleton_buffer(&*item, cx))?;
                match (buffer, file.unsaved_text) {
                    (Some(buffer), Some(text)) => {
                        buffer.update(cx, |buffer, cx| {
                            if buffer.text() != text {
                                buffer.set_text(text, cx);
                            }
                        });
                        return Ok(Some(item));
                    }
                    (_, None) => return Ok(Some(item)),
                    (None, Some(text)) => {
                        return open_untitled(text, workspace, cx).await.map(Some);
                    }
                }
            }
            Err(error) => {
                log::error!("could not reopen {}: {error:#}", path.display());
                workspace.update(cx, |workspace, cx| {
                    workspace.show_error(
                        format!("Could not reopen {}: {error:#}", path.display()),
                        cx,
                    )
                });
            }
        }
    }
    match file.unsaved_text {
        Some(text) => open_untitled(text, workspace, cx).await.map(Some),
        None => Ok(None),
    }
}

async fn open_untitled(
    text: String,
    workspace: &Entity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<Box<dyn ItemHandle>> {
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let buffer = project
        .update(cx, |project, cx| project.create_buffer(None, true, cx))
        .await?;
    buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
    workspace.update_in(cx, |workspace, window, cx| {
        let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
        let item: Box<dyn ItemHandle> = Box::new(editor);
        workspace.add_item_to_active_pane(item.boxed_clone(), None, false, window, cx);
        item
    })
}

fn singleton_buffer(item: &dyn ItemHandle, cx: &App) -> Option<Entity<Buffer>> {
    let editor = item.act_as::<Editor>(cx)?;
    editor.read(cx).buffer().read(cx).as_singleton()
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use super::*;
    use fs::{FakeFs, Fs as _};
    use gpui::{TestAppContext, VisualTestContext, WindowHandle};
    use language::Capability;
    use project::Project;
    use serde_json::json;
    use util::path;
    use workspace::{AppState, MultiWorkspace, SaveIntent};

    async fn build_workspace(
        file_system: &Arc<FakeFs>,
        cx: &mut TestAppContext,
    ) -> (WindowHandle<MultiWorkspace>, Entity<Workspace>) {
        let project =
            Project::test(file_system.clone(), [Path::new(path!("/workspace"))], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("no window");
        cx.run_until_parked();
        (window, workspace)
    }

    async fn build_file_system(cx: &mut TestAppContext) -> Arc<FakeFs> {
        cx.update(|cx| {
            let app_state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            workspace::init(app_state, cx);
        });
        let file_system = FakeFs::new(cx.executor());
        file_system
            .insert_tree(
                path!("/workspace"),
                json!({ "hello.txt": "안녕\n", "other.txt": "other\n" }),
            )
            .await;
        file_system
    }

    async fn open(
        workspace: &Entity<Workspace>,
        path: &str,
        cx: &mut VisualTestContext,
    ) -> Entity<Buffer> {
        let item = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_abs_path(path.into(), OpenOptions::default(), window, cx)
            })
            .await
            .expect("could not open the file");
        cx.update(|_, cx| singleton_buffer(&*item, cx))
            .expect("not a text file")
    }

    async fn restore(
        open_files: OpenFiles,
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) {
        let workspace = workspace.clone();
        cx.update(|window, cx| {
            window.spawn(cx, async move |cx| open_files.restore(&workspace, cx).await)
        })
        .await
        .expect("could not restore the files");
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_unsaved_changes_survive_reopening_the_project(cx: &mut TestAppContext) {
        let file_system = build_file_system(cx).await;
        let (window, workspace) = build_workspace(&file_system, cx).await;
        let first_cx = &mut VisualTestContext::from_window(window.into(), cx);
        let buffer = open(&workspace, path!("/workspace/hello.txt"), first_cx).await;
        open(&workspace, path!("/workspace/other.txt"), first_cx).await;
        open(&workspace, path!("/workspace/hello.txt"), first_cx).await;
        buffer.update(first_cx, |buffer, cx| {
            buffer.edit([(0..0, "한글 ")], None, cx);
            // The project does this when it loses its connection.
            buffer.set_capability(Capability::ReadOnly, cx);
        });
        let open_files = workspace.read_with(first_cx, OpenFiles::capture);
        assert_eq!(
            open_files,
            OpenFiles {
                files: vec![
                    OpenFile {
                        path: Some(path!("/workspace/hello.txt").into()),
                        unsaved_text: Some("한글 안녕\n".into()),
                    },
                    OpenFile {
                        path: Some(path!("/workspace/other.txt").into()),
                        unsaved_text: None,
                    },
                ],
                active_index: Some(0),
            }
        );

        let (window, workspace) = build_workspace(&file_system, cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        restore(open_files.clone(), &workspace, cx).await;
        assert_eq!(workspace.read_with(cx, OpenFiles::capture), open_files);

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
            .await
            .expect("could not save");
        let text = file_system
            .load(Path::new(path!("/workspace/hello.txt")))
            .await;
        assert_eq!(text.expect("no file"), "한글 안녕\n");
    }

    #[gpui::test]
    async fn test_unsaved_changes_of_a_missing_file_become_untitled(cx: &mut TestAppContext) {
        let file_system = build_file_system(cx).await;
        let (window, workspace) = build_workspace(&file_system, cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let open_files = OpenFiles {
            files: vec![OpenFile {
                path: Some(path!("/missing/directory/file.txt").into()),
                unsaved_text: Some("kept".into()),
            }],
            active_index: Some(0),
        };
        restore(open_files, &workspace, cx).await;
        let restored = workspace.read_with(cx, OpenFiles::capture);
        assert_eq!(restored.files.len(), 1);
        assert_eq!(restored.files[0].unsaved_text.as_deref(), Some("kept"));
    }
}
