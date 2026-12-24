use std::sync::Arc;

use akort_proto::v1;

use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::observers::UsageCallWriter;
use crate::telemetry::UsageCallSink;
use crate::telemetry::test_support::call;

#[tokio::test]
async fn usage_writer_inserts_idempotently_and_never_panics() {
    let dir = std::env::temp_dir().join(format!("akort-telemetry-usage-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
    let head = daemon.head();
    let writer = UsageCallWriter::new(Arc::clone(&daemon));
    let one = call(1, "m1", false, 100, Some(150));
    for _ in 0..2 {
        writer.dispatch(&one).expect("runtime").await.expect("join");
    }
    writer
        .dispatch(&call(2, "m1", true, 50, None))
        .expect("runtime")
        .await
        .expect("join");
    let ordinals = daemon
        .query_ledger(|sql| {
            let mut stmt = sql
                .prepare("SELECT event_id, call_ordinal FROM usage_calls ORDER BY call_ordinal")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .expect("query");
    assert_eq!(
        ordinals,
        [("m1-call-1".to_owned(), 1), ("m1-call-2".to_owned(), 2)],
        "same event_id is recorded once and never consumes an ordinal"
    );
    let projected = daemon.read(|state| {
        state
            .rows::<v1::UsageSample>()
            .values()
            .map(|sample| {
                (
                    sample.event_id.clone(),
                    sample.input_tokens,
                    sample.cached_tokens,
                )
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(
        projected,
        [
            ("m1-call-1".to_owned(), 10, 90),
            ("m1-call-2".to_owned(), 10, 90)
        ],
        "each new call is projected once for the Usage card"
    );
    assert_eq!(
        daemon.head(),
        head + 2,
        "only new calls advance the event log"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn usage_write_without_runtime_is_dropped_not_panicked() {
    let dir = std::env::temp_dir().join(format!("akort-telemetry-rt-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
    let writer = UsageCallWriter::new(daemon);
    writer.record_usage_call(&call(1, "m1", false, 1, None));
    assert!(writer.dispatch(&call(2, "m1", false, 1, None)).is_none());
    let _ = std::fs::remove_dir_all(dir);
}
