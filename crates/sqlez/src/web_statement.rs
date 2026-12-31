//! Stands in for the native `statement` module in browsers, where SQLite is not available.

use std::marker::PhantomData;

use anyhow::{Result, bail};

use crate::{
    bindable::{Bind, Column},
    connection::Connection,
};

/// A statement that has no effect and yields no rows.
pub struct Statement<'a> {
    connection: PhantomData<&'a Connection>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SqlType {
    Text,
    Integer,
    Blob,
    Float,
    Null,
}

impl<'a> Statement<'a> {
    pub fn prepare<T: AsRef<str>>(_connection: &'a Connection, _query: T) -> Result<Self> {
        Ok(Self {
            connection: PhantomData,
        })
    }

    pub fn reset(&mut self) {}

    pub fn parameter_count(&self) -> i32 {
        0
    }

    pub fn bind_blob(&self, _index: i32, _blob: &[u8]) -> Result<()> {
        Ok(())
    }

    pub fn column_blob(&mut self, index: i32) -> Result<&[u8]> {
        no_column(index)
    }

    pub fn bind_double(&self, _index: i32, _double: f64) -> Result<()> {
        Ok(())
    }

    pub fn column_double(&self, index: i32) -> Result<f64> {
        no_column(index)
    }

    pub fn bind_int(&self, _index: i32, _int: i32) -> Result<()> {
        Ok(())
    }

    pub fn column_int(&self, index: i32) -> Result<i32> {
        no_column(index)
    }

    pub fn bind_int64(&self, _index: i32, _int: i64) -> Result<()> {
        Ok(())
    }

    pub fn column_int64(&self, index: i32) -> Result<i64> {
        no_column(index)
    }

    pub fn bind_null(&self, _index: i32) -> Result<()> {
        Ok(())
    }

    pub fn bind_text(&self, _index: i32, _text: &str) -> Result<()> {
        Ok(())
    }

    pub fn column_text(&mut self, index: i32) -> Result<&str> {
        no_column(index)
    }

    pub fn bind<T: Bind>(&self, value: &T, index: i32) -> Result<i32> {
        debug_assert!(index > 0);
        value.bind(self, index)
    }

    pub fn column<T: Column>(&mut self) -> Result<T> {
        Ok(T::column(self, 0)?.0)
    }

    pub fn column_type(&mut self, index: i32) -> Result<SqlType> {
        no_column(index)
    }

    pub fn with_bindings(&mut self, bindings: &impl Bind) -> Result<&mut Self> {
        self.bind(bindings, 1)?;
        Ok(self)
    }

    pub fn exec(&mut self) -> Result<()> {
        Ok(())
    }

    pub fn map<R>(&mut self, _callback: impl FnMut(&mut Statement) -> Result<R>) -> Result<Vec<R>> {
        Ok(Vec::new())
    }

    pub fn rows<R: Column>(&mut self) -> Result<Vec<R>> {
        Ok(Vec::new())
    }

    pub fn maybe<R>(
        &mut self,
        _callback: impl FnOnce(&mut Statement) -> Result<R>,
    ) -> Result<Option<R>> {
        Ok(None)
    }

    pub fn maybe_row<R: Column>(&mut self) -> Result<Option<R>> {
        Ok(None)
    }
}

fn no_column<T>(index: i32) -> Result<T> {
    bail!("There is no column {index}, because browsers have no SQLite")
}
