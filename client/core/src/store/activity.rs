//! The host's activity journal: loaded whole on every connection, then kept in step event by event.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_proto::{MAX_ACTIVITY_ROW_BYTES, MAX_ACTIVITY_ROWS};
use prost::Message;

use super::bounded::{BoundedRow, check_row, rid, rrev};
use super::{State, StoreSnapshot};
use crate::{ClientError, v1};

#[cfg(test)]
mod tests;

/// The kind of a journal row in `Ref.kind`, also on its deletion.
pub(super) const ACTIVITY_KIND: &str = "activity";
const CURSOR_DIGITS: usize = 20;

/// Every journal row this viewer may see, as the host had them at the last applied event.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivityFeed {
    /// Rows by id; the id starts with the row's cursor, so the first row is the oldest.
    pub rows: BTreeMap<String, v1::ActivityEvent>,
    /// Cursor of the newest row the host has evicted; 0 when it has never evicted one.
    pub evicted_through: u64,
    /// Loads installed since the store was created; 0 means that the journal is not known yet.
    pub loads: u64,
    /// The last load failed, so the rows are those of an earlier one.
    pub load_failed: bool,
    /// Malformed rows refused since the last installed load.
    pub refused: u64,
    /// Head of the host when it answered the last load; every row up to here was in that answer.
    head: u64,
}

/// The cursor an activity row id starts with: 20 digits, then `-` and a unique part.
fn activity_cursor(id: &str) -> Option<u64> {
    let (cursor, unique) = id.split_once('-')?;
    let is_canonical = cursor.len() == CURSOR_DIGITS
        && cursor.bytes().all(|b| b.is_ascii_digit())
        && !unique.is_empty();
    is_canonical.then(|| cursor.parse().ok()).flatten()
}

impl BoundedRow for v1::ActivityEvent {
    type Key = String;
    const KIND: &'static str = ACTIVITY_KIND;
    const MAX_ROWS: usize = MAX_ACTIVITY_ROWS;
    const MAX_ROW_BYTES: usize = MAX_ACTIVITY_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        let id = rid(&self.r#ref);
        activity_cursor(id).map(|_| id.to_owned())
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        self.encoded_len()
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        akort_proto::require_enum::<v1::ActivityKind>("kind", self.kind)?;
        akort_proto::require_enum::<v1::ActivitySeverity>("severity", self.severity)?;
        akort_proto::optional_enum::<v1::ActivityAudience>("audience", self.audience)?;
        if activity_cursor(rid(&self.r#ref)).is_some_and(|own| self.evicted_through >= own) {
            return Err(ClientError::InvalidArgument(
                "evicted_through does not name an older row".into(),
            ));
        }
        Ok(())
    }
}

impl ActivityFeed {
    fn insert(&mut self, row: v1::ActivityEvent) {
        self.evicted_through = self.evicted_through.max(row.evicted_through);
        if let Some(id) = row.row_key() {
            self.rows.insert(id, row);
        }
    }

    /// Drops what the host has evicted; more rows than a journal can hold are a fault of the host.
    fn drop_evicted(&mut self) {
        while let Some(oldest) = self.rows.first_entry()
            && activity_cursor(oldest.key()).is_none_or(|cursor| cursor <= self.evicted_through)
        {
            oldest.remove();
        }
        let excess = self.rows.len().saturating_sub(MAX_ACTIVITY_ROWS);
        if excess > 0 {
            tracing::warn!(
                excess,
                cap = MAX_ACTIVITY_ROWS,
                "the activity journal is larger than its limit; its oldest rows are dropped"
            );
            for _ in 0..excess {
                self.rows.pop_first();
            }
        }
    }
}

impl StoreSnapshot {
    /// Replaces the feed with one whole answer of the host, read at `head`.
    pub(super) fn install_activity(&mut self, journal: v1::ActivityJournal, head: u64) {
        let mut feed = ActivityFeed {
            evicted_through: journal.evicted_through,
            loads: self.activity.loads.saturating_add(1),
            head,
            ..Default::default()
        };
        let mut first_error = None;
        for row in journal.rows {
            match check_row(&row) {
                Ok(()) => feed.insert(row),
                Err(error) => {
                    feed.refused += 1;
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_error {
            tracing::warn!(refused = feed.refused, %error, "malformed activity rows refused");
        }
        feed.drop_evicted();
        self.rejected_malformed_events =
            self.rejected_malformed_events.saturating_add(feed.refused);
        self.activity = Arc::new(feed);
    }

    /// Applies a row that arrived as an event; the last load already covers every row up to its head.
    pub(super) fn apply_activity(&mut self, row: v1::ActivityEvent) -> Result<(), ClientError> {
        let cursor = activity_cursor(rid(&row.r#ref));
        if cursor.is_some_and(|cursor| cursor <= self.activity.head) {
            return Ok(());
        }
        let checked = check_row(&row);
        let feed = Arc::make_mut(&mut self.activity);
        if let Err(error) = &checked {
            tracing::warn!(id = %rid(&row.r#ref), %error, "malformed activity row refused");
            feed.refused = feed.refused.saturating_add(1);
        } else {
            feed.insert(row);
            feed.drop_evicted();
        }
        self.note_rejection(checked)
    }

    /// Removes exactly the row with this id; a restored host can have another row at the same cursor.
    pub(super) fn delete_activity(&mut self, id: &str) {
        if self.activity.rows.contains_key(id) {
            Arc::make_mut(&mut self.activity).rows.remove(id);
        }
    }

    /// Keeps the rows of the last load; returns whether readers have something new to learn.
    pub(super) fn note_activity_load_failed(&mut self) -> bool {
        let is_new = !self.activity.load_failed;
        if is_new {
            Arc::make_mut(&mut self.activity).load_failed = true;
        }
        is_new
    }
}

/// What the answer to a journal load says about the host's run that gave it.
pub(super) enum JournalAnswer {
    Current,
    /// From another run of the host; `new_epoch` is set when nobody has named that epoch yet.
    Foreign {
        error: ClientError,
        new_epoch: Option<String>,
    },
}

impl State {
    /// Compares an answer with the cut the load subscribed at and the epoch that was known when it started.
    pub(super) fn judge_journal(
        &self,
        at: Option<&v1::Cursor>,
        asked_epoch: Option<&str>,
        cut: u64,
    ) -> JournalAnswer {
        let Some(at) = at.filter(|at| !at.stream_epoch.is_empty()) else {
            return JournalAnswer::Foreign {
                error: ClientError::InvalidArgument("activity journal without a cursor".into()),
                new_epoch: None,
            };
        };
        let current_epoch = self.table.epoch();
        let matches = |known: Option<&str>| known.is_none_or(|known| known == at.stream_epoch);
        if !matches(asked_epoch) || !matches(current_epoch) {
            return JournalAnswer::Foreign {
                error: ClientError::InvalidPageCut(format!(
                    "activity journal is from stream epoch {}",
                    at.stream_epoch
                )),
                // The next load can only match an epoch that is recorded.
                new_epoch: (asked_epoch == current_epoch).then(|| at.stream_epoch.clone()),
            };
        }
        if at.cursor < cut {
            return JournalAnswer::Foreign {
                error: ClientError::InvalidPageCut(format!(
                    "activity journal is from cursor {}, before the cut at {cut}",
                    at.cursor
                )),
                new_epoch: None,
            };
        }
        JournalAnswer::Current
    }
}
