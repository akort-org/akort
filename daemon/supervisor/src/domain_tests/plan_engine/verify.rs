use akort_proto::v1::IssueCode;
use rusqlite::params;

use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::{Rejection, issue};
use crate::plan_engine::verify::*;

fn sql_error(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

#[tokio::test]
async fn text_typed_verify_row_is_isolated_per_attempt_and_never_aborts_sweep() {
    let dir = std::env::temp_dir().join(format!("akort-verify-p2b-{}", uuid::Uuid::now_v7()));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
    let bad_id = uuid::Uuid::now_v7().to_string();
    let good_id = uuid::Uuid::now_v7().to_string();
    let binding = serde_json::to_vec(&AttemptBinding {
        project_id: "proj-1".into(),
        repo_root: None,
        owner_epoch: 0,
        ..Default::default()
    })
    .expect("serialize binding");
    let (bad_key, good_key) = (intent_key(&bad_id), intent_key(&good_id));
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
                         VALUES (?1, ?2, 'plan_nodes', 'lane-bad', 'not-a-blob', 'claimed', 1, 1)",
                    params![bad_key, VERIFY_KIND],
                )
                .map_err(sql_error)?;
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
                         VALUES (?1, ?2, 'plan_nodes', 'lane-good', ?3, 'claimed', 1, 2)",
                    params![good_key, VERIFY_KIND, binding],
                )
                .map_err(sql_error)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed outbox");

    let (bad_probe, good_probe) = (bad_id.clone(), good_id.clone());
    let (bad_res, good_res) = daemon
        .host(move |tx| {
            Ok((
                attempt_row(tx, &bad_probe).map(|opt| opt.map(|r| r.binding.project_id)),
                attempt_row(tx, &good_probe).map(|opt| opt.map(|r| r.binding.project_id)),
            ))
        })
        .await
        .expect("host")
        .expect("probe");
    assert!(
        matches!(bad_res, Ok(None)),
        "TEXT payload must be isolated per attempt as Ok(None), not a query error: {bad_res:?}"
    );
    assert!(
        matches!(good_res, Ok(Some(ref project)) if project == "proj-1"),
        "healthy BLOB attempt still decodes: {good_res:?}"
    );

    let config = VerifyConfig::default();
    sweep_orphans(&daemon, &config, chrono::Utc::now())
        .await
        .expect("sweep_orphans must not abort on a single TEXT verify row");

    let good_key = intent_key(&good_id);
    let good_state: String = daemon
        .query_ledger(move |conn| {
            Ok(conn.query_row(
                "SELECT state FROM outbox WHERE intent_key = ?1",
                params![good_key],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("good state");
    assert_eq!(
        good_state, "pending",
        "healthy stranded claim was recovered"
    );

    let bad_meta_id = uuid::Uuid::now_v7().to_string();
    let bad_meta_key = intent_key(&bad_meta_id);
    let binding2 = serde_json::to_vec(&AttemptBinding {
        project_id: "proj-2".into(),
        repo_root: None,
        owner_epoch: 0,
        ..Default::default()
    })
    .expect("serialize binding 2");
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
                         VALUES (?1, ?2, 'plan_nodes', 'lane-bad-meta', ?3, 'claimed', 'not-an-int', 3)",
                    params![bad_meta_key, VERIFY_KIND, binding2],
                )
                .map_err(sql_error)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed bad metadata");
    let meta_probe = bad_meta_id.clone();
    let meta_res = daemon
        .host(move |tx| Ok(attempt_row(tx, &meta_probe).map(|opt| opt.is_some())))
        .await
        .expect("host")
        .expect("probe");
    assert!(
        matches!(meta_res, Ok(false)),
        "corrupt claim_generation metadata must isolate per attempt as Ok(None): {meta_res:?}"
    );
    sweep_orphans(&daemon, &config, chrono::Utc::now())
        .await
        .expect("sweep_orphans must not abort on corrupt verify metadata");

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
