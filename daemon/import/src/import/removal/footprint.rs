// SPDX-License-Identifier: AGPL-3.0-only
//! The ids an import created and the class of every table, kind and state field naming them.

mod state;
mod tables;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use akort_daemon_kernel::session::MIGRATED_THREAD_META_PREFIX;
use akort_proto::v1;
use rusqlite::Connection;

use crate::error::{Rejection, unsupported};
use crate::import::{AGENTS, MCP_SERVERS, origin_key};
use crate::state::TableEntity;
use crate::storage::Tx;
use state::{ENTITY_KINDS, STATE_FIELDS};
use tables::{Class, Rows, SQL_TABLES};

fn is_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
}

/// True when `value` holds the pull request `id` whole; a repository name goes on after a `.` or `/`.
fn has_whole(value: &str, id: &str) -> bool {
    let in_name = |c: char| is_id_char(c) || matches!(c, '.' | '/');
    value.match_indices(id).any(|(at, _)| {
        !value[..at].ends_with(in_name) && !value[at + id.len()..].starts_with(in_name)
    })
}

/// The pull request in an `archived-pr/<length>/<pr id>/<lane id>` key of `daemon/mission`.
fn archived_pr(value: &str) -> Option<&str> {
    let (length, rest) = value.strip_prefix("archived-pr/")?.split_once('/')?;
    rest.get(..length.parse().ok()?)
}

/// Every id a removal would leave dangling, built from `record.created` alone.
pub(super) struct Footprint<'a> {
    created: HashSet<(&'a str, &'a str)>,
    ids: HashSet<Cow<'a, str>>,
    /// The ids that hold a `/` themselves (PRs), so splitting a composite key would cut them.
    slashed: Vec<&'a str>,
    own_meta: HashSet<String>,
}

impl<'a> Footprint<'a> {
    pub(super) fn new(created: &'a [v1::Ref]) -> Self {
        let mut footprint = Self {
            created: HashSet::with_capacity(created.len()),
            ids: HashSet::with_capacity(created.len()),
            slashed: Vec::new(),
            own_meta: HashSet::new(),
        };
        for entity in created {
            let (kind, id) = (entity.kind.as_str(), entity.id.as_str());
            footprint.created.insert((kind, id));
            // A server key is a name the user chose, not a generated id, so matching it would hit unrelated rows.
            if id.is_empty() || kind == MCP_SERVERS {
                continue;
            }
            footprint.ids.insert(Cow::Borrowed(id));
            footprint.own_meta.extend(origin_key(entity));
            if id.contains('/') {
                footprint.slashed.push(id);
            }
            if kind == AGENTS {
                footprint.ids.insert(Cow::Owned(format!("thread-{id}")));
                footprint
                    .own_meta
                    .insert(format!("{MIGRATED_THREAD_META_PREFIX}{id}"));
            }
        }
        footprint
    }

    /// True when `value` is a created id or a composite key with one as a part, plain or hex encoded.
    fn names(&self, value: &str) -> bool {
        self.ids.contains(value)
            || (value.contains('/') && self.slashed.iter().any(|id| has_whole(value, id)))
            || archived_pr(value).is_some_and(|id| self.ids.contains(id))
            || value
                .split(|c: char| !is_id_char(c))
                .filter(|part| !part.is_empty())
                .any(|part| self.ids.contains(part) || self.names_hex(part))
    }

    fn names_hex(&self, part: &str) -> bool {
        hex::decode(part)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .is_some_and(|id| self.ids.contains(id.as_str()))
    }

    fn names_opt(&self, value: Option<&str>) -> bool {
        value.is_some_and(|value| self.names(value))
    }

    fn names_ref(&self, value: &Option<v1::Ref>) -> bool {
        self.names_opt(value.as_ref().map(|r| r.id.as_str()))
    }

    fn is_created(&self, kind: &str, id: &str) -> bool {
        self.created.contains(&(kind, id))
    }

    /// How many rows of one kind the import did not create and `named` matches.
    fn foreign<T: TableEntity>(
        &self,
        rows: &BTreeMap<String, T>,
        named: impl Fn(&T) -> bool,
    ) -> u64 {
        rows.iter()
            .filter(|(id, row)| !self.is_created(T::KIND, id) && named(row))
            .count() as u64
    }

    fn foreign_sql(&self, sql: &Connection, table: &str, rows: &Rows) -> rusqlite::Result<u64> {
        let mut statement = sql.prepare(&rows.query(table))?;
        let mut found = statement.query([])?;
        let mut count = 0;
        while let Some(row) = found.next()? {
            for column in 0..rows.columns.len() {
                let value = row.get_ref(column)?.as_str_or_null()?;
                if value.is_some_and(|v| self.names(v) && !self.own_meta.contains(v)) {
                    count += 1;
                    break;
                }
            }
        }
        Ok(count)
    }
}

/// Counts the rows, state entries and meta keys the import did not create that name a created id; 0 means removable, and a row mirrored in SQL and memory counts in both.
pub(super) fn foreign_references(tx: &Tx, footprint: &Footprint<'_>) -> Result<u64, Rejection> {
    if footprint.ids.is_empty() {
        return Ok(0);
    }
    let mut count = 0;
    for (_, class) in ENTITY_KINDS.iter().chain(STATE_FIELDS) {
        if let Class::Blocks(foreign) = class {
            count += foreign(footprint, tx.state());
        }
    }
    for (table, class) in SQL_TABLES {
        if let Class::Blocks(rows) = class {
            count += footprint
                .foreign_sql(tx.sql(), table, rows)
                .map_err(|error| {
                    tracing::error!(%table, %error, "import references unreadable; the removal is refused");
                    unsupported()
                })?;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests;
