//! Provides the interface of the native `kvp` module on top of `localStorage`, which outlives the
//! page. Values that it doesn't accept, for example because its quota is exceeded, are kept in
//! memory instead.

use crate::write_and_log;
use gpui::App;
use sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection};
use std::sync::LazyLock;
use util::ResultExt as _;
use web_sys::wasm_bindgen::JsValue;

const KEY_PREFIX: &str = "zed.kvp";
const GLOBAL_KEY_PREFIX: &str = "zed.global-kvp";

/// Pairs whose keys share a prefix in `localStorage`, and a namespace in memory.
struct Entries<'a> {
    fallback: &'a ThreadSafeConnection,
    namespace: Option<&'a str>,
    key_prefix: String,
}

impl<'a> Entries<'a> {
    fn new(fallback: &'a ThreadSafeConnection, prefix: &str, namespace: Option<&'a str>) -> Self {
        Self {
            fallback,
            namespace,
            key_prefix: match namespace {
                // The length keeps namespaces apart that contain the separator.
                Some(namespace) => format!("{prefix}.scoped/{}/{namespace}/", namespace.len()),
                None => format!("{prefix}/"),
            },
        }
    }

    fn storage_key(&self, key: &str) -> String {
        format!("{}{key}", self.key_prefix)
    }

    fn read(&self, key: &str) -> Option<String> {
        // Only what `localStorage` rejected is in memory, so it is the most recent.
        self.fallback.read_value(self.namespace, key).or_else(|| {
            local_storage()?
                .get_item(&self.storage_key(key))
                .map_err(describe_error)
                .log_err()
                .flatten()
        })
    }

    fn write(&self, key: String, value: String) {
        let storage_key = self.storage_key(&key);
        if let Some(storage) = local_storage() {
            match storage.set_item(&storage_key, &value) {
                Ok(()) => {
                    self.fallback.remove_value(self.namespace, &key);
                    return;
                }
                Err(error) => {
                    log::warn!(
                        "keeping {key:?} in memory until the page is closed: {:#}",
                        describe_error(error)
                    );
                    // Otherwise, the outdated value would come back with the next page.
                    storage
                        .remove_item(&storage_key)
                        .map_err(describe_error)
                        .log_err();
                }
            }
        }
        self.fallback.insert_value(self.namespace, key, value);
    }

    fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.fallback.remove_value(self.namespace, key);
        match local_storage() {
            Some(storage) => storage
                .remove_item(&self.storage_key(key))
                .map_err(describe_error),
            None => Ok(()),
        }
    }

    fn delete_all(&self) -> anyhow::Result<()> {
        self.fallback.remove_namespace(self.namespace);
        let Some(storage) = local_storage() else {
            return Ok(());
        };
        let mut keys = Vec::new();
        // Removing keys changes the indices of the others.
        for index in 0..storage.length().map_err(describe_error)? {
            keys.extend(storage.key(index).map_err(describe_error)?);
        }
        for key in keys {
            if key.starts_with(&self.key_prefix) {
                storage.remove_item(&key).map_err(describe_error)?;
            }
        }
        Ok(())
    }
}

/// Returns `None` in workers, and where the user blocks the page from storing data.
fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn describe_error(error: JsValue) -> anyhow::Error {
    anyhow::anyhow!("localStorage failed: {error:?}")
}

pub struct KeyValueStore(ThreadSafeConnection);

impl KeyValueStore {
    pub fn from_app_db(db: &crate::AppDatabase) -> Self {
        Self(db.0.clone())
    }
}

impl Domain for KeyValueStore {
    const NAME: &str = stringify!(KeyValueStore);
    const MIGRATIONS: &[&str] = &[];
}

crate::static_connection!(KeyValueStore, []);

pub trait Dismissable {
    const KEY: &'static str;

    fn dismissed(cx: &App) -> bool {
        KeyValueStore::global(cx)
            .read_kvp(Self::KEY)
            .log_err()
            .is_some_and(|value| value.is_some())
    }

    fn set_dismissed(is_dismissed: bool, cx: &mut App) {
        let db = KeyValueStore::global(cx);
        write_and_log(cx, move || async move {
            if is_dismissed {
                db.write_kvp(Self::KEY.into(), "1".into()).await
            } else {
                db.delete_kvp(Self::KEY.into()).await
            }
        })
    }
}

impl KeyValueStore {
    fn entries(&self) -> Entries<'_> {
        Entries::new(&self.0, KEY_PREFIX, None)
    }

    pub fn read_kvp(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.entries().read(key))
    }

    pub async fn write_kvp(&self, key: String, value: String) -> anyhow::Result<()> {
        self.entries().write(key, value);
        Ok(())
    }

    pub async fn delete_kvp(&self, key: String) -> anyhow::Result<()> {
        self.entries().delete(&key)
    }

    pub fn scoped<'a>(&'a self, namespace: &'a str) -> ScopedKeyValueStore<'a> {
        ScopedKeyValueStore {
            store: self,
            namespace,
        }
    }
}

pub struct ScopedKeyValueStore<'a> {
    store: &'a KeyValueStore,
    namespace: &'a str,
}

impl ScopedKeyValueStore<'_> {
    fn entries(&self) -> Entries<'_> {
        Entries::new(&self.store.0, KEY_PREFIX, Some(self.namespace))
    }

    pub fn read(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.entries().read(key))
    }

    pub async fn write(&self, key: String, value: String) -> anyhow::Result<()> {
        self.entries().write(key, value);
        Ok(())
    }

    pub async fn delete(&self, key: String) -> anyhow::Result<()> {
        self.entries().delete(&key)
    }

    pub async fn delete_all(&self) -> anyhow::Result<()> {
        self.entries().delete_all()
    }
}

pub struct GlobalKeyValueStore(ThreadSafeConnection);

static GLOBAL_KEY_VALUE_STORE: LazyLock<GlobalKeyValueStore> =
    LazyLock::new(|| GlobalKeyValueStore(ThreadSafeConnection::default()));

impl GlobalKeyValueStore {
    pub fn global() -> &'static Self {
        &GLOBAL_KEY_VALUE_STORE
    }

    fn entries(&self) -> Entries<'_> {
        Entries::new(&self.0, GLOBAL_KEY_PREFIX, None)
    }

    pub fn read_kvp(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.entries().read(key))
    }

    pub async fn write_kvp(&self, key: String, value: String) -> anyhow::Result<()> {
        self.entries().write(key, value);
        Ok(())
    }

    pub async fn delete_kvp(&self, key: String) -> anyhow::Result<()> {
        self.entries().delete(&key)
    }
}
