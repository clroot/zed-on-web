//! Decides which directories clients may open, and lists them for choosing one.

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use proto::{Envelope, envelope::Payload};
use serde::Serialize;

/// Stands in for paths that clients may not use. Nothing can exist below a device, so whatever
/// `remote-server` does with it fails, and it answers the request with that error. The parent must
/// not exist either, because worktrees can be added for files that have yet to be created.
const DENIED_PATH: &str = "/dev/null/denied/outside of --root-dir";

pub struct DirectoryAccess {
    root: Option<PathBuf>,
    workspace: Option<PathBuf>,
    home: PathBuf,
}

#[derive(Debug)]
pub enum AccessError {
    Invalid(String),
    Forbidden(String),
    NotFound(String),
    NotDirectory(String),
    Other(String, io::Error),
}

impl fmt::Display for AccessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(path) => write!(formatter, "{path} is not an absolute path"),
            Self::Forbidden(path) => {
                write!(formatter, "{path} is outside of the server's --root-dir")
            }
            Self::NotFound(path) => write!(formatter, "{path} does not exist"),
            Self::NotDirectory(path) => write!(formatter, "{path} is not a directory"),
            Self::Other(path, error) => write!(formatter, "could not open {path}: {error}"),
        }
    }
}

impl std::error::Error for AccessError {}

#[derive(Debug, Serialize)]
pub struct DirectoryListing {
    path: String,
    /// Missing if clients may not open it.
    parent: Option<String>,
    root_dir: Option<String>,
    entries: Vec<DirectoryEntry>,
}

#[derive(Debug, Serialize)]
struct DirectoryEntry {
    name: String,
    path: String,
    is_git_repo: bool,
}

impl DirectoryAccess {
    pub fn new(root: Option<&Path>, workspace: Option<&Path>) -> Result<Self> {
        let home = std::env::home_dir()
            .and_then(|home| home.canonicalize().ok())
            .filter(|home| home.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"));
        let mut this = Self {
            root: None,
            workspace: None,
            home,
        };
        this.root = root
            .map(|root| resolve_argument(root).context("invalid --root-dir"))
            .transpose()?;
        this.workspace = workspace
            .map(|workspace| {
                let workspace = resolve_argument(workspace).context("invalid --workspace")?;
                ensure!(
                    this.is_allowed(&workspace),
                    "--workspace {} is outside of --root-dir",
                    workspace.display()
                );
                Ok(workspace)
            })
            .transpose()?;
        Ok(this)
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub fn workspace(&self) -> Option<&Path> {
        self.workspace.as_deref()
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn is_allowed(&self, canonical_path: &Path) -> bool {
        self.root
            .as_ref()
            .is_none_or(|root| canonical_path.starts_with(root))
    }

    /// Where terminals and other processes start.
    pub fn working_directory(&self, directory: Option<&str>) -> Result<PathBuf, AccessError> {
        match directory {
            Some(directory) => self.resolve_directory(directory),
            None => Ok(self
                .workspace
                .as_ref()
                .or(self.root.as_ref())
                .unwrap_or(&self.home)
                .clone()),
        }
    }

    /// Returns the canonical path, so that using it doesn't follow links that change later.
    fn resolve_directory(&self, path: &str) -> Result<PathBuf, AccessError> {
        let (resolved, exists) = self.resolve(path)?;
        if !exists {
            return Err(AccessError::NotFound(path.to_string()));
        }
        if !resolved.is_dir() {
            return Err(AccessError::NotDirectory(path.to_string()));
        }
        Ok(resolved)
    }

    /// Resolves the part of the path that exists, and returns whether that is all of it. Paths
    /// outside of the root are refused before telling whether they exist.
    fn resolve(&self, path: &str) -> Result<(PathBuf, bool), AccessError> {
        let expanded = self.expand_home(path)?;
        let mut existing = expanded.as_path();
        let mut missing_names = Vec::new();
        let mut resolved = loop {
            let error = match existing.canonicalize() {
                Ok(resolved) => break resolved,
                Err(error) => error,
            };
            if !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) {
                return Err(if self.root.is_some() {
                    AccessError::Forbidden(path.to_string())
                } else {
                    AccessError::Other(path.to_string(), error)
                });
            }
            // There is no telling where `..` leads after a missing directory, or where something
            // that is created through a dangling link ends up.
            let is_dangling_link = existing.is_symlink();
            let (Some(name), Some(parent), false) =
                (existing.file_name(), existing.parent(), is_dangling_link)
            else {
                return Err(if self.root.is_some() {
                    AccessError::Forbidden(path.to_string())
                } else {
                    AccessError::NotFound(path.to_string())
                });
            };
            missing_names.push(name);
            existing = parent;
        };
        if !self.is_allowed(&resolved) {
            return Err(AccessError::Forbidden(path.to_string()));
        }
        let exists = missing_names.is_empty();
        resolved.extend(missing_names.into_iter().rev());
        Ok((resolved, exists))
    }

    fn expand_home(&self, path: &str) -> Result<PathBuf, AccessError> {
        let expanded = if path == "~" {
            self.home.clone()
        } else if let Some(path) = path.strip_prefix("~/") {
            // An absolute path would replace the home directory instead of extending it.
            self.home.join(path.trim_start_matches('/'))
        } else {
            PathBuf::from(path)
        };
        if expanded.is_absolute() && !path.contains('\0') {
            Ok(expanded)
        } else {
            Err(AccessError::Invalid(path.to_string()))
        }
    }

    /// Lists the directories inside of `path`. It blocks, for example while macOS asks the user for
    /// permission.
    pub fn list(
        &self,
        path: Option<&str>,
        include_hidden: bool,
    ) -> Result<DirectoryListing, AccessError> {
        let directory = match path.filter(|path| !path.is_empty()) {
            Some(path) => self.resolve_directory(path)?,
            None => self
                .root
                .as_ref()
                .or(self.workspace.as_ref())
                .unwrap_or(&self.home)
                .clone(),
        };
        let display_path = path_to_string(&directory)?;
        let read_error = |error: io::Error| match error.kind() {
            io::ErrorKind::NotFound => AccessError::NotFound(display_path.clone()),
            _ => AccessError::Other(display_path.clone(), error),
        };

        let mut entries = Vec::new();
        for entry in directory.read_dir().map_err(read_error)? {
            let entry = entry.map_err(read_error)?;
            let path = entry.path();
            let (Ok(name), Some(path_text)) = (entry.file_name().into_string(), path.to_str())
            else {
                log::debug!("skipping {}, which is not valid UTF-8", path.display());
                continue;
            };
            if name.starts_with('.') && !include_hidden {
                continue;
            }
            // Also leaves out links that are broken or lead outside of the root.
            let is_offered = match entry.file_type() {
                Ok(file_type) if file_type.is_symlink() => path
                    .canonicalize()
                    .is_ok_and(|target| target.is_dir() && self.is_allowed(&target)),
                Ok(file_type) => file_type.is_dir(),
                Err(error) => {
                    log::debug!("skipping {}: {error}", path.display());
                    false
                }
            };
            if is_offered {
                entries.push(DirectoryEntry {
                    name,
                    path: path_text.to_string(),
                    is_git_repo: path.join(".git").exists(),
                });
            }
        }
        entries.sort_by_cached_key(|entry| (entry.name.to_lowercase(), entry.name.clone()));

        Ok(DirectoryListing {
            parent: directory
                .parent()
                .filter(|parent| self.is_allowed(parent))
                .map(path_to_string)
                .transpose()?,
            root_dir: self.root.as_deref().map(path_to_string).transpose()?,
            path: display_path,
            entries,
        })
    }

    /// Keeps the paths in a message to `remote-server` inside of the root.
    ///
    /// Changing the message instead of answering it here leaves the numbering of the messages,
    /// which both ends rely on for reconnecting, to `remote-server`.
    pub fn restrict_message(&self, message: Vec<u8>) -> Result<Vec<u8>> {
        if self.root.is_none() {
            return Ok(message);
        }
        let mut envelope =
            Envelope::decode_from_slice(&message).context("received a malformed message")?;
        let is_changed = match &mut envelope.payload {
            Some(Payload::AddWorktree(request)) => self.restrict_path(&mut request.path),
            Some(Payload::ListRemoteDirectory(request)) => self.restrict_path(&mut request.path),
            Some(Payload::GetPathMetadata(request)) => self.restrict_path(&mut request.path),
            Some(Payload::GetDirectoryEnvironment(request)) => {
                self.restrict_path(&mut request.directory)
            }
            Some(Payload::SpawnKernel(request)) if !request.working_directory.is_empty() => {
                self.restrict_path(&mut request.working_directory)
            }
            Some(Payload::GitInit(request)) => self.restrict_path(&mut request.abs_path),
            Some(Payload::GitClone(request)) => self.restrict_path(&mut request.abs_path),
            Some(Payload::GitCreateWorktree(request)) => self.restrict_path(&mut request.directory),
            _ => false,
        };
        if !is_changed {
            return Ok(message);
        }
        let mut restricted = Vec::new();
        envelope.encode_to_buffer(&mut restricted)?;
        Ok(restricted)
    }

    fn restrict_path(&self, path: &mut String) -> bool {
        let resolved = match self.resolve(path) {
            Ok((resolved, _)) => resolved.into_os_string().into_string().ok(),
            Err(error) => {
                log::warn!("refused a request: {error}");
                None
            }
        };
        let resolved = resolved.unwrap_or_else(|| DENIED_PATH.to_string());
        let is_changed = *path != resolved;
        *path = resolved;
        is_changed
    }
}

fn resolve_argument(path: &Path) -> Result<PathBuf> {
    let resolved = path
        .canonicalize()
        .with_context(|| format!("could not open {}", path.display()))?;
    ensure!(resolved.is_dir(), "{} is not a directory", path.display());
    ensure!(
        resolved.to_str().is_some(),
        "the path {} is not valid UTF-8",
        path.display()
    );
    Ok(resolved)
}

fn path_to_string(path: &Path) -> Result<String, AccessError> {
    path.to_str().map(str::to_string).ok_or_else(|| {
        AccessError::Other(
            path.display().to_string(),
            io::Error::new(io::ErrorKind::InvalidData, "the path is not valid UTF-8"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::EnvelopedMessage as _;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    struct Fixture {
        _directory: TempDir,
        base: PathBuf,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let directory = tempfile::tempdir()?;
            let base = directory.path().canonicalize()?;
            for path in [
                "root/beta/.git",
                "root/Alpha/nested",
                "root/.hidden",
                "outside/secret",
                "root-sibling",
            ] {
                std::fs::create_dir_all(base.join(path))?;
            }
            std::fs::write(base.join("root/file.txt"), "")?;
            symlink(base.join("outside"), base.join("root/escape"))?;
            symlink(base.join("outside/new"), base.join("root/dangling"))?;
            symlink(base.join("root/Alpha"), base.join("root/link"))?;
            Ok(Self {
                _directory: directory,
                base,
            })
        }

        fn path(&self, path: &str) -> String {
            self.base.join(path).to_string_lossy().into_owned()
        }

        fn access(&self, root: Option<&str>) -> Result<DirectoryAccess> {
            let root = root.map(|root| self.base.join(root));
            let mut access = DirectoryAccess::new(root.as_deref(), None)?;
            access.home = self.base.join("root");
            Ok(access)
        }
    }

    fn names(listing: &DirectoryListing) -> Vec<&str> {
        listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }

    #[test]
    fn test_listing() -> Result<()> {
        let fixture = Fixture::new()?;
        let access = fixture.access(None)?;
        let listing = access.list(Some("~"), false)?;
        assert_eq!(listing.path, fixture.path("root"));
        assert_eq!(listing.parent, Some(trim_separator(fixture.path(""))));
        assert_eq!(names(&listing), ["Alpha", "beta", "escape", "link"]);
        assert_eq!(
            listing
                .entries
                .iter()
                .map(|entry| entry.is_git_repo)
                .collect::<Vec<_>>(),
            [false, true, false, false]
        );
        assert_eq!(
            names(&access.list(None, true)?),
            [".hidden", "Alpha", "beta", "escape", "link"]
        );
        assert_eq!(
            access.list(Some("~/Alpha/../beta"), false)?.path,
            fixture.path("root/beta")
        );
        for path in ["relative", "~someone", "/tmp/\0"] {
            assert!(
                matches!(access.list(Some(path), false), Err(AccessError::Invalid(_))),
                "{path}"
            );
        }
        assert!(matches!(
            access.list(Some("~/file.txt"), false),
            Err(AccessError::NotDirectory(_))
        ));
        assert!(matches!(
            access.list(Some("~/missing"), false),
            Err(AccessError::NotFound(_))
        ));
        Ok(())
    }

    fn trim_separator(path: String) -> String {
        path.trim_end_matches('/').to_string()
    }

    #[test]
    fn test_root_cannot_be_escaped() -> Result<()> {
        let fixture = Fixture::new()?;
        let access = fixture.access(Some("root"))?;
        let listing = access.list(None, false)?;
        assert_eq!(listing.parent, None);
        assert_eq!(listing.root_dir, Some(fixture.path("root")));
        assert_eq!(names(&listing), ["Alpha", "beta", "link"]);
        for path in [
            "outside",
            "root-sibling",
            "root/..",
            "root/Alpha/../../outside",
            "root/escape",
            "root/escape/secret",
            "root/missing/../../outside",
            "root/dangling",
            // Refused in the same way, so that it doesn't reveal what exists.
            "outside/missing",
        ] {
            let path = fixture.path(path);
            assert!(
                matches!(
                    access.working_directory(Some(&path)),
                    Err(AccessError::Forbidden(_))
                ),
                "{path}"
            );
            assert!(access.list(Some(&path), false).is_err(), "{path}");
        }
        assert!(matches!(
            access.list(Some(&fixture.path("root/missing")), false),
            Err(AccessError::NotFound(_))
        ));
        assert_eq!(
            access.working_directory(Some(&fixture.path("root/link")))?,
            fixture.base.join("root/Alpha")
        );
        let outside = fixture.base.join("outside");
        assert!(DirectoryAccess::new(access.root(), Some(&outside)).is_err());
        Ok(())
    }

    #[test]
    fn test_messages_are_restricted_to_the_root() -> Result<()> {
        let fixture = Fixture::new()?;
        let restrict = |access: &DirectoryAccess, path: String| -> Result<String> {
            let request = proto::AddWorktree {
                path,
                project_id: 0,
                visible: true,
            };
            let mut message = Vec::new();
            request
                .into_envelope(7, None, None)
                .encode_to_buffer(&mut message)?;
            let envelope = Envelope::decode_from_slice(&access.restrict_message(message)?)?;
            assert_eq!(envelope.id, 7);
            match envelope.payload {
                Some(Payload::AddWorktree(request)) => Ok(request.path),
                payload => anyhow::bail!("unexpected payload {payload:?}"),
            }
        };
        let access = fixture.access(Some("root"))?;
        assert_eq!(
            restrict(&access, "~/link".into())?,
            fixture.path("root/Alpha")
        );
        assert_eq!(
            restrict(&access, fixture.path("root/new.txt"))?,
            fixture.path("root/new.txt")
        );
        for path in ["outside", "root/../outside", "root/escape/new.txt"] {
            assert_eq!(
                restrict(&access, fixture.path(path))?,
                DENIED_PATH,
                "{path}"
            );
        }
        assert_eq!(restrict(&access, "relative".into())?, DENIED_PATH);
        let unrestricted = fixture.access(None)?;
        assert_eq!(restrict(&unrestricted, "~/link".into())?, "~/link");
        Ok(())
    }
}
