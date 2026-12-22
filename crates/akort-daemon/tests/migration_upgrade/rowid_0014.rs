use akort_daemon::clock::digest_hex;
use akort_daemon::storage::migrate_through;

use crate::common::*;
use crate::peer_lane_support::db;
use crate::released::{CHECKSUMS, all_rows, released};
use crate::support::{ENV, MIGRATION_SQLS};

const ROWID_SENTINEL_TABLES: [&str; 11] = [
    "thread_read_grants",
    "account_sources",
    "model_approval_policies",
    "model_approval_bindings",
    "update_activations",
    "update_resume_list",
    "rotation_attempts",
    "import_sessions",
    "design_approvals",
    "browser_tab_policies",
    "lane_completion_witnesses",
];

pub(crate) fn shipped_0014() -> String {
    digest_hex(&[MIGRATION_SQLS[13].1.as_bytes()])
}

/// Everything 0014 adds: one trigger per sentinel-guarded table.
pub(crate) fn rollback_0014() -> String {
    ROWID_SENTINEL_TABLES
        .iter()
        .map(|table| format!("DROP TRIGGER {table}_rowid_not_below_sentinel;"))
        .chain(["DELETE FROM schema_migrations WHERE version = 14;".to_owned()])
        .collect()
}

#[tokio::test]
async fn wave4_0014_lifts_a_legacy_top_rowid_below_the_sentinel() {
    let dir = TestDir::new("migration-0014-rowid-sentinel");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 13).expect("migrate through 13");
        conn.execute_batch(
            "INSERT INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
               artifact_ref, content_digest, gate_state, created_at_ms)
             VALUES (-2, 'p', 'legacy', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);
             INSERT INTO update_activations (rowid, update_id, listed_at_ms) VALUES (-2, 'u-legacy', 1);",
        )
        .expect("legacy rows at rowid -2");
        let blocked = conn.execute_batch(
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u-blocked', 2)",
        );
        assert!(
            matches!(&blocked, Err(rusqlite::Error::SqliteFailure(_, Some(m))) if m.contains("update_activations rowid -1 is reserved")),
            "0013 alone blocks the omitted-rowid insert: {blocked:?}"
        );
    }
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 20, "{pass}: 1..=20 are applied");
        assert_eq!(
            &after[..12],
            released(12).as_slice(),
            "{pass}: released checksums"
        );
        assert_eq!(
            after[13],
            vec![14.into(), shipped_0014().into()],
            "{pass}: 0014 records the shipped sql"
        );
        assert_eq!(
            all_rows(
                &conn,
                "SELECT rowid, node_id FROM design_approvals ORDER BY rowid"
            ),
            vec![vec![0.into(), "legacy".to_owned().into()]],
            "{pass}: the legacy row keeps its data at rowid 0"
        );
    }
    let conn = db(&dir);
    conn.execute_batch(
        "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
           content_digest, gate_state, created_at_ms)
         VALUES ('p', 'fresh', 1, 'external_fig', 'figma://g', 'd', 'pending', 2);
         INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u-fresh', 2);",
    )
    .expect("omitted-rowid inserts succeed after 0014");
    assert_eq!(
        all_rows(
            &conn,
            "SELECT rowid, update_id FROM update_activations ORDER BY rowid"
        ),
        vec![
            vec![0.into(), "u-legacy".to_owned().into()],
            vec![1.into(), "u-fresh".to_owned().into()],
        ]
    );
    let replaced = conn.execute_batch(
        "INSERT OR REPLACE INTO update_activations (rowid, update_id, listed_at_ms) VALUES (-1, 'u-sentinel', 3)",
    );
    assert!(
        matches!(&replaced, Err(rusqlite::Error::SqliteFailure(_, Some(m))) if m.contains("update_activations rowid -1 is reserved")),
        "an explicit -1 stays refused: {replaced:?}"
    );
}
