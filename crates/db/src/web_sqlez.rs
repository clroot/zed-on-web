//! Stands in for the `sqlez` crate in browsers, where SQLite is not available.
//!
//! It offers what `static_connection!` and [`crate::kvp`] need. Domains that run SQL queries of
//! their own don't build for browsers.

pub mod domain {
    pub trait Domain: 'static {
        const NAME: &str;
        const MIGRATIONS: &[&str];

        fn should_allow_migration_change(_index: usize, _old: &str, _new: &str) -> bool {
            false
        }
    }
}

pub mod thread_safe_connection {
    use collections::BTreeMap;
    use parking_lot::Mutex;
    use std::sync::Arc;

    /// Key-value pairs grouped by namespace, which are lost when the page is closed.
    #[derive(Clone, Default)]
    pub struct ThreadSafeConnection {
        namespaces: Arc<Mutex<BTreeMap<Option<String>, BTreeMap<String, String>>>>,
    }

    impl ThreadSafeConnection {
        pub fn persistent(&self) -> bool {
            false
        }

        pub(crate) fn read(&self, namespace: Option<&str>, key: &str) -> Option<String> {
            self.namespaces
                .lock()
                .get(&namespace.map(str::to_owned))?
                .get(key)
                .cloned()
        }

        pub(crate) fn insert(&self, namespace: Option<&str>, key: String, value: String) {
            self.namespaces
                .lock()
                .entry(namespace.map(str::to_owned))
                .or_default()
                .insert(key, value);
        }

        pub(crate) fn remove(&self, namespace: Option<&str>, key: &str) {
            if let Some(entries) = self
                .namespaces
                .lock()
                .get_mut(&namespace.map(str::to_owned))
            {
                entries.remove(key);
            }
        }

        pub(crate) fn remove_namespace(&self, namespace: Option<&str>) {
            self.namespaces.lock().remove(&namespace.map(str::to_owned));
        }
    }
}
