// SPDX-License-Identifier: AGPL-3.0-only
//! Detected table and column layout of a T3 Code database.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;

use super::TABLES;
use super::sqlite::sql_failed;
use crate::error::Rejection;

pub(super) struct Schema(HashMap<&'static str, Table>);

struct Table {
    columns: HashSet<String>,
    /// The key columns of each index that holds every row, so no partial one.
    indexes: Vec<Vec<IndexColumn>>,
}

pub(super) struct IndexColumn {
    /// None for an expression or a collation other than `BINARY`, which give another order.
    name: Option<String>,
    pub desc: bool,
}

impl IndexColumn {
    pub(super) fn is(&self, column: &str) -> bool {
        self.name.as_deref() == Some(column)
    }
}

impl Schema {
    pub(super) fn load(sql: &Connection) -> Result<Self, Rejection> {
        let mut tables = HashMap::new();
        for table in TABLES {
            let exists: bool = sql
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [table],
                    |row| row.get(0),
                )
                .map_err(sql_failed)?;
            if !exists {
                continue;
            }
            let mut stmt = sql
                .prepare(&format!("PRAGMA table_info(\"{table}\")"))
                .map_err(sql_failed)?;
            let columns = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .and_then(|rows| rows.collect::<Result<HashSet<_>, _>>())
                .map_err(sql_failed)?;
            let indexes = indexes(sql, table).map_err(sql_failed)?;
            tables.insert(table, Table { columns, indexes });
        }
        Ok(Self(tables))
    }

    pub(super) fn has_table(&self, table: &str) -> bool {
        self.0.contains_key(table)
    }

    pub(super) fn has(&self, table: &str, column: &str) -> bool {
        self.0
            .get(table)
            .is_some_and(|table| table.columns.contains(column))
    }

    pub(super) fn indexes(&self, table: &str) -> &[Vec<IndexColumn>] {
        self.0.get(table).map_or(&[], |table| &table.indexes)
    }

    pub(super) fn text(&self, table: &str, column: &str) -> String {
        if self.has(table, column) {
            format!("CAST(\"{column}\" AS TEXT)")
        } else {
            "NULL".into()
        }
    }
}

fn indexes(sql: &Connection, table: &str) -> rusqlite::Result<Vec<Vec<IndexColumn>>> {
    let names = sql
        .prepare("SELECT name FROM pragma_index_list(?1) WHERE NOT partial")?
        .query_map([table], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut columns =
        sql.prepare("SELECT name, \"desc\", coll FROM pragma_index_xinfo(?1) WHERE key")?;
    let mut indexes = Vec::with_capacity(names.len());
    for name in names {
        let rows = columns.query_map([name], |row| {
            let binary = row.get::<_, String>(2)?.eq_ignore_ascii_case("BINARY");
            Ok(IndexColumn {
                name: row.get::<_, Option<String>>(0)?.filter(|_| binary),
                desc: row.get(1)?,
            })
        })?;
        indexes.push(rows.collect::<rusqlite::Result<_>>()?);
    }
    Ok(indexes)
}

pub(super) fn version(sql: &Connection, schema: &Schema) -> Result<String, Rejection> {
    let user_version: i64 = sql
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(sql_failed)?;
    let mut tables: Vec<&str> = schema.0.keys().copied().collect();
    tables.sort_unstable();
    Ok(format!("t3_code.v{user_version}:{}", tables.join(",")))
}
