//! The host's activity journal: loaded whole on every connection, then kept in step event by event.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_proto::{MAX_ACTIVITY_ROW_BYTES, MAX_ACTIVITY_ROWS};
use prost::Message;

use super::StoreSnapshot;
use super::bounded::{BoundedRow, check_row, rid, rrev};
use crate::{ClientError, v1};

#[cfg(test)]
pub(super) mod tests;

/// The kind of a journal row in `Ref.kind`, also on its deletion.
pub(super) const ACTIVITY_KIND: &str = "activity";
const CURSOR_DIGITS: usize = 20;
const UUID_HEX_DIGITS: usize = 32;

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

/// The cursor an activity row id starts with: 20 digits, `-`, and 32 lowercase hex digits.
pub(super) fn activity_cursor(id: &str) -> Option<u64> {
    let (cursor, unique) = id.split_once('-')?;
    let is_canonical = cursor.len() == CURSOR_DIGITS
        && cursor.bytes().all(|b| b.is_ascii_digit())
        && unique.len() == UUID_HEX_DIGITS
        && unique
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    is_canonical.then(|| cursor.parse().ok()).flatten()
}

/// True iff `id` has the canonical 53-byte journal row form (`{20 digits}-{32 lowercase hex}`).
pub(super) fn is_activity_row_id(id: &str) -> bool {
    activity_cursor(id).is_some()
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

fn refusal(reason: String) -> ClientError {
    ClientError::InvalidArgument(reason)
}

/// Checks a row of an answer: its cursor lies between the floor and the head, and it claims no later floor.
fn check_listed(row: &v1::ActivityEvent, floor: u64, head: u64) -> Result<(), ClientError> {
    check_row(row)?;
    let own = activity_cursor(rid(&row.r#ref)).unwrap_or(0);
    if own <= floor || own > head || row.evicted_through > floor {
        return Err(refusal(format!(
            "activity row at cursor {own} with floor {} in an answer from {floor} to {head}",
            row.evicted_through
        )));
    }
    Ok(())
}

/// Checks a row that arrived in the delta at cursor `at`, which is the row's own.
fn check_live(row: &v1::ActivityEvent, at: u64) -> Result<(), ClientError> {
    check_row(row)?;
    match activity_cursor(rid(&row.r#ref)) {
        Some(own) if own == at => Ok(()),
        own => Err(refusal(format!(
            "activity row names cursor {own:?} in the delta at {at}"
        ))),
    }
}

/// Whether a load may install `journal`: read by the run of the host that accepted the subscription, at `cut` or later.
pub(super) fn check_answer(
    journal: &v1::ActivityJournal,
    subscribed_epoch: Option<&str>,
    cut: u64,
) -> Result<(), ClientError> {
    let Some(subscribed_epoch) = subscribed_epoch else {
        return Err(ClientError::IncompatibleProtocol(
            "the host named no stream epoch when it accepted the subscription".into(),
        ));
    };
    let Some(at) = &journal.at else {
        return Err(refusal("activity journal without a cursor".into()));
    };
    if at.stream_epoch != subscribed_epoch {
        return Err(ClientError::InvalidPageCut(format!(
            "activity journal is from stream epoch {:?}, the subscription from {subscribed_epoch:?}",
            at.stream_epoch
        )));
    }
    if at.cursor < cut {
        return Err(ClientError::InvalidPageCut(format!(
            "activity journal is from cursor {}, before the cut at {cut}",
            at.cursor
        )));
    }
    if journal.evicted_through > at.cursor {
        return Err(refusal(format!(
            "activity journal evicted through {}, after its head {}",
            journal.evicted_through, at.cursor
        )));
    }
    Ok(())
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
            match check_listed(&row, feed.evicted_through, head) {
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

    /// Applies the row of the delta at cursor `at`; the last load already covers every row up to its head.
    pub(super) fn apply_activity(&mut self, row: v1::ActivityEvent, at: u64) {
        if at <= self.activity.head {
            return;
        }
        if let Err(error) = check_live(&row, at) {
            let _ = self.refuse_activity(&row, error);
            return;
        }
        let feed = Arc::make_mut(&mut self.activity);
        feed.insert(row);
        feed.drop_evicted();
    }

    /// Counts and logs a refused row, and hands its error back.
    pub(super) fn refuse_activity(
        &mut self,
        row: &v1::ActivityEvent,
        error: ClientError,
    ) -> Result<(), ClientError> {
        tracing::warn!(id = %rid(&row.r#ref), %error, "malformed activity row refused");
        let feed = Arc::make_mut(&mut self.activity);
        feed.refused = feed.refused.saturating_add(1);
        self.note_rejection(Err(error))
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
