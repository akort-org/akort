//! The only code that reads or writes transcript rows: owned results, in `(ordinal, id)` order within a thread.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use akort_proto::v1;
use prost::Message;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Params, Row, params};

use crate::error::{DaemonError, Rejection, issue};
use crate::import::ImportedThreadScope;
use crate::state::ref_id;
use crate::storage::codec;

pub(crate) mod backfill;
mod derived;
mod sql;
#[doc(hidden)]
pub mod window;
mod write;

use derived::{RefRole, author_import_scope, stored_ordinal};
#[doc(hidden)]
pub use derived::{is_imported_thread, item_import_scope};
use sql::{Steps, Walk};

/// `(ordinal, id)`: a row's position within its thread.
pub type ThreadKey = (u64, String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Ascending,
    Descending,
}

/// Which of a thread's rows a listing covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listed {
    Rows,
    Markers,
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

    /// Counts the thread's `listed` index entries, so its cost grows with them.
    pub fn len(&self, listed: Listed, thread_id: &str) -> Result<u64, DaemonError> {
        let mut stmt = self.sql.prepare_cached(listed.walk().count)?;
        let len: i64 = stmt.query_row([thread_id], |row| row.get(0))?;
        crate::transcript_work::counted(len as u64);
        Ok(len as u64)
    }

    /// Every thread that holds a `listed` row and that `visible` admits, by id: one index seek per thread.
    pub fn threads(
        &self,
        listed: Listed,
        visible: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Vec<String>, DaemonError> {
        let walk = listed.walk();
        let mut found = Vec::new();
        let mut thread = self.thread(walk.first_thread, [])?;
        while let Some(current) = thread {
            thread = self.thread(walk.next_thread, [&current])?;
            if visible(&current) {
                found.push(current);
            }
        }
        Ok(found)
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

    /// Up to `limit` of the thread's `listed` rows past `after`, in `order`; it visits no other row.
    /// Each row's own key is the one it is stored under, so a caller may go on from it.
    pub fn page(
        &self,
        listed: Listed,
        thread_id: &str,
        after: Option<&ThreadKey>,
        order: Order,
        limit: usize,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        self.step(
            listed.walk().steps(order),
            thread_id,
            after,
            limit,
            keyed_item,
        )
    }

    /// The keys [`Self::page`] would list for [`Listed::Rows`], from the index alone.
    pub fn positions(
        &self,
        thread_id: &str,
        after: Option<&ThreadKey>,
        order: Order,
        limit: usize,
    ) -> Result<Vec<ThreadKey>, DaemonError> {
        self.step(
            sql::POSITIONS.steps(order),
            thread_id,
            after,
            limit,
            |row| Ok((ordinal(row.get(1)?)?, row.get(0)?)),
        )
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
        after: Option<&ThreadKey>,
        limit: usize,
        read: impl FnMut(&Row<'_>) -> Result<T, DaemonError>,
    ) -> Result<Vec<T>, DaemonError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        match after {
            None => self.rows(steps.first, params![thread_id, limit], read),
            Some((ordinal, id)) => {
                let ordinal = stored_ordinal(*ordinal).map_err(DaemonError::Invalid)?;
                self.rows(steps.past, params![thread_id, limit, ordinal, id], read)
            }
        }
    }

    fn thread(&self, statement: &str, params: impl Params) -> Result<Option<String>, DaemonError> {
        let mut stmt = self.sql.prepare_cached(statement)?;
        Ok(stmt.query_row(params, |row| row.get(0))?)
    }
}

impl Listed {
    fn walk(self) -> &'static Walk {
        match self {
            Self::Rows => &sql::ROWS,
            Self::Markers => &sql::MARKERS,
        }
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

/// The id and decoded body of a row selected as `id, body, codec, ..`.
fn stored_body<'r>(row: &'r Row<'_>) -> Result<(&'r str, Cow<'r, [u8]>), DaemonError> {
    let id = row.get_ref(0)?.as_str();
    let id = id.map_err(|error| corrupt("", error))?;
    let stored = row.get_ref(1)?.as_blob();
    let stored = stored.map_err(|error| corrupt(id, error))?;
    let codec = row.get(2).map_err(|error| corrupt(id, error))?;
    let body = codec::decode(&format_args!("transcript {id}"), codec, stored)?;
    Ok((id, body))
}

/// Decodes a row selected as `id, body, codec`.
fn item(row: &Row<'_>) -> Result<v1::TranscriptItem, DaemonError> {
    let (id, body) = stored_body(row)?;
    decode(&body).map_err(|error| corrupt(id, error))
}

/// [`item`] of a row selected as `id, body, codec, ordinal`, refused unless it names the key it is stored under.
fn keyed_item(row: &Row<'_>) -> Result<v1::TranscriptItem, DaemonError> {
    let item = item(row)?;
    let stored: ThreadKey = (ordinal(row.get(3)?)?, row.get(0)?);
    let named = (item.ordinal, ref_id(&item.r#ref));
    if named != stored {
        let reason = format!("its body names {named:?}, not ordinal {}", stored.0);
        return Err(corrupt(&stored.1, reason));
    }
    Ok(item)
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
#[doc(hidden)]
pub fn unreadable(error: DaemonError) -> Rejection {
    tracing::error!(%error, "transcript rows unreadable; the decision is refused");
    issue(v1::IssueCode::Unsupported)
}

/// The ordinals whose `i64`-saturated value lies in `[from, to]`.
#[doc(hidden)]
pub fn saturated_range(from: i64, to: i64) -> RangeInclusive<u64> {
    let first = u64::try_from(from).unwrap_or(0);
    match u64::try_from(to) {
        Ok(_) if to == i64::MAX => first..=u64::MAX,
        Ok(last) => first..=last,
        Err(_) => RangeInclusive::new(1, 0),
    }
}

#[cfg(test)]
mod codec_tests;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests;
