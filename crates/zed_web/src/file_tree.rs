use std::{collections::HashSet, sync::Arc};

use project::{Entry, ProjectEntryId};
use util::rel_path::RelPath;
use worktree::Snapshot;

/// Which directories of a worktree are expanded.
#[derive(Default)]
pub struct FileTree {
    expanded_directories: HashSet<ProjectEntryId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTreeRow {
    pub id: ProjectEntryId,
    pub path: Arc<RelPath>,
    pub depth: usize,
    pub is_directory: bool,
    pub is_expanded: bool,
    pub is_ignored: bool,
}

impl FileTreeRow {
    pub fn name(&self) -> &str {
        file_name(&self.path)
    }
}

impl FileTree {
    /// Returns whether the directory is expanded now.
    pub fn toggle_expanded(&mut self, id: ProjectEntryId) -> bool {
        if self.expanded_directories.remove(&id) {
            return false;
        }
        self.expanded_directories.insert(id)
    }

    /// The entries whose parent directories are all expanded, from top to bottom.
    pub fn visible_rows(&self, worktree: &Snapshot) -> Vec<FileTreeRow> {
        let mut rows = Vec::new();
        let mut pending = children_in_reverse(worktree, RelPath::empty(), 0);
        while let Some((entry, depth)) = pending.pop() {
            let is_directory = entry.is_dir();
            let is_expanded = is_directory && self.expanded_directories.contains(&entry.id);
            if is_expanded {
                pending.extend(children_in_reverse(worktree, &entry.path, depth + 1));
            }
            rows.push(FileTreeRow {
                id: entry.id,
                path: entry.path.clone(),
                depth,
                is_directory,
                is_expanded,
                is_ignored: entry.is_ignored,
            });
        }
        rows
    }
}

/// Puts directories last, which makes them come first once the order is reversed again.
fn children_in_reverse<'a>(
    worktree: &'a Snapshot,
    path: &'a RelPath,
    depth: usize,
) -> Vec<(&'a Entry, usize)> {
    let mut children = worktree.child_entries(path).collect::<Vec<_>>();
    children.sort_by_cached_key(|entry| {
        let name = file_name(&entry.path);
        std::cmp::Reverse((!entry.is_dir(), name.to_lowercase(), name.to_string()))
    });
    children.into_iter().map(|entry| (entry, depth)).collect()
}

pub fn file_name(path: &RelPath) -> &str {
    path.file_name().unwrap_or_default()
}
