use akort_proto::v1;

use crate::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_kernel::telemetry::record_usage_call;
use akort_daemon_kernel::telemetry::test_support::call;

#[tokio::test]
async fn a_repeated_usage_call_is_recorded_once_and_consumes_no_ordinal() {
    let dir = std::env::temp_dir().join(format!("akort-telemetry-usage-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
    let head = daemon.head();
    for usage in [
        call(1, "m1", false, 100, Some(150)),
        call(1, "m1", false, 100, Some(150)),
        call(2, "m1", true, 50, None),
    ] {
        daemon
            .host(move |tx| record_usage_call(tx, &usage))
            .await
            .expect("host")
            .expect("record");
    }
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
