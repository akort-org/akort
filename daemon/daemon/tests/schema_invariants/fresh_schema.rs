use akort_daemon_kernel::storage::DATABASE_FILE;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use rusqlite::Connection;

use super::support::{ENV, Rows, all_rows, db, fresh_db, has_object};
use super::wave4_schema::assert_wave4_schema;
use crate::common::*;

#[tokio::test]
async fn wave4_constraints_hold_on_a_fresh_db() {
    let (_dir, conn) = fresh_db("wave4-fresh");
    assert_wave4_schema(&conn);
}

#[tokio::test]
async fn a_fresh_db_has_every_ledger_table_and_index() {
    let (_dir, conn) = fresh_db("fresh-objects");
    for table in [
        "session_handles",
        "agent_tokens",
        "delta_delivery_cursors",
        "stage_nudges",
        "watcher_cursors",
        "watcher_runs",
        "handoff_packets",
        "receipts",
        "peer_snapshot_cache",
        "read_nonce_seen",
        "remote_dispatches",
        "remote_commands",
        "dispatch_worktrees",
        "peer_outbox",
        "credential_grants",
        "credential_revocations",
        "usage_calls",
        "review_telemetry",
        "guardrail_events",
        "scope_ledgers",
        "project_docs",
        "project_doc_sections",
        "project_doc_paths",
        "project_doc_bodies",
        "project_docs_fts",
        "custom_role_bases",
        "project_repo_bindings",
        "mesh_peer_pins",
        "device_keys",
        "read_challenges",
        "coord_revocations_seen",
        "quarantine_attempts",
        "dispatch_credentials",
        "remote_command_logs",
        "dispatch_tombstones",
        "credential_accounts",
        "resource_scopes",
        "imported_threads",
        "imported_sessions",
    ] {
        assert!(has_object(&conn, "table", table), "missing table {table}");
    }
    for index in [
        "scope_ledgers_node_idx",
        "project_doc_paths_prefix_idx",
        "staged_chunks_age_idx",
        "agent_tokens_agent_revoked",
        "usage_calls_mission_idx",
        "usage_calls_agent_idx",
        "usage_calls_node_idx",
        "review_telemetry_mission_idx",
        "guardrail_events_mission_idx",
        "read_challenges_expires_idx",
        "read_nonce_seen_expires_idx",
        "peer_snapshot_cache_device_idx",
        "remote_dispatches_reserved_idx",
        "dispatch_worktrees_state_idx",
        "resource_scopes_agent_idx",
        "resource_scopes_attempt_idx",
        "imported_threads_source_idx",
        "imported_sessions_session_idx",
    ] {
        assert!(has_object(&conn, "index", index), "missing index {index}");
    }
}

#[tokio::test]
async fn project_docs_are_searchable_through_fts5() {
    let (_dir, conn) = fresh_db("fts5");
    conn.execute(
        "INSERT INTO project_docs_fts (doc_id, section_slug, heading, body)
         VALUES ('doc-1', 'intro', 'Overview', 'lease revocation fencing')",
        [],
    )
    .expect("fts insert");
    assert_eq!(
        all_rows(
            &conn,
            "SELECT doc_id FROM project_docs_fts WHERE project_docs_fts MATCH 'fencing'"
        ),
        vec![vec!["doc-1".to_owned().into()]]
    );
}

const APPLIED: &str = "SELECT version, checksum, applied_at FROM schema_migrations";

fn contents(conn: &Connection) -> [Rows; 2] {
    [
        all_rows(
            conn,
            "SELECT type, name, sql FROM sqlite_master
             WHERE name NOT LIKE 'sqlite_stat%' ORDER BY type, name",
        ),
        all_rows(conn, APPLIED),
    ]
}

#[tokio::test]
async fn reopening_applies_no_migration_twice() {
    let (dir, conn) = fresh_db("schema-reopen");
    let before = contents(&conn);
    drop(conn);
    shutdown(AkortDaemon::open(plain_config(&dir, ENV, clock())).expect("open daemon"));
    assert_eq!(contents(&db(&dir)), before);
}

#[tokio::test]
async fn a_db_with_another_first_schema_is_refused_with_the_reset_text() {
    let (dir, conn) = fresh_db("schema-tampered");
    conn.execute(
        "UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 1",
        [],
    )
    .expect("tamper");
    let before = contents(&conn);
    drop(conn);
    let refused = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ENV, ENV)
            .with_clock(clock()),
    )
    .err()
    .expect("a tampered database never opens")
    .to_string();
    assert!(
        refused.contains("reset") && refused.contains(DATABASE_FILE),
        "{refused}"
    );
    assert_eq!(contents(&db(&dir)), before);
}
