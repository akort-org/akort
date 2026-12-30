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
    assert_eq!(index, 1, "one mission index");
}
