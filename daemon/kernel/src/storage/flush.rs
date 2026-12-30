//! Writes one transaction's staged rows, events, receipts and intents to SQLite.

use std::borrow::Cow;

use akort_proto::v1;
use akort_proto::v1::event::Change;
use chrono::{DateTime, Utc};
use prost::Message;
use rusqlite::{Connection, ToSql, params};

use super::codec::{self, MIN_ROW_BYTES, MIN_SNAPSHOT_BYTES};
use super::event_usage;
use super::events::change_identity;
use super::staged::Staged;
use super::tx::RowWrite;
use crate::error::DaemonError;
use crate::state::InternalState;
use crate::stream::{EventScope, receipt_scope};

pub(super) const INTERNAL_SNAPSHOT_KEY: &str = "internal";

#[derive(Debug, Clone)]
pub struct CommitBatch {
    pub events: Vec<(u64, v1::Event, EventScope)>,
    pub head: u64,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn flush(
    sql: &Connection,
    env: &str,
    epoch: &str,
    head: u64,
    staged: &mut Staged,
    internal: &InternalState,
    receipt: Option<&mut v1::Receipt>,
    request_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<CommitBatch, DaemonError> {
    let (mut events, head) = match staged.flushed.batch.take() {
        Some(flushed) => (flushed.events, flushed.head),
        None => (Vec::new(), head),
    };
    let mut cursor = head;
    let mut changes = std::mem::take(&mut staged.events);
    let mut settled_updates: Vec<(String, String, String, Vec<u8>, u64)> = Vec::new();
    for (actor, device_id, mut settled) in staged.settled_receipts.drain(..) {
        let settled_cursor = head + changes.len() as u64 + 1;
        settled.committed_at = Some(v1::Cursor {
            environment_id: env.to_owned(),
            stream_epoch: epoch.to_owned(),
            cursor: settled_cursor,
        });
        let cid = settled.client_request_id.clone();
        let body = settled.encode_to_vec();
        let scope = receipt_scope(&settled);
        changes.push((Change::Receipt(settled), scope));
        settled_updates.push((actor, device_id, cid, body, settled_cursor));
    }
    if let Some(receipt) = receipt {
        let receipt_cursor = head + changes.len() as u64 + 1;
        receipt.committed_at = Some(v1::Cursor {
            environment_id: env.to_owned(),
            stream_epoch: epoch.to_owned(),
            cursor: receipt_cursor,
        });
        changes.push((Change::Receipt(receipt.clone()), receipt_scope(receipt)));
    }
    let mut logged_bytes = 0;
    for (change, scope) in changes {
        cursor += 1;
        let (kind, id) = change_identity(&change);
        crate::state::admit_change(&change)
            .map_err(|reason| DaemonError::Invalid(format!("{kind} {id}: {reason}")))?;
        let event_request_id = match &change {
            Change::Receipt(r) if !r.client_request_id.is_empty() => {
                Some(r.client_request_id.clone())
            }
            _ => request_id.map(str::to_owned),
        };
        let event = v1::Event {
            event_id: format!("{epoch}:{cursor}"),
            client_request_id: event_request_id,
            change: Some(change),
        };
        let (raw, encoded_scope) = (event.encode_to_vec(), scope.encode_to_vec());
        let stored = codec::encode(&raw, MIN_ROW_BYTES)?;
        logged_bytes += event_usage::logged_bytes(&stored.body, &encoded_scope);
        sql.prepare_cached("INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, client_request_id, body, codec, scope, committed_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)")?.execute(params![
                env,
                epoch,
                cursor as i64,
                event.event_id,
                kind,
                id,
                event.client_request_id,
                stored.body.as_ref(),
                stored.codec,
                encoded_scope,
                now.timestamp_millis(),
            ],
        )?;
        events.push((cursor, event, scope));
    }
    if logged_bytes > 0 {
        event_usage::add(sql, logged_bytes)?;
    }
    for (actor, device_id, cid, body, settled_cursor) in settled_updates {
        sql.prepare_cached("UPDATE receipts SET receipt = ?1, committed_cursor = ?2
             WHERE actor = ?3 AND device_id = ?4 AND environment_id = ?5 AND client_request_id = ?6 AND provenance_unknown = 0")?.execute(params![body, settled_cursor as i64, actor, device_id, env, cid],
        )?;
    }
    for write in staged.writes.drain(..) {
        persist_row(sql, &write, cursor)?;
    }
    if staged.internal_backup.is_some() {
        persist_snapshot(sql, cursor, internal)?;
    }
    for intent in staged.outbox.drain(..) {
        sql.prepare_cached("INSERT OR IGNORE INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)")?.execute(params![
                intent.key,
                intent.kind,
                intent.target_kind,
                intent.target_id,
                intent.payload,
                cursor as i64
            ],
        )?;
    }
    Ok(CommitBatch {
        events,
        head: cursor,
    })
}

pub(super) fn persist_snapshot(
    sql: &Connection,
    cursor: u64,
    internal: &InternalState,
) -> Result<(), DaemonError> {
    let json = serde_json::to_string(internal)?;
    let stored = codec::encode(json.as_bytes(), MIN_SNAPSHOT_BYTES)?;
    // A raw snapshot is TEXT; only a frame is a BLOB.
    let body: &dyn ToSql = match &stored.body {
        Cow::Borrowed(_) => &json,
        Cow::Owned(frame) => frame,
    };
    sql.prepare_cached(
        "INSERT INTO state_snapshots (key, cursor, body, codec) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (key) DO UPDATE SET cursor = excluded.cursor, body = excluded.body, codec = excluded.codec",
    )?
    .execute(params![INTERNAL_SNAPSHOT_KEY, cursor as i64, body, stored.codec])?;
    Ok(())
}

fn persist_row(sql: &Connection, write: &RowWrite, cursor: u64) -> Result<(), DaemonError> {
    match (write.kind, &write.body) {
        ("recovery_batches", Some(body)) => {
            let batch = v1::RecoveryBatch::decode(body.as_slice())?;
            sql.prepare_cached("INSERT INTO recovery_batches (recovery_id, revision, body) VALUES (?1, ?2, ?3)
                 ON CONFLICT (recovery_id) DO UPDATE SET revision = excluded.revision, body = excluded.body")?.execute(params![write.key, batch.revision as i64, body],
            )?;
        }
        ("recovery_leads", Some(body)) => {
            let lead = v1::RecoveryLeadEntry::decode(body.as_slice())?;
            sql.prepare_cached("INSERT INTO recovery_leads (recovery_id, lead_id, unresolved, body) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (recovery_id, lead_id) DO UPDATE SET unresolved = excluded.unresolved, body = excluded.body")?.execute(params![lead.recovery_id, lead.lead_id, lead.unresolved, body],
            )?;
        }
        ("recovery_batches" | "recovery_leads", None) => {
            return Err(DaemonError::Invalid(
                "recovery records are retained, never deleted".into(),
            ));
        }
        (kind, Some(body)) => {
            sql.prepare_cached("INSERT INTO entities (kind, id, body, updated_cursor) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (kind, id) DO UPDATE SET body = excluded.body, updated_cursor = excluded.updated_cursor")?.execute(params![kind, write.key, body, cursor as i64],
            )?;
        }
        (kind, None) => {
            sql.prepare_cached("DELETE FROM entities WHERE kind = ?1 AND id = ?2")?
                .execute(params![kind, write.key])?;
        }
    }
    Ok(())
}

/// An outbox payload column read by its SQLite type: `None` for anything but a BLOB, so one row never aborts a reader.
#[doc(hidden)]
pub fn blob_payload(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<Vec<u8>>> {
    Ok(match row.get_ref(idx)? {
        rusqlite::types::ValueRef::Blob(bytes) => Some(bytes.to_vec()),
        _ => None,
    })
}
