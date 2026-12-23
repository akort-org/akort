use super::grants::wave4_db;
use super::wave4_rows::refused_with;
use super::*;

pub(super) fn refused_any(conn: &Connection, sql: &str) {
    match conn.execute_batch(sql) {
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::ConstraintViolation => {}
        other => panic!("{sql}\nexpected a constraint refusal, got {other:?}"),
    }
}

#[test]
fn guardrail_events_admit_executed_model_mismatch_and_refuse_untyped_ids() {
    let conn = wave4_db();
    conn.execute(
        "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
         VALUES ('e1', 'm', ?1, 't')",
        params![crate::error::GuardrailKind::ExecutedModelMismatch.as_str()],
    )
    .expect("executed_model_mismatch is a guardrail kind");
    refused_with(
        &conn,
        "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
         VALUES (NULL, 'm', 'stale_sha_blocked', 't')",
        "NOT NULL constraint failed: guardrail_events.event_id",
    );
    refused_with(
        &conn,
        "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
         VALUES ('e2', 'm', 'lead_direct_work', 't')",
        "guardrail_events_kind",
    );
    refused_any(
        &conn,
        "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
         VALUES ('', 'm', 'stale_sha_blocked', 't')",
    );
    refused_any(
        &conn,
        "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
         VALUES (X'6533', 'm', 'stale_sha_blocked', 't')",
    );
    let index: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
               AND name = 'guardrail_events_mission_idx' AND tbl_name = 'guardrail_events'",
            [],
            |row| row.get(0),
        )
        .expect("index");
    assert_eq!(index, 1, "the mission index survives the rebuild");
}

#[test]
fn guardrail_events_rebuild_keeps_every_row() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_through(&mut conn, 12).expect("0012");
    conn.execute_batch(
        "INSERT INTO guardrail_events (event_id, mission_id, kind, plan_node_id, detail, occurred_at)
           VALUES ('e1', 'm', 'stale_sha_blocked', 'n', 'd', 't1'),
                  (NULL, 'm', 'file_lock_conflict_prevented', NULL, NULL, 't2');",
    )
    .expect("legacy rows");
    migrate(&mut conn).expect("0013");
    let rows: Vec<String> = conn
        .prepare(
            "SELECT event_id || '|' || kind || '|' || COALESCE(plan_node_id, '-') || '|'
               || COALESCE(detail, '-') || '|' || occurred_at
             FROM guardrail_events ORDER BY occurred_at",
        )
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], "e1|stale_sha_blocked|n|d|t1");
    assert!(
        rows[1].starts_with("legacy-") && rows[1].ends_with("|file_lock_conflict_prevented|-|-|t2"),
        "a legacy NULL id gets a durable one: {}",
        rows[1]
    );
}

#[test]
fn guardrail_events_fallback_ids_never_collide_with_existing_ids() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_through(&mut conn, 12).expect("0012");
    conn.execute_batch(
        "INSERT INTO guardrail_events (rowid, event_id, mission_id, kind, occurred_at)
           VALUES (1, NULL, 'm', 'stale_sha_blocked', 't1'),
                  (2, 'legacy-1', 'm', 'stale_sha_blocked', 't2'),
                  (3, X'6533', 'm', 'stale_sha_blocked', 't3');",
    )
    .expect("legacy rows");
    migrate(&mut conn).expect("0013");
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT event_id, occurred_at FROM guardrail_events ORDER BY occurred_at")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(rows.len(), 3, "every row survives: {rows:?}");
    assert_eq!(rows[1], ("legacy-1".to_owned(), "t2".to_owned()));
    let ids: std::collections::BTreeSet<&str> = rows.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids.len(), 3, "the ids are distinct: {rows:?}");
    assert!(rows.iter().all(|(id, _)| !id.is_empty()));
}

#[test]
fn guardrail_events_fallback_ids_never_collide_for_negative_rowids() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_through(&mut conn, 12).expect("0012");
    conn.execute_batch(
        "INSERT INTO guardrail_events (rowid, event_id, mission_id, kind, occurred_at)
           VALUES (-1, NULL, 'm', 'stale_sha_blocked', 't1'),
                  (2, 'legacy--1', 'm', 'stale_sha_blocked', 't2');",
    )
    .expect("legacy rows");
    migrate(&mut conn).expect("0013");
    let rows: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT event_id, typeof(event_id), occurred_at FROM guardrail_events ORDER BY occurred_at",
        )
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(rows.len(), 2, "every row survives: {rows:?}");
    assert_eq!(rows[1].0, "legacy--1");
    assert_ne!(rows[0].0, rows[1].0, "the ids are distinct: {rows:?}");
    assert!(
        rows.iter()
            .all(|(id, ty, _)| !id.is_empty() && ty == "text")
    );
}

#[test]
fn a_predecessor_sentinel_rowid_never_blocks_inserts_or_gets_replaced() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_through(&mut conn, 12).expect("0012");
    conn.execute_batch(
        "INSERT INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
           artifact_ref, content_digest, gate_state, created_at_ms)
           VALUES (-1, 'p', 'n', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);",
    )
    .expect("predecessor row at rowid -1");
    migrate(&mut conn).expect("0013");
    conn.execute_batch(
        "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
           content_digest, gate_state, created_at_ms)
           VALUES ('p', 'n2', 1, 'external_fig', 'figma://g', 'd', 'pending', 2);",
    )
    .expect("an ordinary insert after a predecessor row at rowid -1");
    let fresh: i64 = conn
        .query_row(
            "SELECT rowid FROM design_approvals WHERE node_id = 'n2'",
            [],
            |row| row.get(0),
        )
        .expect("fresh row");
    assert_eq!(fresh, 0, "SQLite allocates max(rowid) + 1");
    refused_with(
        &conn,
        "INSERT OR REPLACE INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
           artifact_ref, content_digest, gate_state, created_at_ms)
           VALUES (-1, 'p', 'n3', 1, 'external_fig', 'figma://h', 'e', 'pending', 3)",
        "design_approvals rowid -1 is reserved",
    );
    let kept: (String, String, i64) = conn
        .query_row(
            "SELECT node_id, artifact_ref, created_at_ms FROM design_approvals WHERE rowid = -1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the predecessor row survives");
    assert_eq!(kept, ("n".into(), "figma://f".into(), 1));
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM design_approvals", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(count, 2);
}
