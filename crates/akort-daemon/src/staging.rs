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

pub(crate) fn stage_batch(tx: &mut Tx, request: &v1::StageBatchRequest) -> Decision {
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
pub(crate) fn read_sealed(
    tx: &Tx,
    reference: &v1::Ref,
    expected_purpose: StagePurpose,
    consumer: &v1::Target,
) -> Result<Vec<u8>, Rejection> {
    read_bound(tx, reference, expected_purpose, consumer, true)
}

/// Host-transaction read of a body already committed into canonical state (e.g. a transcript continuation): any staging principal, same target, purpose and digest checks.
pub(crate) fn read_sealed_as_host(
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

pub(crate) fn read_rows<M: Message + Default>(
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

/// Maintenance GC of idle unsealed chunks and aged sealed/consumed batches, skipping live references; returns rows removed.
pub async fn gc_staged(
    daemon: &crate::daemon::AkortDaemon,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<u64, tonic::Status> {
    daemon
        .host(move |tx| sweep_staged(tx, now.timestamp_millis()))
        .await?
        .map_err(|rejection| tonic::Status::internal(format!("staged gc rejected: {rejection:?}")))
}

const UNSEALED_IDLE_MS: i64 = 60 * 60 * 1000;
const SEALED_UNCONSUMED_MS: i64 = 24 * 60 * 60 * 1000;
const CONSUMED_GRACE_MS: i64 = 60 * 60 * 1000;

fn sweep_staged(tx: &mut Tx, now_ms: i64) -> Result<u64, Rejection> {
    tx.sql
        .execute(
            "UPDATE staged_chunks SET staged_at_ms = ?1 WHERE staged_at_ms IS NULL",
            params![now_ms],
        )
        .map_err(storage)?;
    tx.sql
        .execute(
            "UPDATE staged_batches SET sealed_at_ms = ?1 WHERE sealed_at_ms IS NULL",
            params![now_ms],
        )
        .map_err(storage)?;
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
        .map_err(|error| {
            tracing::warn!(%error, "transcript references unreadable; keeping every staged batch");
            issue(IssueCode::Unsupported)
        })?;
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
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use chrono::{DateTime, Duration, Utc};

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::{AkortDaemon, DaemonConfig};
    use crate::fixture::at;

    const HOUR: i64 = 60 * 60 * 1000;

    struct Harness {
        daemon: Arc<AkortDaemon>,
        clock: Arc<ManualClock>,
        dir: PathBuf,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.daemon.shutdown();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn open(label: &str) -> Harness {
        let dir =
            std::env::temp_dir().join(format!("akort-staging-{label}-{}", uuid::Uuid::now_v7()));
        let clock = Arc::new(ManualClock::new(at(10, 0)));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir).with_clock(clock.clone()))
            .expect("open daemon");
        Harness { daemon, clock, dir }
    }

    impl Harness {
        fn env_target(&self) -> v1::Target {
            v1::Target {
                environment_id: self.daemon.environment_id().to_owned(),
                ..Default::default()
            }
        }

        fn after(&self, ms: i64) -> DateTime<Utc> {
            at(10, 0) + Duration::milliseconds(ms)
        }

        async fn stage(&self, batch_id: &str, body: &str, final_chunk: bool) {
            let request = v1::StageBatchRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: uuid::Uuid::now_v7().to_string(),
                    target: Some(self.env_target()),
                    device_id: "desktop-local".into(),
                    ..Default::default()
                }),
                batch_id: batch_id.to_owned(),
                purpose: Some(StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: digest(body.as_bytes()),
                chunk: body.as_bytes().to_vec(),
                final_chunk,
            };
            self.daemon
                .host(move |tx| stage_batch(tx, &request).map(|_| ()))
                .await
                .expect("host tx")
                .expect("stage accepted");
        }

        async fn consume(&self, batch_id: &str) {
            let target = self.env_target();
            let reference = v1::Ref {
                kind: STAGED_BATCH_KIND.to_owned(),
                id: batch_id.to_owned(),
                revision: 1,
                environment_id: target.environment_id.clone(),
            };
            self.daemon
                .host(move |tx| read_sealed(tx, &reference, StagePurpose::MessageBody, &target))
                .await
                .expect("host tx")
                .expect("read sealed");
        }

        async fn sql_i64(&self, sql: &'static str, batch_id: &str) -> Option<i64> {
            let batch_id = batch_id.to_owned();
            self.daemon
                .host(move |tx| {
                    tx.sql
                        .query_row(sql, params![batch_id], |row| row.get::<_, Option<i64>>(0))
                        .optional()
                        .map(Option::flatten)
                        .map_err(storage)
                })
                .await
                .expect("host tx")
                .expect("query")
        }

        async fn exists(&self, batch_id: &str) -> (bool, bool, bool) {
            let id = batch_id.to_owned();
            self.daemon
                .host(move |tx| {
                    let count = |sql: &str| -> Result<bool, Rejection> {
                        tx.sql
                            .query_row(sql, params![id], |row| row.get::<_, i64>(0))
                            .map(|n| n > 0)
                            .map_err(storage)
                    };
                    Ok((
                        count("SELECT COUNT(*) FROM staged_chunks WHERE batch_id = ?1")?,
                        count("SELECT COUNT(*) FROM staged_batches WHERE batch_id = ?1")?,
                        tx.internal_ref().staged_bindings.contains_key(&id),
                    ))
                })
                .await
                .expect("host tx")
                .expect("query")
        }

        async fn gc(&self, ms: i64) -> u64 {
            gc_staged(&self.daemon, self.after(ms)).await.expect("gc")
        }
    }

    #[tokio::test]
    async fn staging_stamps_staged_and_sealed_times() {
        let h = open("stamps");
        h.stage("open", "partial", false).await;
        h.clock.set(h.after(5));
        h.stage("sealed", "body", true).await;
        let staged = h
            .sql_i64(
                "SELECT staged_at_ms FROM staged_chunks WHERE batch_id = ?1",
                "open",
            )
            .await;
        let sealed = h
            .sql_i64(
                "SELECT sealed_at_ms FROM staged_batches WHERE batch_id = ?1",
                "sealed",
            )
            .await;
        assert_eq!(staged, Some(h.after(0).timestamp_millis()));
        assert_eq!(sealed, Some(h.after(5).timestamp_millis()));
    }

    #[tokio::test]
    async fn staging_read_sealed_sets_consumed_at() {
        let h = open("consumed");
        h.stage("b", "body", true).await;
        let consumed = "SELECT consumed_at_ms FROM staged_batches WHERE batch_id = ?1";
        assert_eq!(h.sql_i64(consumed, "b").await, None);
        h.clock.set(h.after(7));
        h.consume("b").await;
        assert_eq!(
            h.sql_i64(consumed, "b").await,
            Some(h.after(7).timestamp_millis())
        );
        h.clock.set(h.after(9));
        h.consume("b").await;
        assert_eq!(
            h.sql_i64(consumed, "b").await,
            Some(h.after(9).timestamp_millis())
        );
    }

    #[tokio::test]
    async fn staging_gc_unsealed_idle_boundary() {
        let h = open("unsealed");
        h.stage("idle", "partial", false).await;
        assert_eq!(h.gc(HOUR - 1).await, 0);
        assert_eq!(h.exists("idle").await, (true, false, true));
        assert_eq!(h.gc(HOUR).await, 1);
        assert_eq!(h.exists("idle").await, (false, false, false));
    }

    #[tokio::test]
    async fn staging_gc_sealed_unconsumed_boundary() {
        let h = open("unconsumed");
        h.stage("b", "body", true).await;
        assert_eq!(h.gc(24 * HOUR - 1).await, 0);
        assert_eq!(h.exists("b").await, (false, true, true));
        assert_eq!(h.gc(24 * HOUR).await, 1);
        assert_eq!(h.exists("b").await, (false, false, false));
    }

    #[tokio::test]
    async fn staging_gc_consumed_boundary_removes_binding() {
        let h = open("consumed-gc");
        h.stage("b", "body", true).await;
        h.clock.set(h.after(2 * HOUR));
        h.consume("b").await;
        assert_eq!(h.gc(3 * HOUR - 1).await, 0);
        assert_eq!(h.exists("b").await, (false, true, true));
        assert_eq!(h.gc(3 * HOUR).await, 1);
        assert_eq!(h.exists("b").await, (false, false, false));
    }

    #[tokio::test]
    async fn staging_gc_stamps_legacy_rows_without_deleting() {
        let h = open("legacy");
        h.stage("chunks", "partial", false).await;
        h.stage("batch", "body", true).await;
        h.daemon
            .host(|tx| {
                tx.sql
                    .execute_batch(
                        "UPDATE staged_chunks SET staged_at_ms = NULL;
                         UPDATE staged_batches SET sealed_at_ms = NULL;",
                    )
                    .map_err(storage)
            })
            .await
            .expect("host tx")
            .expect("null out");
        let sweep = 100 * HOUR;
        assert_eq!(h.gc(sweep).await, 0);
        assert_eq!(h.exists("chunks").await, (true, false, true));
        assert_eq!(h.exists("batch").await, (false, true, true));
        let stamped = h.after(sweep).timestamp_millis();
        assert_eq!(
            h.sql_i64(
                "SELECT staged_at_ms FROM staged_chunks WHERE batch_id = ?1",
                "chunks"
            )
            .await,
            Some(stamped)
        );
        assert_eq!(
            h.sql_i64(
                "SELECT sealed_at_ms FROM staged_batches WHERE batch_id = ?1",
                "batch"
            )
            .await,
            Some(stamped)
        );
        assert_eq!(h.gc(sweep + HOUR).await, 1);
        assert_eq!(h.gc(sweep + 24 * HOUR).await, 1);
    }

    #[tokio::test]
    async fn staging_gc_keeps_batches_referenced_by_queue_or_transcript() {
        let h = open("live");
        for id in ["queued", "continued", "orphan"] {
            h.stage(id, "body", true).await;
            h.consume(id).await;
        }
        let env = h.daemon.environment_id().to_owned();
        let batch_ref = move |id: &str| v1::Ref {
            kind: STAGED_BATCH_KIND.to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: env.clone(),
        };
        let queued = batch_ref("queued");
        let continued = batch_ref("continued");
        h.daemon
            .host(move |tx| {
                let queue_ref = tx.make_ref("queue", "queue-live", 1);
                tx.put(v1::QueueItem {
                    r#ref: Some(queue_ref),
                    thread_id: "thread-live".into(),
                    order_key: "q000000000001".into(),
                    message_ref: Some(queued),
                    ..Default::default()
                });
                let transcript_ref = tx.make_ref("transcript", "transcript-live", 1);
                tx.put(v1::TranscriptItem {
                    r#ref: Some(transcript_ref),
                    thread_id: "thread-live".into(),
                    body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                        text: "excerpt".into(),
                        continuation_ref: Some(continued),
                        ..Default::default()
                    })),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host tx")
            .expect("put projection rows");
        assert_eq!(h.gc(48 * HOUR).await, 1);
        assert_eq!(h.exists("orphan").await, (false, false, false));
        assert_eq!(h.exists("queued").await, (false, true, true));
        assert_eq!(h.exists("continued").await, (false, true, true));
        h.daemon
            .host(|tx| {
                tx.remove::<v1::QueueItem>("queue-live");
                Ok(())
            })
            .await
            .expect("host tx")
            .expect("drain queue");
        assert_eq!(h.gc(48 * HOUR).await, 1);
        assert_eq!(h.exists("queued").await, (false, false, false));
        assert_eq!(h.exists("continued").await, (false, true, true));
    }
}
