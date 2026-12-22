use rusqlite::Connection;

use crate::peer_lane_support::fresh_db;

fn plan(conn: &Connection, sql: &str) -> String {
    conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .expect("explain")
        .query_map([], |row| row.get::<_, String>(3))
        .expect("plan")
        .collect::<Result<Vec<_>, _>>()
        .expect("rows")
        .join("\n")
}

fn assert_uses(conn: &Connection, sql: &str, index: &str) {
    let plan = plan(conn, sql);
    assert!(
        plan.contains(&format!("INDEX {index}")) && !plan.contains("TEMP B-TREE"),
        "expected {index} without a sort in:\n{plan}"
    );
}

#[tokio::test]
async fn gc_scan_uses_the_partial_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-gc");
    assert_uses(
        &conn,
        "SELECT dispatch_id, attempt_id FROM quarantine_attempts
         WHERE direction = 'peer_receive' AND state = 'staged' AND pinned_at_ms IS NULL
           AND gc_done_at_ms IS NULL AND gc_due_at_ms <= 100
         ORDER BY gc_due_at_ms LIMIT 64",
        "quarantine_attempts_gc_idx",
    );
}

#[tokio::test]
async fn active_dispatch_scan_uses_the_state_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-state");
    assert_uses(
        &conn,
        "SELECT dispatch_id FROM remote_dispatches
         WHERE state IN ('staging','dispatched','running','completing','cancel_requested','pending_credential_expiry')",
        "remote_dispatches_state_idx",
    );
}

#[tokio::test]
async fn wip_gc_scan_uses_the_partial_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-wip");
    assert_uses(
        &conn,
        "SELECT dispatch_id FROM remote_dispatches
         WHERE wip_removed_at_ms IS NULL
           AND state IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer')
         LIMIT 64",
        "remote_dispatches_wip_gc_idx",
    );
}

#[tokio::test]
async fn held_slot_scan_uses_the_partial_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-slot");
    assert_uses(
        &conn,
        "SELECT dispatch_id FROM dispatch_worktrees WHERE slot_released_at_ms IS NULL AND slot_id <> ''",
        "dispatch_worktrees_slot_held_idx",
    );
}

#[tokio::test]
async fn unproven_command_scan_uses_the_partial_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-unproven");
    assert_uses(
        &conn,
        "SELECT command_id FROM remote_commands
         WHERE sandbox_cgroup_path IS NOT NULL AND sandbox_exited_at_ms IS NULL",
        "remote_commands_unproven_idx",
    );
}

pub(crate) type Rows = Vec<Vec<rusqlite::types::Value>>;
