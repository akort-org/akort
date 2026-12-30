//! Write-through: a transcript row reaches its table the moment a transaction puts it.

use akort_proto::v1;
use akort_proto::v1::event::Change;
use prost::Message;
use rusqlite::{Connection, ToSql, params_from_iter};

use super::derived::{Columns, stored_ordinal};
use super::{corrupt, sql};
use crate::error::DaemonError;
use crate::state::{Entity, ref_id};
use crate::storage::{Tx, codec};

impl Entity for v1::TranscriptItem {
    const KIND: &'static str = "transcript";

    fn key(&self) -> String {
        ref_id(&self.r#ref)
    }

    fn change(&self) -> Option<Change> {
        Some(Change::TranscriptItem(self.clone()))
    }

    fn admit(&self) -> Result<(), String> {
        akort_proto::validate_transcript_item(self).map_err(|error| error.to_string())?;
        stored_ordinal(self.ordinal).map(drop)
    }

    fn stored(tx: &mut Tx<'_>, key: &str) -> Option<Self> {
        match tx.transcripts().get(key) {
            Ok(row) => row,
            Err(error) => {
                tx.fail_row(Self::KIND, key, error);
                None
            }
        }
    }

    fn store(self, tx: &mut Tx<'_>, key: String) {
        if let Err(error) = replace(tx.sql, &key, &self, tx.next_event_cursor()) {
            tx.fail_row(Self::KIND, &key, error);
        }
    }

    fn erase(tx: &mut Tx<'_>, key: &str) {
        if let Err(error) = delete(tx.sql, key) {
            tx.fail_row(Self::KIND, key, error);
        }
    }
}

/// Stores `item` as row `id`, over any earlier version and its references.
pub(super) fn replace(
    conn: &Connection,
    id: &str,
    item: &v1::TranscriptItem,
    cursor: u64,
) -> Result<(), DaemonError> {
    conn.prepare_cached(sql::DELETE_REFS)?.execute([id])?;
    let raw = item.encode_to_vec();
    let stored = codec::encode(&raw, codec::MIN_ROW_BYTES)?;
    insert(
        conn,
        id,
        item,
        &stored.body,
        cursor as i64,
        Some(stored.codec),
    )
}

/// Stores a row whose references are not stored yet; `None` is migration 20, whose table has no `codec`.
pub(super) fn insert(
    conn: &Connection,
    id: &str,
    item: &v1::TranscriptItem,
    body: &[u8],
    updated_cursor: i64,
    codec: Option<i64>,
) -> Result<(), DaemonError> {
    let columns = Columns::of(item).map_err(|reason| corrupt(id, reason))?;
    let row: [&dyn ToSql; 8] = [
        &id,
        &item.thread_id,
        &columns.ordinal,
        &item.turn_id,
        &columns.marker_id,
        &columns.import_scope,
        &body,
        &updated_cursor,
    ];
    let statement = codec.map_or(sql::INSERT_0020, |_| sql::UPSERT);
    let codec = codec.iter().map(|codec| codec as &dyn ToSql);
    conn.prepare_cached(statement)?
        .execute(params_from_iter(row.into_iter().chain(codec)))?;
    let mut insert_ref = conn.prepare_cached(sql::INSERT_REF)?;
    for (role, ref_id) in &columns.refs {
        insert_ref.execute([role.as_str(), ref_id, id])?;
    }
    Ok(())
}

fn delete(conn: &Connection, id: &str) -> Result<(), DaemonError> {
    conn.prepare_cached(sql::DELETE_REFS)?.execute([id])?;
    conn.prepare_cached(sql::DELETE)?.execute([id])?;
    Ok(())
}

#[cfg(test)]
mod tests;
