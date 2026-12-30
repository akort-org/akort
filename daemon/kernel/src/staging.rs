//! `StageBatch`: ordered chunks under one purpose, sealed in their own tables (never the state snapshot) once the digest matches.

use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::{IssueCode, StagePurpose};
use prost::Message;
use rusqlite::{OptionalExtension, params};

use crate::error::{Rejection, invalid, issue, not_found};
use crate::mission::{enum_field, target};
use crate::state::StagedBinding;
use crate::storage::{Accepted, Decision, Tx};

pub const MAX_CHUNK: usize = 1024 * 1024;
pub const STAGED_BATCH_KIND: &str = "staged_batch";

/// Content digest shared with `akort_client::staging::digest`: `fnv1a64:<16 hex>` over the body.
pub fn digest(bytes: &[u8]) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let hash = bytes.iter().fold(OFFSET, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    });
    format!("fnv1a64:{hash:016x}")
}

fn storage(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

/// Canonical scope of a target below its environment; empty means environment-wide.
pub fn target_key(target: &v1::Target) -> String {
    [
        ("project", &target.project_id),
        ("mission", &target.mission_id),
        ("node", &target.node_id),
        ("thread", &target.thread_id),
        ("turn", &target.turn_id),
        ("entity", &target.entity_id),
    ]
    .into_iter()
    .filter_map(|(name, value)| {
        value
            .as_deref()
            .filter(|v| !v.is_empty())
            .map(|v| format!("{name}={v}"))
    })
    .collect::<Vec<_>>()
    .join(";")
}

#[doc(hidden)]
pub fn stage_batch(tx: &mut Tx, request: &v1::StageBatchRequest) -> Decision {
    let purpose: StagePurpose = enum_field("purpose", request.purpose)?;
    if request.batch_id.is_empty() || request.chunk.len() > MAX_CHUNK {
        return Err(invalid());
    }
    let sealed: bool = tx
        .sql
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM staged_batches WHERE batch_id = ?1)",
            params![request.batch_id],
            |row| row.get(0),
        )
        .map_err(storage)?;
    let (count, first_purpose): (u64, Option<i32>) = tx
        .sql
        .query_row(
            "SELECT COUNT(*), MIN(purpose) FROM staged_chunks WHERE batch_id = ?1",
            params![request.batch_id],
            |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)),
        )
        .map_err(storage)?;
    if sealed || first_purpose.is_some_and(|p| p != purpose as i32) || count != request.ordinal {
        return Err(invalid());
    }
    let tgt = target(&request.meta)?;
    let binding = StagedBinding {
        principal_id: tx.actor.to_owned(),
        environment_id: tgt.environment_id.clone(),
        target_key: target_key(tgt),
    };
    if request.ordinal == 0 {
        tx.internal()
            .staged_bindings
            .insert(request.batch_id.clone(), binding);
    } else if tx.internal_ref().staged_bindings.get(&request.batch_id) != Some(&binding) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    tx.sql
        .execute(
            "INSERT INTO staged_chunks (batch_id, ordinal, purpose, chunk, staged_at_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                request.batch_id,
                request.ordinal as i64,
                purpose as i32,
                request.chunk,
                tx.now.timestamp_millis()
            ],
        )
        .map_err(storage)?;
    if !request.final_chunk {
        let chunk = tx.make_ref("staged_chunk", &request.batch_id, request.ordinal + 1);
        return Ok(Accepted::intent(request.ordinal + 1, Some(chunk)));
    }
    let body: Vec<u8> = {
        let mut statement = tx
            .sql
            .prepare("SELECT chunk FROM staged_chunks WHERE batch_id = ?1 ORDER BY ordinal")
            .map_err(storage)?;
        let chunks = statement
            .query_map(params![request.batch_id], |row| row.get::<_, Vec<u8>>(0))
            .map_err(storage)?;
        let mut body = Vec::new();
        for chunk in chunks {
            body.extend(chunk.map_err(storage)?);
        }
        body
    };
    if digest(&body) != request.digest {
        return Err(invalid());
    }
    tx.sql
        .execute(
            "INSERT INTO staged_batches (batch_id, purpose, digest, body, sealed_cursor, sealed_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                request.batch_id,
                purpose as i32,
                request.digest,
                body,
                tx.next_cursor as i64,
                tx.now.timestamp_millis()
            ],
        )
        .map_err(storage)?;
    tx.sql
        .execute(
            "DELETE FROM staged_chunks WHERE batch_id = ?1",
            params![request.batch_id],
        )
        .map_err(storage)?;
    let sealed = tx.make_ref(STAGED_BATCH_KIND, &request.batch_id, 1);
    Ok(Accepted::completed(1, Some(sealed)))
}

/// Reads a sealed batch for `consumer`: same principal, host and target (unless staged environment-wide).
#[doc(hidden)]
pub fn read_sealed(
    tx: &Tx,
    reference: &v1::Ref,
    expected_purpose: StagePurpose,
    consumer: &v1::Target,
) -> Result<Vec<u8>, Rejection> {
    read_bound(tx, reference, expected_purpose, consumer, true)
}

/// Host-transaction read of a body already committed into canonical state (e.g. a transcript continuation): any staging principal, same target, purpose and digest checks.
#[doc(hidden)]
pub fn read_sealed_as_host(
    tx: &Tx,
    reference: &v1::Ref,
    expected_purpose: StagePurpose,
    consumer: &v1::Target,
) -> Result<Vec<u8>, Rejection> {
    if tx.actor != HOST_ACTOR {
        return Err(issue(IssueCode::PermissionDenied));
    }
    read_bound(tx, reference, expected_purpose, consumer, false)
}

/// Reads the body of a queue item already admitted, for its promotion only: whoever queued it proved the same
/// principal then, and another one (an owner decision, a turn end) may start it. Takes the item, never a request's ref.
#[doc(hidden)]
pub fn read_committed(
    tx: &Tx,
    queue_item_id: &str,
    consumer: &v1::Target,
) -> Result<Vec<u8>, Rejection> {
    let item = tx
        .get::<v1::QueueItem>(queue_item_id)
        .ok_or_else(not_found)?;
    let message = item.message_ref.as_ref().ok_or_else(invalid)?;
    read_bound(tx, message, StagePurpose::MessageBody, consumer, false)
}

const HOST_ACTOR: &str = "host";

fn read_bound(
    tx: &Tx,
    reference: &v1::Ref,
    expected_purpose: StagePurpose,
    consumer: &v1::Target,
    same_principal: bool,
) -> Result<Vec<u8>, Rejection> {
    if reference.kind != STAGED_BATCH_KIND || reference.id.is_empty() {
        return Err(invalid());
    }
    if !reference.environment_id.is_empty() && reference.environment_id != tx.env {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let binding = tx
        .internal_ref()
        .staged_bindings
        .get(&reference.id)
        .ok_or_else(|| issue(IssueCode::PermissionDenied))?;
    let thread_entity_only_ok = consumer.thread_id.is_some()
        && consumer.entity_id.is_some()
        && binding.target_key
            == target_key(&v1::Target {
                environment_id: consumer.environment_id.clone(),
                mission_id: None,
                thread_id: consumer.thread_id.clone(),
                entity_id: consumer.entity_id.clone(),
                ..Default::default()
            });
    let target_ok = binding.target_key.is_empty()
        || binding.target_key == target_key(consumer)
        || thread_entity_only_ok;
    if (same_principal && binding.principal_id != tx.actor)
        || binding.environment_id != tx.env
        || consumer.environment_id != tx.env
        || !target_ok
    {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let row: Option<(i32, String, Vec<u8>)> = tx
        .sql
        .query_row(
            "SELECT purpose, digest, body FROM staged_batches WHERE batch_id = ?1",
            params![reference.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(storage)?;
    let (purpose, saved_digest, body) = row.ok_or_else(not_found)?;
    if purpose != expected_purpose as i32 || digest(&body) != saved_digest {
        return Err(invalid());
    }
    tx.sql
        .execute(
            "UPDATE staged_batches SET consumed_at_ms = MAX(COALESCE(consumed_at_ms, 0), ?2) WHERE batch_id = ?1",
            params![reference.id, tx.now.timestamp_millis()],
        )
        .map_err(storage)?;
    Ok(body)
}

#[doc(hidden)]
pub fn read_rows<M: Message + Default>(
    tx: &Tx,
    reference: &v1::Ref,
    expected_purpose: StagePurpose,
    consumer: &v1::Target,
) -> Result<Vec<M>, Rejection> {
    let bytes = read_sealed(tx, reference, expected_purpose, consumer)?;
    let mut slice = bytes.as_slice();
    let mut rows = Vec::new();
    while !slice.is_empty() {
        rows.push(M::decode_length_delimited(&mut slice).map_err(|_| invalid())?);
    }
    Ok(rows)
}

const UNSEALED_IDLE_MS: i64 = 60 * 60 * 1000;
const SEALED_UNCONSUMED_MS: i64 = 24 * 60 * 60 * 1000;
const CONSUMED_GRACE_MS: i64 = 60 * 60 * 1000;

#[doc(hidden)]
pub fn sweep_staged(tx: &mut Tx, now_ms: i64) -> Result<u64, Rejection> {
    let idle_chunk_sets = batch_ids(
        tx,
        "SELECT DISTINCT c.batch_id FROM staged_chunks c
         WHERE c.staged_at_ms <= ?1
           AND NOT EXISTS (SELECT 1 FROM staged_chunks n WHERE n.batch_id = c.batch_id AND n.staged_at_ms > ?1)",
        params![now_ms - UNSEALED_IDLE_MS],
    )?;
    let expired_batches = batch_ids(
        tx,
        "SELECT batch_id FROM staged_batches
         WHERE (consumed_at_ms IS NULL AND sealed_at_ms <= ?1) OR consumed_at_ms <= ?2",
        params![now_ms - SEALED_UNCONSUMED_MS, now_ms - CONSUMED_GRACE_MS],
    )?;
    if idle_chunk_sets.is_empty() && expired_batches.is_empty() {
        return Ok(0);
    }
    let live = live_staged_references(tx, idle_chunk_sets.iter().chain(&expired_batches))?;
    let mut removed = 0u64;
    let mut unbound = Vec::new();
    for batch_id in idle_chunk_sets.iter().filter(|id| !live.contains(*id)) {
        removed += tx
            .sql
            .execute(
                "DELETE FROM staged_chunks WHERE batch_id = ?1",
                params![batch_id],
            )
            .map_err(storage)? as u64;
        unbound.push(batch_id);
    }
    for batch_id in expired_batches.iter().filter(|id| !live.contains(*id)) {
        removed += tx
            .sql
            .execute(
                "DELETE FROM staged_batches WHERE batch_id = ?1",
                params![batch_id],
            )
            .map_err(storage)? as u64;
        unbound.push(batch_id);
    }
    if unbound
        .iter()
        .any(|id| tx.internal_ref().staged_bindings.contains_key(*id))
    {
        let bindings = &mut tx.internal().staged_bindings;
        for batch_id in unbound {
            bindings.remove(batch_id);
        }
    }
    Ok(removed)
}

fn batch_ids(tx: &Tx, sql: &str, args: impl rusqlite::Params) -> Result<Vec<String>, Rejection> {
    let mut statement = tx.sql.prepare(sql).map_err(storage)?;
    let rows = statement
        .query_map(args, |row| row.get::<_, String>(0))
        .map_err(storage)?;
    rows.collect::<Result<_, _>>().map_err(storage)
}

/// Which of `batch_ids` a queued message body or a transcript continuation still reaches.
fn live_staged_references<'q>(
    tx: &Tx,
    batch_ids: impl Iterator<Item = &'q String>,
) -> Result<BTreeSet<String>, Rejection> {
    let batch_ids: BTreeSet<&str> = batch_ids.map(String::as_str).collect();
    let mut live = tx
        .transcripts()
        .referenced_batches(&batch_ids)
        .map_err(crate::transcript::unreadable)?;
    live.extend(
        tx.rows::<v1::QueueItem>()
            .values()
            .filter_map(|item| item.message_ref.as_ref())
            .filter(|reference| reference.kind == STAGED_BATCH_KIND)
            .map(|reference| reference.id.clone()),
    );
    Ok(live)
}

#[cfg(test)]
mod gc_tests;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    #[doc(hidden)]
    pub fn storage(error: rusqlite::Error) -> crate::error::Rejection {
        super::storage(error)
    }
}
