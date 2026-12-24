use std::path::PathBuf;
use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::StagePurpose;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{OptionalExtension, params};

use crate::clock::ManualClock;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::Rejection;
use crate::fixture::at;
use crate::maintenance::gc_staged;
use crate::staging::test_support::storage;
use crate::staging::{STAGED_BATCH_KIND, digest, read_sealed, stage_batch};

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
    let dir = std::env::temp_dir().join(format!("akort-staging-{label}-{}", uuid::Uuid::now_v7()));
    let clock = Arc::new(ManualClock::new(at(10, 0)));
    let daemon =
        AkortDaemon::open(DaemonConfig::new(&dir).with_clock(clock.clone())).expect("open daemon");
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
