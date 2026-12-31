//! Stands in for the native `connection` module in browsers, where SQLite is not available.

use anyhow::Result;

/// A database that discards everything written to it and is always empty.
#[derive(Default)]
pub struct Connection {
    _private: (),
}

impl Connection {
    pub fn open_file(_uri: &str) -> Self {
        Self::default()
    }

    pub fn persistent(&self) -> bool {
        false
    }

    pub fn can_write(&self) -> bool {
        true
    }

    pub fn migrate(
        &self,
        _domain: &'static str,
        _migrations: &[&'static str],
        _should_allow_migration_change: &mut dyn FnMut(usize, &str, &str) -> bool,
    ) -> Result<()> {
        Ok(())
    }
}
