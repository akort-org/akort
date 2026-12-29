// SPDX-License-Identifier: AGPL-3.0-only
//! Detected table and column layout of a T3 Code database.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;

use super::TABLES;
use super::sqlite::sql_failed;
use crate::error::Rejection;

pub(super) struct Schema(HashMap<&'static str, HashSet<String>>);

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
            tables.insert(table, columns);
        }
        Ok(Self(tables))
    }

    pub(super) fn has_table(&self, table: &str) -> bool {
        self.0.contains_key(table)
    }

    pub(super) fn has(&self, table: &str, column: &str) -> bool {
        self.0
            .get(table)
            .is_some_and(|columns| columns.contains(column))
    }

    pub(super) fn text(&self, table: &str, column: &str) -> String {
        if self.has(table, column) {
            format!("CAST(\"{column}\" AS TEXT)")
        } else {
            "NULL".into()
        }
    }
}

pub(super) fn version(sql: &Connection, schema: &Schema) -> Result<String, Rejection> {
    let user_version: i64 = sql
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(sql_failed)?;
    let mut tables: Vec<&str> = schema.0.keys().copied().collect();
    tables.sort_unstable();
    Ok(format!("t3_code.v{user_version}:{}", tables.join(",")))
}
