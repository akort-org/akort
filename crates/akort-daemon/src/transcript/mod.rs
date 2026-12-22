//! The only code that reads or writes transcript rows: owned results, in `(ordinal, id)` order within a thread.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use akort_proto::v1;
use prost::Message;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Params, Row, params};

use crate::error::{DaemonError, Rejection, issue};
use crate::import::ImportedThreadScope;

pub(crate) mod backfill;
mod derived;
mod sql;
mod write;

use derived::{RefRole, author_import_scope, stored_ordinal};
pub(crate) use derived::{is_imported_thread, item_import_scope};
use sql::{Steps, Walk};

/// `(ordinal, id)`: a row's position within its thread.
pub type ThreadKey = (u64, String);

/// A row's position in the order of all threads: `(thread_id, ordinal, id)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowPosition {
    pub thread_id: String,
    pub ordinal: u64,
    pub id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Ascending,
    Descending,
}

/// One bounded step through `(thread_id, ordinal, id)` order, over one thread or all of them.
#[derive(Debug, Clone, Copy)]
pub struct Seek<'q> {
    pub thread_id: Option<&'q str>,
    /// Exclusive: the last position already returned.
    pub after: Option<&'q RowPosition>,
    pub order: Order,
    pub limit: usize,
}

/// What a thread's rows together say about the import that made them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportScope {
    /// The thread has no rows.
    Empty,
    /// Some row is unscrubbed, non-text or malformed, or two rows disagree.
    Hidden,
    /// Every row carries this same scrubbed scope, and it names the thread.
    Verified(ImportedThreadScope),
}

/// A view of the transcript as one connection sees it; in a transaction, its own rows included.
#[derive(Clone, Copy)]
pub struct Transcripts<'a> {
    sql: &'a Connection,
}

impl<'a> Transcripts<'a> {
    pub fn new(sql: &'a Connection) -> Self {
        Self { sql }
    }

    pub fn get(&self, id: &str) -> Result<Option<v1::TranscriptItem>, DaemonError> {
        Ok(self.items(sql::GET, [id])?.pop())
    }

    pub fn contains(&self, id: &str) -> Result<bool, DaemonError> {
        Ok(!self.rows(sql::CONTAINS, [id], |_| Ok(()))?.is_empty())
    }

    /// Highest ordinal in the thread, or `0` when it has no rows.
    pub fn max_ordinal(&self, thread_id: &str) -> Result<u64, DaemonError> {
        let newest = self.rows(sql::MAX_ORDINAL, [thread_id], |row| ordinal(row.get(0)?))?;
        Ok(newest.first().copied().unwrap_or(0))
    }

    /// Counts the thread's index entries, so its cost grows with the thread.
    pub fn thread_len(&self, thread_id: &str) -> Result<u64, DaemonError> {
        let mut stmt = self.sql.prepare_cached(sql::THREAD_LEN)?;
        let len: i64 = stmt.query_row([thread_id], |row| row.get(0))?;
        crate::transcript_work::counted(len as u64);
        Ok(len as u64)
    }

    /// The thread's rows whose ordinal is in `ordinals`; `0..=u64::MAX` is the whole thread.
    pub fn thread_range(
        &self,
        thread_id: &str,
        ordinals: RangeInclusive<u64>,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        // No stored ordinal exceeds `i64::MAX`, so a bound past it selects nothing more.
        let Ok(first) = i64::try_from(*ordinals.start()) else {
            return Ok(Vec::new());
        };
        let last = i64::try_from(*ordinals.end()).unwrap_or(i64::MAX);
        self.items(sql::THREAD_RANGE, params![thread_id, first, last])
    }

    /// Up to `limit` of the thread's rows past `after`, in `order`.
    pub fn page(
        &self,
        thread_id: &str,
        after: Option<&ThreadKey>,
        order: Order,
        limit: usize,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        let after = after.map(|(ordinal, id)| (*ordinal, id.as_str()));
        self.step(sql::ROWS.steps(order), thread_id, after, limit, item)
    }

    pub fn turn_rows(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        self.items(sql::TURN_ROWS, [thread_id, turn_id])
    }

    /// Lowest and highest ordinal of the turn's rows, or `None` when it has none.
    pub fn turn_ordinals(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Option<(u64, u64)>, DaemonError> {
        let mut stmt = self.sql.prepare_cached(sql::TURN_ORDINALS)?;
        let ends: (Option<i64>, Option<i64>) =
            stmt.query_row([thread_id, turn_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let (Some(first), Some(last)) = ends else {
            return Ok(None);
        };
        crate::transcript_work::visited();
        crate::transcript_work::visited();
        Ok(Some((ordinal(first)?, ordinal(last)?)))
    }

    pub fn thread_item_ids(&self, thread_id: &str) -> Result<Vec<String>, DaemonError> {
        self.rows(sql::THREAD_IDS, [thread_id], |row| Ok(row.get(0)?))
    }

    /// Positions of the next rows in threads `visible` admits; it is asked once per thread reached.
    pub fn positions(
        &self,
        seek: &Seek<'_>,
        visible: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Vec<RowPosition>, DaemonError> {
        self.walk(&sql::POSITIONS, seek, visible, |thread_id, row| {
            Ok(RowPosition {
                thread_id: thread_id.to_owned(),
                ordinal: ordinal(row.get(1)?)?,
                id: row.get(0)?,
            })
        })
    }

    /// The next marker rows in threads `visible` admits; it is asked once per thread reached.
    pub fn markers(
        &self,
        seek: &Seek<'_>,
        visible: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        self.walk(&sql::MARKERS, seek, visible, |_, row| item(row))
    }

    pub fn has_marker(&self, thread_id: &str, marker: &str) -> Result<bool, DaemonError> {
        let found = self.rows(sql::HAS_MARKER, [thread_id, marker], |_| Ok(()))?;
        Ok(!found.is_empty())
    }

    /// Highest numeric suffix among `transcript-{intent_key}-<n>` rows, or `0` when none exist.
    pub fn max_persisted_row(&self, intent_key: &str) -> Result<u64, DaemonError> {
        // '.' follows '-', so the range holds exactly the ids that start with `prefix`.
        let (prefix, end) = (
            format!("transcript-{intent_key}-"),
            format!("transcript-{intent_key}."),
        );
        let ids: Vec<String> =
            self.rows(sql::IDS_BETWEEN, [&prefix, &end], |row| Ok(row.get(0)?))?;
        let numbers = ids
            .iter()
            .filter_map(|id| row_number(id.strip_prefix(&prefix)?));
        Ok(numbers.max().unwrap_or(0))
    }

    pub fn import_scope(&self, thread_id: &str) -> Result<ImportScope, DaemonError> {
        let mut stmt = self.sql.prepare_cached(sql::IMPORT_SCOPES)?;
        let ends: (Option<String>, Option<String>) =
            stmt.query_row([thread_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let (Some(lowest), Some(highest)) = ends else {
            return Ok(ImportScope::Empty);
        };
        crate::transcript_work::visited();
        crate::transcript_work::visited();
        if lowest.is_empty() || lowest != highest {
            return Ok(ImportScope::Hidden);
        }
        author_import_scope(thread_id, &lowest)
            .map(ImportScope::Verified)
            .ok_or_else(|| corrupt(thread_id, "its import scope does not name its thread"))
    }

    /// Rows that may reference the artifact, in id order; the caller re-checks kind and environment.
    pub fn artifact_candidates(
        &self,
        artifact_id: &str,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        let role = RefRole::Artifact.as_str();
        self.rows(sql::REFERENCING, [role, artifact_id], |row| {
            if row.get_ref(1)? == ValueRef::Null {
                return Err(dangling(&row.get::<_, String>(0)?, artifact_id));
            }
            item(row)
        })
    }

    /// The subset of `batch_ids` some row still continues into.
    pub fn referenced_batches(
        &self,
        batch_ids: &BTreeSet<&str>,
    ) -> Result<BTreeSet<String>, DaemonError> {
        let mut referenced = BTreeSet::new();
        for batch_id in batch_ids {
            let params = [RefRole::Staged.as_str(), batch_id];
            let first = self.rows(sql::FIRST_REFERENCING, params, |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })?;
            match first.first() {
                Some((item_id, false)) => return Err(dangling(item_id, batch_id)),
                Some((_, true)) => {
                    referenced.insert((*batch_id).to_owned());
                }
                None => {}
            }
        }
        Ok(referenced)
    }

    fn rows<T>(
        &self,
        statement: &str,
        params: impl Params,
        mut read: impl FnMut(&Row<'_>) -> Result<T, DaemonError>,
    ) -> Result<Vec<T>, DaemonError> {
        let mut stmt = self.sql.prepare_cached(statement)?;
        let mut rows = stmt.query(params)?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            crate::transcript_work::visited();
            found.push(read(row)?);
        }
        Ok(found)
    }

    fn items(
        &self,
        statement: &str,
        params: impl Params,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        self.rows(statement, params, item)
    }

    /// Up to `limit` rows of one thread past `after`.
    fn step<T>(
        &self,
        steps: &Steps,
        thread_id: &str,
        after: Option<(u64, &str)>,
        limit: usize,
        read: impl FnMut(&Row<'_>) -> Result<T, DaemonError>,
    ) -> Result<Vec<T>, DaemonError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        match after {
            None => self.rows(steps.first, params![thread_id, limit], read),
            Some((ordinal, id)) => {
                let ordinal = stored_ordinal(ordinal).map_err(DaemonError::Invalid)?;
                self.rows(steps.past, params![thread_id, limit, ordinal, id], read)
            }
        }
    }

    /// Reads `seek.limit` rows thread by thread, asking `visible` before touching a thread's rows.
    fn walk<T>(
        &self,
        walk: &Walk,
        seek: &Seek<'_>,
        visible: &mut dyn FnMut(&str) -> bool,
        mut read: impl FnMut(&str, &Row<'_>) -> Result<T, DaemonError>,
    ) -> Result<Vec<T>, DaemonError> {
        let steps = walk.steps(seek.order);
        let edge = seek.after.map(|after| after.thread_id.as_str());
        let mut thread = match (seek.thread_id, edge) {
            (Some(only), Some(edge)) if passed(only, edge, seek.order) => None,
            (Some(only), _) => Some(only.to_owned()),
            (None, Some(edge)) => Some(edge.to_owned()),
            (None, None) => self.thread(steps.first_thread, [])?,
        };
        let mut found = Vec::new();
        while let Some(current) = thread {
            if visible(&current) {
                let after = seek.after.filter(|after| after.thread_id == current);
                let after = after.map(|after| (after.ordinal, after.id.as_str()));
                let limit = seek.limit - found.len();
                found.extend(self.step(steps, &current, after, limit, |row| read(&current, row))?);
            }
            if seek.thread_id.is_some() || found.len() >= seek.limit {
                break;
            }
            thread = self.thread(steps.next_thread, [&current])?;
        }
        Ok(found)
    }

    fn thread(&self, statement: &str, params: impl Params) -> Result<Option<String>, DaemonError> {
        let mut stmt = self.sql.prepare_cached(statement)?;
        Ok(stmt.query_row(params, |row| row.get(0))?)
    }
}

impl Walk {
    fn steps(&self, order: Order) -> &Steps {
        match order {
            Order::Ascending => &self.ascending,
            Order::Descending => &self.descending,
        }
    }
}

/// Whether a walk that reached `edge` is already past `thread_id`.
fn passed(thread_id: &str, edge: &str, order: Order) -> bool {
    match order {
        Order::Ascending => thread_id < edge,
        Order::Descending => thread_id > edge,
    }
}

/// Decodes a row selected as `id, body`.
fn item(row: &Row<'_>) -> Result<v1::TranscriptItem, DaemonError> {
    let body = row.get_ref(1)?.as_blob().map_err(|error| {
        let id = row.get::<_, String>(0).unwrap_or_default();
        corrupt(&id, error)
    })?;
    decode(body).map_err(|error| corrupt(&row.get::<_, String>(0).unwrap_or_default(), error))
}

fn decode(body: &[u8]) -> Result<v1::TranscriptItem, prost::DecodeError> {
    crate::transcript_work::decoded();
    v1::TranscriptItem::decode(body)
}

fn ordinal(stored: i64) -> Result<u64, DaemonError> {
    u64::try_from(stored)
        .map_err(|_| DaemonError::Corrupt(format!("negative transcript ordinal {stored}")))
}

fn corrupt(id: &str, reason: impl std::fmt::Display) -> DaemonError {
    DaemonError::Corrupt(format!("transcript {id}: {reason}"))
}

fn dangling(item_id: &str, ref_id: &str) -> DaemonError {
    corrupt(
        item_id,
        format!("missing, yet it still references {ref_id}"),
    )
}

/// `suffix` as a row number, if it is only digits.
fn row_number(suffix: &str) -> Option<u64> {
    let digits = !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit());
    digits.then(|| suffix.parse().ok()).flatten()
}

/// Refuses a decision whose transcript read failed, so its transaction rolls back.
pub(crate) fn unreadable(error: DaemonError) -> Rejection {
    tracing::error!(%error, "transcript rows unreadable; the decision is refused");
    issue(v1::IssueCode::Unsupported)
}

/// The ordinals whose `i64`-saturated value lies in `[from, to]`.
pub(crate) fn saturated_range(from: i64, to: i64) -> RangeInclusive<u64> {
    let first = u64::try_from(from).unwrap_or(0);
    match u64::try_from(to) {
        Ok(_) if to == i64::MAX => first..=u64::MAX,
        Ok(last) => first..=last,
        Err(_) => RangeInclusive::new(1, 0),
    }
}

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
