use std::collections::{BTreeSet, HashMap, HashSet};

/// The files of a worktree, kept up to date with `UpdateWorktree` messages.
#[derive(Default)]
pub struct FileTree {
    entries: HashMap<u64, proto::Entry>,
    children: HashMap<String, BTreeSet<ChildKey>>,
    expanded_paths: HashSet<String>,
}

/// Sorts directories before files, and then by name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ChildKey {
    is_file: bool,
    lowercase_name: String,
    name: String,
    id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTreeRow {
    pub id: u64,
    pub path: String,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub is_expanded: bool,
    pub is_ignored: bool,
}

impl FileTree {
    pub fn apply_update(&mut self, update: proto::UpdateWorktree) {
        for id in update.removed_entries {
            self.remove_entry(id);
        }
        for entry in update.updated_entries {
            // An entry keeps its id when it is renamed.
            self.remove_entry(entry.id);
            if let Some((parent_path, key)) = child_key(&entry) {
                self.children.entry(parent_path).or_default().insert(key);
            }
            self.entries.insert(entry.id, entry);
        }
    }

    fn remove_entry(&mut self, id: u64) {
        let Some(entry) = self.entries.remove(&id) else {
            return;
        };
        if let Some((parent_path, key)) = child_key(&entry)
            && let Some(siblings) = self.children.get_mut(&parent_path)
        {
            siblings.remove(&key);
            if siblings.is_empty() {
                self.children.remove(&parent_path);
            }
        }
    }

    /// Expands or collapses a directory. Returns whether the server has yet to load its contents,
    /// which it only does on request for directories that git ignores.
    pub fn toggle_expanded(&mut self, id: u64) -> bool {
        let Some(entry) = self.entries.get(&id).filter(|entry| entry.is_dir) else {
            return false;
        };
        if self.expanded_paths.remove(&entry.path) {
            return false;
        }
        self.expanded_paths.insert(entry.path.clone());
        entry.is_unloaded
    }

    /// The entries whose parent directories are all expanded, from top to bottom.
    pub fn visible_rows(&self) -> Vec<FileTreeRow> {
        let mut rows = Vec::new();
        let mut pending = self.children_in_reverse("", 0).collect::<Vec<_>>();
        while let Some((id, depth)) = pending.pop() {
            let Some(entry) = self.entries.get(&id) else {
                continue;
            };
            let is_expanded = entry.is_dir && self.expanded_paths.contains(&entry.path);
            if is_expanded {
                pending.extend(self.children_in_reverse(&entry.path, depth + 1));
            }
            rows.push(FileTreeRow {
                id,
                name: file_name(&entry.path).to_string(),
                path: entry.path.clone(),
                depth,
                is_dir: entry.is_dir,
                is_expanded,
                is_ignored: entry.is_ignored,
            });
        }
        rows
    }

    fn children_in_reverse(&self, path: &str, depth: usize) -> impl Iterator<Item = (u64, usize)> {
        self.children
            .get(path)
            .into_iter()
            .flat_map(|children| children.iter().rev())
            .map(move |child| (child.id, depth))
    }
}

/// Returns `None` for the root, which has no parent.
fn child_key(entry: &proto::Entry) -> Option<(String, ChildKey)> {
    if entry.path.is_empty() {
        return None;
    }
    let name = file_name(&entry.path);
    let parent_path = entry
        .path
        .rsplit_once('/')
        .map_or("", |(parent_path, _)| parent_path);
    Some((
        parent_path.to_string(),
        ChildKey {
            is_file: !entry.is_dir,
            lowercase_name: name.to_lowercase(),
            name: name.to_string(),
            id: entry.id,
        },
    ))
}

pub fn file_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, path: &str, is_dir: bool) -> proto::Entry {
        proto::Entry {
            id,
            path: path.into(),
            is_dir,
            ..Default::default()
        }
    }

    fn visible_paths(tree: &FileTree) -> Vec<String> {
        tree.visible_rows()
            .into_iter()
            .map(|row| format!("{}{}", "  ".repeat(row.depth), row.name))
            .collect()
    }

    fn build_tree() -> FileTree {
        let mut tree = FileTree::default();
        // Children may arrive before their parents.
        tree.apply_update(proto::UpdateWorktree {
            updated_entries: vec![
                entry(6, "src/nested/deep.rs", false),
                entry(5, "src/main.rs", false),
                entry(3, "Zebra.txt", false),
                entry(2, "apple.txt", false),
            ],
            ..Default::default()
        });
        tree.apply_update(proto::UpdateWorktree {
            updated_entries: vec![
                entry(1, "", true),
                entry(4, "src", true),
                entry(7, "src/nested", true),
            ],
            ..Default::default()
        });
        tree
    }

    #[test]
    fn test_directories_come_first_and_expand() {
        let mut tree = build_tree();
        assert_eq!(visible_paths(&tree), ["src", "apple.txt", "Zebra.txt"]);
        assert!(!tree.toggle_expanded(4));
        assert!(!tree.toggle_expanded(7));
        assert!(!tree.toggle_expanded(2));
        assert_eq!(
            visible_paths(&tree),
            [
                "src",
                "  nested",
                "    deep.rs",
                "  main.rs",
                "apple.txt",
                "Zebra.txt"
            ]
        );
        tree.toggle_expanded(4);
        assert_eq!(visible_paths(&tree), ["src", "apple.txt", "Zebra.txt"]);
    }

    #[test]
    fn test_renames_and_removals() {
        let mut tree = build_tree();
        tree.apply_update(proto::UpdateWorktree {
            updated_entries: vec![entry(2, "src/apple.txt", false)],
            removed_entries: vec![3],
            ..Default::default()
        });
        tree.toggle_expanded(4);
        assert_eq!(
            visible_paths(&tree),
            ["src", "  nested", "  apple.txt", "  main.rs"]
        );
    }

    #[test]
    fn test_expanding_unloaded_directory_asks_for_contents() {
        let mut tree = FileTree::default();
        tree.apply_update(proto::UpdateWorktree {
            updated_entries: vec![proto::Entry {
                is_unloaded: true,
                ..entry(1, "node_modules", true)
            }],
            ..Default::default()
        });
        assert!(tree.toggle_expanded(1));
        assert!(!tree.toggle_expanded(1));
    }
}
