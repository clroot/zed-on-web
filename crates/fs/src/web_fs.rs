use crate::{
    CopyOptions, CreateOptions, FileHandle, FileLock, FileLockKind, Fs, JobEventReceiver, MTime,
    Metadata, PathEvent, PathEventKind, ReadSeek, RemoveOptions, RenameOptions, TrashId,
    TrashRestoreError, Watcher,
};
use anyhow::{Context as _, Result, bail};
use collections::{BTreeMap, HashMap};
use futures::{
    AsyncRead, AsyncReadExt as _, Stream,
    channel::{mpsc, oneshot},
    stream,
};
use git::repository::GitRepository;
use parking_lot::Mutex;
use rope::Rope;
use slotmap::SlotMap;
use std::{
    io,
    ops::Bound,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use text::LineEnding;
use util::paths::normalize_path;

/// A file system that lives in memory, because browsers give no access to the real one.
///
/// It starts out with an empty root directory and is lost when the page is closed. It has no
/// symlinks and cannot run git.
pub struct WebFs {
    state: Arc<Mutex<WebFsState>>,
}

struct WebFsState {
    entries: BTreeMap<PathBuf, Entry>,
    next_inode: u64,
    watches: Vec<Watch>,
    locks: HashMap<PathBuf, LockState>,
    trash: SlotMap<TrashId, TrashedTree>,
}

#[derive(Clone)]
struct Entry {
    inode: u64,
    mtime: MTime,
    /// `None` for directories.
    content: Option<Arc<[u8]>>,
}

struct Watch {
    paths: Arc<Mutex<Vec<PathBuf>>>,
    events: mpsc::UnboundedSender<Vec<PathEvent>>,
}

#[derive(Default)]
struct LockState {
    shared_count: usize,
    is_exclusive: bool,
    waiters: Vec<oneshot::Sender<()>>,
}

struct TrashedTree {
    path: PathBuf,
    entries: Vec<(PathBuf, Entry)>,
}

fn error(kind: io::ErrorKind, path: &Path) -> anyhow::Error {
    io::Error::new(kind, format!("{kind}: {}", path.display())).into()
}

fn now() -> MTime {
    let elapsed = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .unwrap_or_default();
    MTime(UNIX_EPOCH + elapsed)
}

fn absolute(path: &Path) -> PathBuf {
    normalize_path(&Path::new("/").join(path))
}

impl WebFsState {
    fn entry(&self, path: &Path) -> Result<&Entry> {
        self.entries
            .get(path)
            .ok_or_else(|| error(io::ErrorKind::NotFound, path))
    }

    fn content(&self, path: &Path) -> Result<Arc<[u8]>> {
        self.entry(path)?
            .content
            .clone()
            .ok_or_else(|| error(io::ErrorKind::IsADirectory, path))
    }

    fn is_dir(&self, path: &Path) -> bool {
        self.entries
            .get(path)
            .is_some_and(|entry| entry.content.is_none())
    }

    fn ensure_parent_is_dir(&self, path: &Path) -> Result<()> {
        match path.parent() {
            Some(parent) if self.entry(parent)?.content.is_some() => {
                Err(error(io::ErrorKind::NotADirectory, parent))
            }
            _ => Ok(()),
        }
    }

    fn insert(&mut self, path: PathBuf, content: Option<Arc<[u8]>>) {
        let existing_inode = self.entries.get(&path).map(|entry| entry.inode);
        let inode = existing_inode.unwrap_or_else(|| {
            self.next_inode += 1;
            self.next_inode
        });
        self.entries.insert(
            path.clone(),
            Entry {
                inode,
                mtime: now(),
                content,
            },
        );
        self.emit([(
            path,
            if existing_inode.is_some() {
                PathEventKind::Changed
            } else {
                PathEventKind::Created
            },
        )]);
    }

    fn create_dir(&mut self, path: &Path) -> Result<()> {
        let mut missing = Vec::new();
        for ancestor in path.ancestors() {
            match self.entries.get(ancestor) {
                Some(entry) if entry.content.is_none() => break,
                Some(_) => return Err(error(io::ErrorKind::NotADirectory, ancestor)),
                None => missing.push(ancestor.to_path_buf()),
            }
        }
        for path in missing.into_iter().rev() {
            self.insert(path, None);
        }
        Ok(())
    }

    fn write_file(&mut self, path: PathBuf, content: impl Into<Arc<[u8]>>) -> Result<()> {
        self.ensure_parent_is_dir(&path)?;
        if self.is_dir(&path) {
            return Err(error(io::ErrorKind::IsADirectory, &path));
        }
        self.insert(path, Some(content.into()));
        Ok(())
    }

    /// The paths of the entry and of everything in it.
    fn tree(&self, path: &Path) -> Vec<PathBuf> {
        self.entries
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .map(|(descendant, _)| descendant)
            .take_while(|descendant| descendant.starts_with(path))
            .cloned()
            .collect()
    }

    fn remove_tree(&mut self, path: &Path) -> Vec<(PathBuf, Entry)> {
        self.tree(path)
            .into_iter()
            .filter_map(|path| self.entries.remove_entry(&path))
            .collect()
    }

    fn emit(&mut self, events: impl IntoIterator<Item = (PathBuf, PathEventKind)>) {
        let events = events
            .into_iter()
            .map(|(path, kind)| PathEvent {
                path,
                kind: Some(kind),
            })
            .collect::<Vec<_>>();
        self.watches.retain(|watch| {
            let paths = watch.paths.lock();
            let events = events
                .iter()
                .filter(|event| paths.iter().any(|path| event.path.starts_with(path)))
                .cloned()
                .collect::<Vec<_>>();
            if events.is_empty() {
                !watch.events.is_closed()
            } else {
                watch.events.unbounded_send(events).is_ok()
            }
        });
    }
}

struct WebWatcher {
    paths: Arc<Mutex<Vec<PathBuf>>>,
}

impl Watcher for WebWatcher {
    fn add(&self, path: &Path) -> Result<()> {
        let path = absolute(path);
        let mut paths = self.paths.lock();
        if !paths.contains(&path) {
            paths.push(path);
        }
        Ok(())
    }

    fn remove(&self, path: &Path) -> Result<()> {
        let path = absolute(path);
        self.paths.lock().retain(|watched| *watched != path);
        Ok(())
    }
}

struct WebFileHandle {
    state: Arc<Mutex<WebFsState>>,
    inode: u64,
}

impl std::fmt::Debug for WebFileHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WebFileHandle")
            .field("inode", &self.inode)
            .finish_non_exhaustive()
    }
}

impl FileHandle for WebFileHandle {
    fn current_path(&self, _: &Arc<dyn Fs>) -> Result<PathBuf> {
        self.state
            .lock()
            .entries
            .iter()
            .find(|(_, entry)| entry.inode == self.inode)
            .map(|(path, _)| path.clone())
            .context("file was deleted")
    }
}

struct WebFileLock {
    state: Arc<Mutex<WebFsState>>,
    path: PathBuf,
    kind: FileLockKind,
}

impl Drop for WebFileLock {
    fn drop(&mut self) {
        let mut state = self.state.lock();
        let Some(lock) = state.locks.get_mut(&self.path) else {
            return;
        };
        match self.kind {
            FileLockKind::Shared => lock.shared_count -= 1,
            FileLockKind::Exclusive => lock.is_exclusive = false,
        }
        if lock.shared_count == 0 {
            // Dropping the senders wakes everyone who waits for the lock.
            state.locks.remove(&self.path);
        }
    }
}

impl WebFs {
    pub fn new() -> Arc<Self> {
        let mut state = WebFsState {
            entries: BTreeMap::default(),
            next_inode: 0,
            watches: Vec::new(),
            locks: HashMap::default(),
            trash: SlotMap::with_key(),
        };
        state.insert(PathBuf::from("/"), None);
        Arc::new(Self {
            state: Arc::new(Mutex::new(state)),
        })
    }

    /// Takes the lock, or returns a receiver that resolves once it is worth trying again.
    fn lock_or_wait(
        &self,
        path: &Path,
        kind: FileLockKind,
    ) -> Result<std::result::Result<FileLock, oneshot::Receiver<()>>> {
        let path = absolute(path);
        let mut state = self.state.lock();
        if !state.entries.contains_key(&path) {
            state.write_file(path.clone(), Vec::new())?;
        }
        let lock = state.locks.entry(path.clone()).or_default();
        let is_available = !lock.is_exclusive
            && match kind {
                FileLockKind::Shared => true,
                FileLockKind::Exclusive => lock.shared_count == 0,
            };
        if !is_available {
            let (sender, receiver) = oneshot::channel();
            lock.waiters.push(sender);
            return Ok(Err(receiver));
        }
        match kind {
            FileLockKind::Shared => lock.shared_count += 1,
            FileLockKind::Exclusive => lock.is_exclusive = true,
        }
        Ok(Ok(FileLock::new(WebFileLock {
            state: self.state.clone(),
            path,
            kind,
        })))
    }
}

#[async_trait::async_trait]
impl Fs for WebFs {
    async fn create_dir(&self, path: &Path) -> Result<()> {
        self.state.lock().create_dir(&absolute(path))
    }

    async fn create_symlink(&self, _path: &Path, _target: PathBuf) -> Result<()> {
        bail!("symlinks are not supported in the browser")
    }

    async fn create_file(&self, path: &Path, options: CreateOptions) -> Result<()> {
        let path = absolute(path);
        let mut state = self.state.lock();
        if state.entries.contains_key(&path) && !options.overwrite {
            if options.ignore_if_exists {
                return Ok(());
            }
            return Err(error(io::ErrorKind::AlreadyExists, &path));
        }
        state.write_file(path, Vec::new())
    }

    async fn create_file_with(
        &self,
        path: &Path,
        content: Pin<&mut (dyn AsyncRead + Send)>,
    ) -> Result<()> {
        let mut content = content;
        let mut bytes = Vec::new();
        content.read_to_end(&mut bytes).await?;
        self.state.lock().write_file(absolute(path), bytes)
    }

    #[cfg(not(target_family = "wasm"))]
    async fn extract_tar_file(
        &self,
        _path: &Path,
        _content: async_tar::Archive<Pin<&mut (dyn AsyncRead + Send)>>,
    ) -> Result<()> {
        bail!("archives are not supported in the browser")
    }

    async fn copy_file(&self, source: &Path, target: &Path, options: CopyOptions) -> Result<()> {
        let target = absolute(target);
        let mut state = self.state.lock();
        if state.entries.contains_key(&target) && !options.overwrite {
            if options.ignore_if_exists {
                return Ok(());
            }
            return Err(error(io::ErrorKind::AlreadyExists, &target));
        }
        let content = state.content(&absolute(source))?;
        state.write_file(target, content)
    }

    async fn rename(&self, source: &Path, target: &Path, options: RenameOptions) -> Result<()> {
        let source = absolute(source);
        let target = absolute(target);
        let mut state = self.state.lock();
        if options.create_parents
            && let Some(parent) = target.parent()
        {
            state.create_dir(parent)?;
        }
        let source_is_dir = state.entry(&source)?.content.is_none();
        state.ensure_parent_is_dir(&target)?;
        if state.entries.contains_key(&target) && !options.overwrite {
            if options.ignore_if_exists {
                return Ok(());
            }
            return Err(error(io::ErrorKind::AlreadyExists, &target));
        }
        if source == target {
            return Ok(());
        }
        if target.starts_with(&source) {
            return Err(error(io::ErrorKind::InvalidInput, &target));
        }
        if state.entries.contains_key(&target) {
            match (source_is_dir, state.is_dir(&target)) {
                (true, false) => return Err(error(io::ErrorKind::NotADirectory, &target)),
                (false, true) => return Err(error(io::ErrorKind::IsADirectory, &target)),
                (true, true) if state.tree(&target).len() > 1 => {
                    return Err(error(io::ErrorKind::DirectoryNotEmpty, &target));
                }
                _ => {}
            }
        }

        let mut events = Vec::new();
        for (path, entry) in state.remove_tree(&source) {
            let relative_path = path.strip_prefix(&source)?;
            // Joining an empty path would append a separator.
            let new_path = if relative_path == Path::new("") {
                target.clone()
            } else {
                target.join(relative_path)
            };
            let kind = if state.entries.insert(new_path.clone(), entry).is_some() {
                PathEventKind::Changed
            } else {
                PathEventKind::Created
            };
            events.push((path, PathEventKind::Removed));
            events.push((new_path, kind));
        }
        state.emit(events);
        Ok(())
    }

    async fn remove_dir(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        let path = absolute(path);
        let mut state = self.state.lock();
        if options.ignore_if_not_exists && !state.entries.contains_key(&path) {
            return Ok(());
        }
        if state.entry(&path)?.content.is_some() {
            return Err(error(io::ErrorKind::NotADirectory, &path));
        }
        if path.parent().is_none() {
            return Err(error(io::ErrorKind::PermissionDenied, &path));
        }
        if !options.recursive && state.tree(&path).len() > 1 {
            return Err(error(io::ErrorKind::DirectoryNotEmpty, &path));
        }
        let removed = state.remove_tree(&path);
        state.emit(
            removed
                .into_iter()
                .map(|(path, _)| (path, PathEventKind::Removed)),
        );
        Ok(())
    }

    async fn trash(&self, path: &Path, _options: RemoveOptions) -> Result<TrashId> {
        let path = absolute(path);
        let mut state = self.state.lock();
        state.entry(&path)?;
        if path.parent().is_none() {
            return Err(error(io::ErrorKind::PermissionDenied, &path));
        }
        let entries = state.remove_tree(&path);
        state.emit(
            entries
                .iter()
                .map(|(path, _)| (path.clone(), PathEventKind::Removed)),
        );
        Ok(state.trash.insert(TrashedTree { path, entries }))
    }

    async fn remove_file(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        let path = absolute(path);
        let mut state = self.state.lock();
        if options.ignore_if_not_exists && !state.entries.contains_key(&path) {
            return Ok(());
        }
        state.content(&path)?;
        state.entries.remove(&path);
        state.emit([(path, PathEventKind::Removed)]);
        Ok(())
    }

    async fn lock_file(&self, path: &Path, kind: FileLockKind) -> Result<FileLock> {
        loop {
            match self.lock_or_wait(path, kind)? {
                Ok(lock) => return Ok(lock),
                // The sender is dropped rather than used, so this always resolves to an error.
                Err(released) => released.await.unwrap_or_default(),
            }
        }
    }

    async fn try_lock_file(&self, path: &Path, kind: FileLockKind) -> Result<Option<FileLock>> {
        Ok(self.lock_or_wait(path, kind)?.ok())
    }

    async fn open_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>> {
        let inode = self.state.lock().entry(&absolute(path))?.inode;
        Ok(Arc::new(WebFileHandle {
            state: self.state.clone(),
            inode,
        }))
    }

    async fn open_sync(&self, path: &Path) -> Result<Box<dyn ReadSeek + Send + Sync>> {
        let content = self.state.lock().content(&absolute(path))?;
        Ok(Box::new(io::Cursor::new(content)))
    }

    async fn load_bytes(&self, path: &Path) -> Result<Vec<u8>> {
        Ok(self.state.lock().content(&absolute(path))?.to_vec())
    }

    async fn atomic_write(&self, path: PathBuf, text: String) -> Result<()> {
        self.state
            .lock()
            .write_file(absolute(&path), text.into_bytes())
    }

    async fn save(&self, path: &Path, text: &Rope, line_ending: LineEnding) -> Result<()> {
        let content = text::chunks_with_line_ending(text, line_ending).collect::<String>();
        self.write(path, content.as_bytes()).await
    }

    async fn write(&self, path: &Path, content: &[u8]) -> Result<()> {
        let path = absolute(path);
        let mut state = self.state.lock();
        if let Some(parent) = path.parent() {
            state.create_dir(parent)?;
        }
        state.write_file(path, content)
    }

    async fn canonicalize(&self, path: &Path) -> Result<PathBuf> {
        let path = absolute(path);
        self.state.lock().entry(&path)?;
        Ok(path)
    }

    async fn is_file(&self, path: &Path) -> bool {
        self.state.lock().content(&absolute(path)).is_ok()
    }

    async fn is_dir(&self, path: &Path) -> bool {
        self.state.lock().is_dir(&absolute(path))
    }

    async fn metadata(&self, path: &Path) -> Result<Option<Metadata>> {
        Ok(self
            .state
            .lock()
            .entries
            .get(&absolute(path))
            .map(|entry| Metadata {
                inode: entry.inode,
                mtime: entry.mtime,
                is_symlink: false,
                is_dir: entry.content.is_none(),
                len: entry
                    .content
                    .as_ref()
                    .map_or(0, |content| content.len() as u64),
                is_fifo: false,
                is_executable: false,
                is_writable: true,
            }))
    }

    async fn is_symlink(&self, path: &Path) -> Result<bool> {
        self.state.lock().entry(&absolute(path))?;
        Ok(false)
    }

    async fn read_link(&self, path: &Path) -> Result<PathBuf> {
        let path = absolute(path);
        self.state.lock().entry(&path)?;
        Err(error(io::ErrorKind::InvalidInput, &path))
    }

    async fn read_dir(
        &self,
        path: &Path,
    ) -> Result<Pin<Box<dyn Send + Stream<Item = Result<PathBuf>>>>> {
        let path = absolute(path);
        let state = self.state.lock();
        if state.entry(&path)?.content.is_some() {
            return Err(error(io::ErrorKind::NotADirectory, &path));
        }
        let children = state
            .tree(&path)
            .into_iter()
            .filter(|child| child.parent() == Some(&path))
            .map(Ok)
            .collect::<Vec<_>>();
        Ok(Box::pin(stream::iter(children)))
    }

    fn path_exists(&self, path: &Path) -> bool {
        self.state.lock().entries.contains_key(&absolute(path))
    }

    fn is_path_case_sensitive(&self, _path: &Path) -> bool {
        true
    }

    fn requires_poll_watcher(&self, _path: &Path) -> bool {
        false
    }

    async fn watch(
        &self,
        path: &Path,
        _latency: Duration,
    ) -> (
        Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
        Arc<dyn Watcher>,
    ) {
        let (sender, receiver) = mpsc::unbounded();
        let paths = Arc::new(Mutex::new(vec![absolute(path)]));
        self.state.lock().watches.push(Watch {
            paths: paths.clone(),
            events: sender,
        });
        (Box::pin(receiver), Arc::new(WebWatcher { paths }))
    }

    fn open_repo(
        &self,
        _abs_dot_git: &Path,
        _system_git_binary_path: Option<&Path>,
    ) -> Result<Arc<dyn GitRepository>> {
        bail!("git is not available in the browser")
    }

    async fn git_init(
        &self,
        _abs_work_directory: &Path,
        _fallback_branch_name: String,
    ) -> Result<()> {
        bail!("git is not available in the browser")
    }

    async fn git_clone(&self, _abs_work_directory: &Path, _repo_url: &str) -> Result<()> {
        bail!("git is not available in the browser")
    }

    async fn git_config(&self, _abs_work_directory: &Path, _args: Vec<String>) -> Result<String> {
        bail!("git is not available in the browser")
    }

    async fn git_command(
        &self,
        _git_binary_path: &Path,
        _abs_work_directory: &Path,
        _args: Vec<String>,
    ) -> Result<String> {
        bail!("git is not available in the browser")
    }

    fn is_fake(&self) -> bool {
        false
    }

    async fn is_case_sensitive(&self) -> bool {
        true
    }

    fn subscribe_to_jobs(&self) -> JobEventReceiver {
        // Only git clones report jobs.
        mpsc::unbounded().1
    }

    fn original_path_for_trash_id(&self, trash_id: TrashId) -> Option<PathBuf> {
        let state = self.state.lock();
        Some(state.trash.get(trash_id)?.path.clone())
    }

    async fn restore(&self, trash_id: TrashId) -> std::result::Result<PathBuf, TrashRestoreError> {
        let mut state = self.state.lock();
        let path = state
            .trash
            .get(trash_id)
            .ok_or(TrashRestoreError::AlreadyRestored)?
            .path
            .clone();
        if state.entries.contains_key(&path) {
            return Err(TrashRestoreError::Collision { path });
        }
        if let Some(parent) = path.parent() {
            state
                .create_dir(parent)
                .map_err(|error| TrashRestoreError::Unknown {
                    description: error.to_string(),
                })?;
        }
        let trashed = state
            .trash
            .remove(trash_id)
            .ok_or(TrashRestoreError::AlreadyRestored)?;
        let events = trashed
            .entries
            .iter()
            .map(|(path, _)| (path.clone(), PathEventKind::Created))
            .collect::<Vec<_>>();
        state.entries.extend(trashed.entries);
        state.emit(events);
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{FutureExt as _, StreamExt as _};

    fn error_kind<T>(result: Result<T>) -> Option<io::ErrorKind> {
        Some(result.err()?.downcast_ref::<io::Error>()?.kind())
    }

    #[gpui::test]
    async fn test_files_and_directories() {
        let fs = WebFs::new();
        let missing = fs.load(Path::new("/config/settings.json")).await;
        assert_eq!(error_kind(missing), Some(io::ErrorKind::NotFound));
        let orphan = fs.atomic_write("/config/settings.json".into(), "{}".into());
        assert_eq!(error_kind(orphan.await), Some(io::ErrorKind::NotFound));

        fs.write(Path::new("/config/settings.json"), b"{}")
            .await
            .unwrap();
        fs.write(Path::new("/config-other/file"), b"other")
            .await
            .unwrap();
        fs.write(Path::new("/config/themes/one.json"), b"1")
            .await
            .unwrap();
        assert_eq!(
            fs.load(Path::new("/config/settings.json")).await.unwrap(),
            "{}"
        );
        let children = fs.read_dir(Path::new("/config")).await.unwrap();
        assert_eq!(
            children
                .filter_map(|child| async { child.ok() })
                .collect::<Vec<_>>()
                .await,
            [
                PathBuf::from("/config/settings.json"),
                PathBuf::from("/config/themes")
            ]
        );

        let handle = fs
            .open_handle(Path::new("/config/settings.json"))
            .await
            .unwrap();
        fs.rename(
            Path::new("/config"),
            Path::new("/renamed"),
            RenameOptions::default(),
        )
        .await
        .unwrap();
        let dyn_fs: Arc<dyn Fs> = fs.clone();
        assert_eq!(
            handle.current_path(&dyn_fs).unwrap(),
            Path::new("/renamed/settings.json")
        );
        assert!(!fs.is_dir(Path::new("/config")).await);
        assert!(fs.is_file(Path::new("/config-other/file")).await);

        let options = RemoveOptions::default();
        let not_empty = fs.remove_dir(Path::new("/renamed"), options).await;
        assert_eq!(
            error_kind(not_empty),
            Some(io::ErrorKind::DirectoryNotEmpty)
        );
        let trash_id = fs.trash(Path::new("/renamed"), options).await.unwrap();
        assert!(!fs.path_exists(Path::new("/renamed/themes/one.json")));
        fs.restore(trash_id).await.unwrap();
        assert_eq!(
            fs.load(Path::new("/renamed/themes/one.json"))
                .await
                .unwrap(),
            "1"
        );
    }

    #[gpui::test]
    async fn test_watching() {
        let fs = WebFs::new();
        fs.create_dir(Path::new("/watched")).await.unwrap();
        let (mut events, _watcher) = fs.watch(Path::new("/watched"), Duration::ZERO).await;
        fs.write(Path::new("/elsewhere"), b"").await.unwrap();
        fs.write(Path::new("/watched/file"), b"1").await.unwrap();
        fs.write(Path::new("/watched/file"), b"2").await.unwrap();
        fs.remove_file(Path::new("/watched/file"), RemoveOptions::default())
            .await
            .unwrap();
        for kind in [
            PathEventKind::Created,
            PathEventKind::Changed,
            PathEventKind::Removed,
        ] {
            assert_eq!(
                events.next().await,
                Some(vec![PathEvent {
                    path: "/watched/file".into(),
                    kind: Some(kind),
                }])
            );
        }
        assert!(events.next().now_or_never().is_none());
    }

    #[gpui::test]
    async fn test_locks() {
        let fs = WebFs::new();
        let path = Path::new("/lock");
        let first = fs.lock_file(path, FileLockKind::Shared).await.unwrap();
        let second = fs.lock_file(path, FileLockKind::Shared).await.unwrap();
        let mut exclusive = fs.lock_file(path, FileLockKind::Exclusive);
        assert!((&mut exclusive).now_or_never().is_none());
        drop(first);
        assert!((&mut exclusive).now_or_never().is_none());
        drop(second);
        let exclusive = exclusive.await.unwrap();
        assert!(
            fs.try_lock_file(path, FileLockKind::Shared)
                .await
                .unwrap()
                .is_none()
        );
        drop(exclusive);
        assert!(
            fs.try_lock_file(path, FileLockKind::Shared)
                .await
                .unwrap()
                .is_some()
        );
    }
}
