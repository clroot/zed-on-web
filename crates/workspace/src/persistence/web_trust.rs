//! Keeps the user's decisions about trusting worktrees in the key-value store, because browsers have
//! no database for them.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use collections::HashSet;
use db::{AppDatabase, kvp::KeyValueStore};
use futures::FutureExt as _;
use project::trusted_worktrees::DbTrustedPaths;
use remote::RemoteConnectionIdentity;
use serde::{Deserialize, Serialize};
use util::ResultExt as _;

use super::WorkspaceDb;

const TRUSTED_WORKTREES_KEY: &str = "trusted_worktrees";
const RESTRICTED_WORKTREES_KEY: &str = "restricted_worktrees";

#[derive(PartialEq, Eq, Hash, Serialize, Deserialize)]
struct WorktreeLocation {
    /// The server's WebSocket endpoint.
    url: String,
    path: PathBuf,
}

impl WorktreeLocation {
    /// Browsers only open worktrees through a WebSocket.
    fn new(host: Option<&RemoteConnectionIdentity<'_>>, path: &Path) -> Option<Self> {
        match host {
            Some(RemoteConnectionIdentity::Web { url }) => Some(Self {
                url: url.to_string(),
                path: path.to_path_buf(),
            }),
            _ => None,
        }
    }
}

impl WorkspaceDb {
    fn key_value_store(&self) -> KeyValueStore {
        KeyValueStore::from_app_db(&AppDatabase(self.0.clone()))
    }

    fn read_worktree_locations(&self, key: &str) -> Result<HashSet<WorktreeLocation>> {
        match self.key_value_store().read_kvp(key)? {
            Some(json) => {
                serde_json::from_str(&json).with_context(|| format!("could not parse {key}"))
            }
            None => Ok(HashSet::default()),
        }
    }

    async fn write_worktree_locations(
        &self,
        key: &str,
        locations: &HashSet<WorktreeLocation>,
    ) -> Result<()> {
        let json = serde_json::to_string(locations)?;
        self.key_value_store()
            .write_kvp(key.to_string(), json)
            .await
    }

    pub(crate) async fn save_trusted_worktrees(
        &self,
        trusted_worktrees: DbTrustedPaths,
    ) -> Result<()> {
        let locations = trusted_worktrees
            .iter()
            .flat_map(|(host, paths)| {
                paths
                    .iter()
                    .filter_map(|path| WorktreeLocation::new(host.as_ref(), path))
            })
            .collect();
        self.write_worktree_locations(TRUSTED_WORKTREES_KEY, &locations)
            .await
    }

    pub fn fetch_trusted_worktrees(&self) -> Result<DbTrustedPaths> {
        let mut trusted_worktrees = DbTrustedPaths::default();
        for WorktreeLocation { url, path } in self.read_worktree_locations(TRUSTED_WORKTREES_KEY)? {
            trusted_worktrees
                .entry(Some(RemoteConnectionIdentity::Web { url: url.into() }))
                .or_default()
                .insert(path);
        }
        Ok(trusted_worktrees)
    }

    pub async fn clear_trusted_worktrees(&self) -> Result<()> {
        self.key_value_store()
            .delete_kvp(TRUSTED_WORKTREES_KEY.to_string())
            .await
    }

    pub(crate) async fn has_undecided_restricted_worktrees(
        &self,
        abs_paths: Vec<Arc<Path>>,
        connection_identity: Option<RemoteConnectionIdentity<'static>>,
    ) -> Result<bool> {
        let restricted = self.read_worktree_locations(RESTRICTED_WORKTREES_KEY)?;
        Ok(abs_paths.iter().any(|path| {
            WorktreeLocation::new(connection_identity.as_ref(), path)
                .is_none_or(|location| !restricted.contains(&location))
        }))
    }

    pub(crate) fn keep_worktrees_restricted(
        &self,
        abs_paths: Vec<Arc<Path>>,
        connection_identity: Option<RemoteConnectionIdentity<'static>>,
    ) {
        let mut restricted = self
            .read_worktree_locations(RESTRICTED_WORKTREES_KEY)
            .log_err()
            .unwrap_or_default();
        restricted.extend(
            abs_paths
                .iter()
                .filter_map(|path| WorktreeLocation::new(connection_identity.as_ref(), path)),
        );
        // Writing never waits in browsers.
        self.write_worktree_locations(RESTRICTED_WORKTREES_KEY, &restricted)
            .now_or_never()
            .and_then(|result| result.log_err());
    }

    pub(crate) async fn clear_restricted_worktrees(&self) -> Result<()> {
        self.key_value_store()
            .delete_kvp(RESTRICTED_WORKTREES_KEY.to_string())
            .await
    }
}
