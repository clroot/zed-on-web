//! Stands in for the native `thread_safe_connection` module in browsers, where SQLite is not
//! available.

use std::{future::Future, ops::Deref, sync::Arc};

use collections::BTreeMap;
use parking_lot::Mutex;

use crate::connection::Connection;

/// Runs SQL against a database that is always empty.
///
/// Key-value pairs, which don't need SQL, can be kept in memory until the page is closed.
#[derive(Clone, Default)]
pub struct ThreadSafeConnection {
    connection: Arc<Connection>,
    namespaces: Arc<Mutex<BTreeMap<Option<String>, BTreeMap<String, String>>>>,
}

impl ThreadSafeConnection {
    pub fn write<T: 'static + Send + Sync>(
        &self,
        callback: impl 'static + Send + FnOnce(&Connection) -> T,
    ) -> impl Future<Output = T> {
        std::future::ready(callback(&self.connection))
    }

    pub fn read_value(&self, namespace: Option<&str>, key: &str) -> Option<String> {
        self.namespaces
            .lock()
            .get(&namespace.map(str::to_owned))?
            .get(key)
            .cloned()
    }

    pub fn insert_value(&self, namespace: Option<&str>, key: String, value: String) {
        self.namespaces
            .lock()
            .entry(namespace.map(str::to_owned))
            .or_default()
            .insert(key, value);
    }

    pub fn remove_value(&self, namespace: Option<&str>, key: &str) {
        if let Some(entries) = self
            .namespaces
            .lock()
            .get_mut(&namespace.map(str::to_owned))
        {
            entries.remove(key);
        }
    }

    pub fn remove_namespace(&self, namespace: Option<&str>) {
        self.namespaces.lock().remove(&namespace.map(str::to_owned));
    }
}

impl Deref for ThreadSafeConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}
