//! What one page's selection reads: rows past an ordinal, and a walk outwards from a row.

use std::ops::ControlFlow;

use akort_proto::v1;
use rusqlite::params;

use super::derived::stored_ordinal;
use super::{Order, ThreadKey, Transcripts, corrupt, item, ordinal, sql};
use crate::error::DaemonError;

/// Whether a walk goes on past the row just shown.
pub(crate) type Step = Result<ControlFlow<()>, prost::DecodeError>;

/// Rows one query of a [`Transcripts::walk_bodies`] reads at most.
#[doc(hidden)]
pub const WALK_CHUNK: usize = 32;

const PAST_ORDINAL: &str = "SELECT id, body FROM transcript_items
     WHERE thread_id = ?1 AND ordinal > ?2 ORDER BY ordinal, id LIMIT ?3";
const BODIES_AFTER: &str = "SELECT id, ordinal, body FROM transcript_items
     WHERE thread_id = ?1 AND (ordinal, id) > (?2, ?3) ORDER BY ordinal, id LIMIT ?4";
const BODIES_BEFORE: &str = "SELECT id, ordinal, body FROM transcript_items
     WHERE thread_id = ?1 AND (ordinal, id) < (?2, ?3) ORDER BY ordinal DESC, id DESC LIMIT ?4";

impl Transcripts<'_> {
    /// Highest ordinal in the thread, from its last index entry.
    pub fn newest_ordinal(&self, thread_id: &str) -> Result<Option<u64>, DaemonError> {
        let newest = self.rows(sql::MAX_ORDINAL, [thread_id], |row| ordinal(row.get(0)?))?;
        Ok(newest.first().copied())
    }

    /// The first `limit` rows of the thread whose ordinal is above `after`.
    pub fn past_ordinal(
        &self,
        thread_id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        // No stored ordinal exceeds `i64::MAX`, so nothing follows a bound past it.
        let Ok(after) = i64::try_from(after) else {
            return Ok(Vec::new());
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.rows(PAST_ORDINAL, params![thread_id, after, limit], item)
    }

    /// Shows `visit` each stored body past `from`, outwards in `order`, until it breaks; keeps none of them.
    #[doc(hidden)]
    pub fn walk_bodies(
        &self,
        thread_id: &str,
        from: ThreadKey,
        order: Order,
        visit: &mut dyn FnMut(&[u8]) -> Step,
    ) -> Result<(), DaemonError> {
        let mut stmt = self.sql.prepare_cached(match order {
            Order::Ascending => BODIES_AFTER,
            Order::Descending => BODIES_BEFORE,
        })?;
        let mut next = Some(from);
        while let Some((edge, id)) = next.take() {
            let edge = stored_ordinal(edge).map_err(DaemonError::Invalid)?;
            let mut rows = stmt.query(params![thread_id, edge, id, WALK_CHUNK as i64])?;
            let mut read = 0;
            while let Some(row) = rows.next()? {
                crate::transcript_work::visited();
                let id: String = row.get(0)?;
                let body = row.get_ref(2)?.as_blob();
                let body = body.map_err(|error| corrupt(&id, error))?;
                if visit(body).map_err(|error| corrupt(&id, error))?.is_break() {
                    return Ok(());
                }
                read += 1;
                if read == WALK_CHUNK {
                    next = Some((ordinal(row.get(1)?)?, id));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
