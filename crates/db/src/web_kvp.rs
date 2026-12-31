//! Provides the interface of the native `kvp` module on top of memory.

use crate::write_and_log;
use gpui::App;
use sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection};
use std::sync::LazyLock;
use util::ResultExt as _;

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
    pub fn read_kvp(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.0.read_value(None, key))
    }

    pub async fn write_kvp(&self, key: String, value: String) -> anyhow::Result<()> {
        self.0.insert_value(None, key, value);
        Ok(())
    }

    pub async fn delete_kvp(&self, key: String) -> anyhow::Result<()> {
        self.0.remove_value(None, &key);
        Ok(())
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
    pub fn read(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.store.0.read_value(Some(self.namespace), key))
    }

    pub async fn write(&self, key: String, value: String) -> anyhow::Result<()> {
        self.store.0.insert_value(Some(self.namespace), key, value);
        Ok(())
    }

    pub async fn delete(&self, key: String) -> anyhow::Result<()> {
        self.store.0.remove_value(Some(self.namespace), &key);
        Ok(())
    }

    pub async fn delete_all(&self) -> anyhow::Result<()> {
        self.store.0.remove_namespace(Some(self.namespace));
        Ok(())
    }
}

pub struct GlobalKeyValueStore(ThreadSafeConnection);

static GLOBAL_KEY_VALUE_STORE: LazyLock<GlobalKeyValueStore> =
    LazyLock::new(|| GlobalKeyValueStore(ThreadSafeConnection::default()));

impl GlobalKeyValueStore {
    pub fn global() -> &'static Self {
        &GLOBAL_KEY_VALUE_STORE
    }

    pub fn read_kvp(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.0.read_value(None, key))
    }

    pub async fn write_kvp(&self, key: String, value: String) -> anyhow::Result<()> {
        self.0.insert_value(None, key, value);
        Ok(())
    }

    pub async fn delete_kvp(&self, key: String) -> anyhow::Result<()> {
        self.0.remove_value(None, &key);
        Ok(())
    }
}
