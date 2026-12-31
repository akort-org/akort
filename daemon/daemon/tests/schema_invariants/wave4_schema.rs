use rusqlite::Connection;

use super::hardening_cases::hardening_cases;
use super::support::{has_column, has_object};
use super::wave4_case_rows::WAVE4_TABLES;
use super::wave4_cases::wave4_cases;

pub(crate) fn assert_wave4_schema(conn: &Connection) {
    for table in WAVE4_TABLES {
        assert!(has_object(conn, "table", table), "{table} exists");
    }
    for index in [
        "thread_read_grants_active_idx",
        "account_sources_one_refresh_owner_idx",
        "account_sources_pool_idx",
        "model_approval_bindings_live_idx",
        "model_approval_grants_active_mission_idx",
        "model_approval_grants_active_role_idx",
        "rotation_attempts_agent_idx",
        "browser_tab_policies_active_idx",
        "guardrail_events_mission_idx",
    ] {
        assert!(has_object(conn, "index", index), "{index} exists");
    }
    assert!(
        has_object(conn, "view", "account_sources_base_url_authority"),
        "account_sources_base_url_authority view exists"
    );
    let secret_like: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('account_sources')
             WHERE name NOT IN ('secret_ref', 'client_secret_ref')
               AND (name LIKE '%secret%' OR name LIKE '%key%' OR name LIKE '%token%' OR name LIKE '%password%')",
            [],
            |row| row.get(0),
        )
        .expect("pragma");
    assert_eq!(
        secret_like, 0,
        "account_sources holds only references in secret_ref and client_secret_ref"
    );
    for column in ["secret_ref", "client_secret_ref"] {
        assert!(has_column(conn, "account_sources", column), "{column}");
    }
    let failures: Vec<String> = wave4_cases()
        .into_iter()
        .chain(hardening_cases())
        .filter_map(|(name, expected, sql)| {
            conn.execute_batch("SAVEPOINT wave4_case")
                .expect("savepoint");
            let outcome = match conn.execute_batch(&sql) {
                Ok(()) => None,
                Err(rusqlite::Error::SqliteFailure(e, Some(message)))
                    if e.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    Some(message)
                }
                Err(other) => {
                    panic!("{name}: failed for a reason other than a constraint: {other}")
                }
            };
            let undo = if outcome.is_some() || sql.starts_with("DROP TRIGGER") {
                "ROLLBACK TO wave4_case; RELEASE wave4_case"
            } else {
                "RELEASE wave4_case"
            };
            conn.execute_batch(undo).expect("end case");
            match (expected, outcome) {
                (None, None) => None,
                (Some(reason), Some(message)) if message.contains(reason) => None,
                (expected, outcome) => {
                    Some(format!("{name}: expected {expected:?}, got {outcome:?}"))
                }
            }
        })
        .collect();
    assert!(
        failures.is_empty(),
        "wave4 constraints:\n{}",
        failures.join("\n")
    );
}

pub(crate) fn assert_constraint_violation(conn: &Connection, case: &str, sql: &str) {
    match conn.execute_batch(sql) {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::ConstraintViolation => {}
        other => panic!("{case}: expected a constraint violation, got {other:?}"),
    }
}
