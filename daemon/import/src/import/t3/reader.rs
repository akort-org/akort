// SPDX-License-Identifier: AGPL-3.0-only
//! The guarded reader: every statement on an Umcode thread table goes through it.
#![allow(dead_code)]

use rusqlite::{Connection, Row, ToSql};

pub(super) struct Reader<'c> {
    conn: &'c Connection,
}

pub(super) struct Query<'a> {
    pub name: &'static str,
    pub sql: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadError {
    NoIndex(&'static str),
    Budget,
    Sql,
}

impl Reader<'_> {
    pub(super) fn rows<T>(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ReadError> {
        let _ = (q.name, q.sql, args, map, self.conn);
        unimplemented!("guarded rows")
    }

    pub(super) fn one<T>(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>, ReadError> {
        let _ = (q.name, q.sql, args, map, self.conn);
        unimplemented!("guarded single row")
    }

    pub(super) fn list_threads<T>(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ReadError> {
        let _ = (q.name, q.sql, args, map, self.conn);
        unimplemented!("guarded thread list")
    }
}
