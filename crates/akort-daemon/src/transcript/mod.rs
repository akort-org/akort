//! The one reader of transcript rows: owned results, in `(ordinal, id)` order within a thread.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, RangeInclusive};

use akort_proto::v1;
use rusqlite::Connection;

use crate::error::{DaemonError, Rejection, issue};
use crate::import::ImportedThreadScope;
use crate::state::DaemonState;
use crate::state::transcript_index::IndexedTranscriptTable;

mod derived;

use derived::{RefRole, references};
pub(crate) use derived::{is_imported_thread, item_import_scope};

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
    state: &'a DaemonState,
    #[expect(
        dead_code,
        reason = "rows move from the projection to this connection next"
    )]
    sql: &'a Connection,
    #[cfg(test)]
    failing: bool,
}

impl<'a> Transcripts<'a> {
    /// `state` and `sql` must be one snapshot: a transaction's own pair, or a pinned read's.
    pub fn new(state: &'a DaemonState, sql: &'a Connection) -> Self {
        Self {
            state,
            sql,
            #[cfg(test)]
            failing: false,
        }
    }

    /// A reader whose every method fails.
    #[cfg(test)]
    pub(crate) fn failing(state: &'a DaemonState, sql: &'a Connection) -> Self {
        Self {
            failing: true,
            ..Self::new(state, sql)
        }
    }

    fn table(&self) -> Result<&'a IndexedTranscriptTable, DaemonError> {
        #[cfg(test)]
        if self.failing {
            return Err(DaemonError::Sqlite(rusqlite::Error::InvalidQuery));
        }
        Ok(&self.state.tables.transcript)
    }

    pub fn get(&self, id: &str) -> Result<Option<v1::TranscriptItem>, DaemonError> {
        Ok(self.table()?.get(id).cloned())
    }

    pub fn contains(&self, id: &str) -> Result<bool, DaemonError> {
        Ok(self.table()?.contains_key(id))
    }

    /// Highest ordinal in the thread, or `0` when it has no rows.
    pub fn max_ordinal(&self, thread_id: &str) -> Result<u64, DaemonError> {
        Ok(self.table()?.max_ordinal(thread_id))
    }

    pub fn thread_len(&self, thread_id: &str) -> Result<u64, DaemonError> {
        Ok(self.table()?.thread_len(thread_id) as u64)
    }

    /// The thread's rows whose ordinal is in `ordinals`; `0..=u64::MAX` is the whole thread.
    pub fn thread_range(
        &self,
        thread_id: &str,
        ordinals: RangeInclusive<u64>,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        let table = self.table()?;
        let (first, last) = ordinals.into_inner();
        if first > last {
            return Ok(Vec::new());
        }
        let end = match last.checked_add(1) {
            Some(next) => Bound::Excluded((next, String::new())),
            None => Bound::Unbounded,
        };
        let range = (Bound::Included((first, String::new())), end);
        Ok(table.thread_range(thread_id, range).cloned().collect())
    }

    /// Up to `limit` of the thread's rows past `after`, in `order`.
    pub fn page(
        &self,
        thread_id: &str,
        after: Option<&ThreadKey>,
        order: Order,
        limit: usize,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        let table = self.table()?;
        let rows = table.thread_range(thread_id, past(after, order));
        Ok(match order {
            Order::Ascending => rows.take(limit).cloned().collect(),
            Order::Descending => rows.rev().take(limit).cloned().collect(),
        })
    }

    pub fn turn_rows(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        let rows = self.table()?.thread_rows(thread_id);
        Ok(rows.filter(|row| row.turn_id == turn_id).cloned().collect())
    }

    /// Lowest and highest ordinal of the turn's rows, or `None` when it has none.
    pub fn turn_ordinals(
        &self,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<Option<(u64, u64)>, DaemonError> {
        let rows = self.table()?.thread_rows(thread_id);
        let mut ordinals = rows
            .filter(|row| row.turn_id == turn_id)
            .map(|row| row.ordinal);
        Ok(ordinals
            .next()
            .map(|first| (first, ordinals.next_back().unwrap_or(first))))
    }

    pub fn thread_item_ids(&self, thread_id: &str) -> Result<Vec<String>, DaemonError> {
        let keys = self.table()?.thread_keys(thread_id).into_iter().flatten();
        Ok(keys.map(|(_, id)| id.clone()).collect())
    }

    /// Positions of the next rows in threads `visible` admits; it is asked once per thread reached.
    pub fn positions(
        &self,
        seek: &Seek<'_>,
        visible: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Vec<RowPosition>, DaemonError> {
        let mut found = Vec::new();
        walk(
            self.table()?,
            seek,
            visible,
            &mut |thread_id, (ordinal, id)| {
                crate::transcript_work::visited();
                found.push(RowPosition {
                    thread_id: thread_id.to_owned(),
                    ordinal: *ordinal,
                    id: id.clone(),
                });
                true
            },
        );
        Ok(found)
    }

    /// The next marker rows in threads `visible` admits; it is asked once per thread reached.
    pub fn markers(
        &self,
        seek: &Seek<'_>,
        visible: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        let table = self.table()?;
        let mut found = Vec::new();
        walk(table, seek, visible, &mut |_, (_, id)| {
            crate::transcript_work::visited();
            let row = &table[id];
            let marker = marker_id(row).is_some();
            if marker {
                found.push(row.clone());
            }
            marker
        });
        Ok(found)
    }

    pub fn has_marker(&self, thread_id: &str, marker: &str) -> Result<bool, DaemonError> {
        let mut rows = self.table()?.thread_rows(thread_id);
        Ok(rows.any(|row| marker_id(row) == Some(marker)))
    }

    /// Highest numeric suffix among `transcript-{intent_key}-<n>` rows, or `0` when none exist.
    pub fn max_persisted_row(&self, intent_key: &str) -> Result<u64, DaemonError> {
        let table = self.table()?;
        Ok(crate::harness::transcript::max_persisted_row(
            table, intent_key,
        ))
    }

    pub fn import_scope(&self, thread_id: &str) -> Result<ImportScope, DaemonError> {
        let mut verified = None;
        for row in self.table()?.thread_rows(thread_id) {
            let Some(scope) = item_import_scope(row) else {
                return Ok(ImportScope::Hidden);
            };
            if verified.get_or_insert_with(|| scope.clone()) != &scope {
                return Ok(ImportScope::Hidden);
            }
        }
        Ok(verified.map_or(ImportScope::Empty, ImportScope::Verified))
    }

    /// Rows that may reference the artifact, in id order; the caller re-checks kind and environment.
    pub fn artifact_candidates(
        &self,
        artifact_id: &str,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        let rows = self.table()?.values();
        Ok(rows
            .inspect(|_| crate::transcript_work::visited())
            .filter(|row| {
                references(row).any(|(role, id)| role == RefRole::Artifact && id == artifact_id)
            })
            .cloned()
            .collect())
    }

    /// The subset of `batch_ids` some row still continues into.
    pub fn referenced_batches(
        &self,
        batch_ids: &BTreeSet<&str>,
    ) -> Result<BTreeSet<String>, DaemonError> {
        let rows = self.table()?.values();
        Ok(rows
            .inspect(|_| crate::transcript_work::visited())
            .flat_map(references)
            .filter(|(role, id)| *role == RefRole::Staged && batch_ids.contains(id))
            .map(|(_, id)| id.to_owned())
            .collect())
    }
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

/// The id of a marker row.
fn marker_id(row: &v1::TranscriptItem) -> Option<&str> {
    match &row.body {
        Some(v1::transcript_item::Body::Marker(marker)) => Some(&marker.marker_id),
        _ => None,
    }
}

fn past(after: Option<&ThreadKey>, order: Order) -> (Bound<ThreadKey>, Bound<ThreadKey>) {
    let edge = after.cloned().map_or(Bound::Unbounded, Bound::Excluded);
    match order {
        Order::Ascending => (edge, Bound::Unbounded),
        Order::Descending => (Bound::Unbounded, edge),
    }
}

/// Offers `take` each key of `seek` until it has accepted `seek.limit` of them.
fn walk(
    table: &IndexedTranscriptTable,
    seek: &Seek<'_>,
    visible: &mut dyn FnMut(&str) -> bool,
    take: &mut dyn FnMut(&str, &ThreadKey) -> bool,
) {
    let edge = seek.after.map(|after| after.thread_id.as_str());
    let threads: &BTreeMap<String, BTreeSet<ThreadKey>> = table.threads();
    let bounds = match (seek.thread_id, seek.order) {
        (Some(thread), _) => (Bound::Included(thread), Bound::Included(thread)),
        (None, Order::Ascending) => (
            edge.map_or(Bound::Unbounded, Bound::Included),
            Bound::Unbounded,
        ),
        (None, Order::Descending) => (
            Bound::Unbounded,
            edge.map_or(Bound::Unbounded, Bound::Included),
        ),
    };
    let mut left = seek.limit;
    let mut step = |(thread, keys): (&String, &BTreeSet<ThreadKey>)| {
        let passed = seek.after.is_some_and(|after| match seek.order {
            Order::Ascending => after.thread_id > *thread,
            Order::Descending => after.thread_id < *thread,
        });
        if left == 0 || passed || !visible(thread) {
            return left > 0;
        }
        let after = seek.after.filter(|after| after.thread_id == *thread);
        let after = after.map(|after| (after.ordinal, after.id.clone()));
        let mut offer = |key: &ThreadKey| {
            left -= usize::from(take(thread, key));
            left > 0
        };
        let keys = keys.range(past(after.as_ref(), seek.order));
        match seek.order {
            Order::Ascending => keys.into_iter().all(&mut offer),
            Order::Descending => keys.rev().all(&mut offer),
        }
    };
    let mut threads = threads.range::<str, _>(bounds);
    match seek.order {
        Order::Ascending => threads.all(&mut step),
        Order::Descending => threads.rev().all(&mut step),
    };
}

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
