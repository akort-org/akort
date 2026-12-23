use akort_daemon::storage::DATABASE_FILE;
use rusqlite::{Connection, params};

use crate::common::*;
use crate::support::ENV;

pub(crate) const PEER_DISPATCH: &str =
    "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id,
     origin_env_id, lease_expires_at, state, last_contact_ms)
     VALUES ('d1', 'repo', 'trusted', 'pool-0', 'env-a', 10, 'running', 1)";

pub(crate) fn assert_peer_lane_fence(conn: &Connection) {
    let defaults: (i64, i64) = conn
        .query_row(
            "SELECT owner_epoch, dispatch_fence FROM dispatch_worktrees WHERE dispatch_id = 'd1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("pre-0011 row survives 0011");
    assert_eq!(defaults, (1, 0));
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run(
        "UPDATE dispatch_worktrees SET owner_epoch = 2, dispatch_fence = 5, lane_id = 'l',
           attempt_id = 'a', tip_sha = 't', exit_code = 0 WHERE dispatch_id = 'd1'"
    ));
    assert!(
        run("UPDATE dispatch_worktrees SET dispatch_fence = 5 WHERE dispatch_id = 'd1'"),
        "an equal fence is not a decrease"
    );
    assert!(
        !run("UPDATE dispatch_worktrees SET dispatch_fence = 4 WHERE dispatch_id = 'd1'"),
        "the fence never decreases"
    );
    assert!(
        !run("UPDATE dispatch_worktrees SET owner_epoch = 1 WHERE dispatch_id = 'd1'"),
        "the epoch never decreases"
    );
    assert!(
        !run(
            "UPDATE dispatch_worktrees SET owner_epoch = 0, dispatch_fence = 9 WHERE dispatch_id = 'd1'"
        ),
        "the epoch is at least 1"
    );
    let kept: (i64, i64) = conn
        .query_row(
            "SELECT owner_epoch, dispatch_fence FROM dispatch_worktrees WHERE dispatch_id = 'd1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("row");
    assert_eq!(kept, (2, 5));
    let column: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('remote_dispatches') WHERE name = 'worktree_path'",
            [],
            |row| row.get(0),
        )
        .expect("pragma");
    assert_eq!(
        column, 1,
        "origin staging rows persist the validated worktree"
    );
}

/// Everything 0011 adds, dropped in dependency order (triggers and indexes before their columns).
pub(crate) const ROLLBACK_0011: &str = "
    DROP TRIGGER dispatch_worktrees_fence_monotonic;
    DROP TRIGGER remote_dispatches_terminal_needs_evidence;
    DROP TRIGGER remote_dispatches_return_identity_immutable;
    DROP TRIGGER remote_dispatches_snapshot_immutable;
    DROP TRIGGER quarantine_attempts_binding_immutable;
    DROP TRIGGER peer_outbox_payload_immutable;
    DROP INDEX remote_dispatches_state_idx;
    DROP INDEX remote_dispatches_wip_gc_idx;
    DROP INDEX quarantine_attempts_gc_idx;
    DROP INDEX dispatch_worktrees_slot_held_idx;
    DROP INDEX remote_commands_dispatch_idx;
    DROP INDEX remote_commands_unproven_idx;
    DROP TABLE mesh_roots_seen;
    ALTER TABLE dispatch_worktrees DROP COLUMN owner_epoch;
    ALTER TABLE dispatch_worktrees DROP COLUMN dispatch_fence;
    ALTER TABLE dispatch_worktrees DROP COLUMN lane_id;
    ALTER TABLE dispatch_worktrees DROP COLUMN attempt_id;
    ALTER TABLE dispatch_worktrees DROP COLUMN tip_sha;
    ALTER TABLE dispatch_worktrees DROP COLUMN exit_code;
    ALTER TABLE dispatch_worktrees DROP COLUMN return_upload;
    ALTER TABLE dispatch_worktrees DROP COLUMN slot_released_at_ms;
    ALTER TABLE dispatch_worktrees DROP COLUMN failure_detail;
    ALTER TABLE remote_dispatches DROP COLUMN worktree_path;
    ALTER TABLE remote_dispatches DROP COLUMN include_untracked;
    ALTER TABLE remote_dispatches DROP COLUMN repo_common_dir;
    ALTER TABLE remote_dispatches DROP COLUMN wip_pack;
    ALTER TABLE remote_dispatches DROP COLUMN wip_removed_at_ms;
    ALTER TABLE remote_dispatches DROP COLUMN start_request;
    ALTER TABLE remote_dispatches DROP COLUMN start_acked_at_ms;
    ALTER TABLE remote_dispatches DROP COLUMN cancel_origin;
    ALTER TABLE remote_dispatches DROP COLUMN return_id;
    ALTER TABLE remote_dispatches DROP COLUMN return_attempt_id;
    ALTER TABLE remote_dispatches DROP COLUMN failure_reason;
    ALTER TABLE remote_dispatches DROP COLUMN peer_exit_proven_at_ms;
    ALTER TABLE remote_dispatches DROP COLUMN operator_confirmed_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN origin_env_id;
    ALTER TABLE quarantine_attempts DROP COLUMN repo_id;
    ALTER TABLE quarantine_attempts DROP COLUMN owner_epoch;
    ALTER TABLE quarantine_attempts DROP COLUMN dispatch_fence;
    ALTER TABLE quarantine_attempts DROP COLUMN ref_name;
    ALTER TABLE quarantine_attempts DROP COLUMN pack_names;
    ALTER TABLE quarantine_attempts DROP COLUMN staged_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN pinned_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN gc_due_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN gc_claimed_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN gc_done_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN pin_ed25519;
    ALTER TABLE remote_commands DROP COLUMN dispatch_id;
    ALTER TABLE remote_commands DROP COLUMN slot_claim;
    ALTER TABLE remote_commands DROP COLUMN exec_spec;
    ALTER TABLE remote_commands DROP COLUMN request_sha256;
    DELETE FROM schema_migrations WHERE version = 11;";

pub(crate) const TERMINAL_STATES: [&str; 5] = [
    "completed",
    "no_change",
    "cancelled",
    "failed",
    "dispatch_orphaned_on_offline_peer",
];

pub(crate) fn db(dir: &TestDir) -> Connection {
    Connection::open(dir.path().join(DATABASE_FILE)).expect("db")
}

pub(crate) fn fresh_db(name: &str) -> (TestDir, Connection) {
    let dir = TestDir::new(name);
    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    (dir, conn)
}

/// Opens the daemon once more (which applies 0011) and asserts it was recorded exactly once.
pub(crate) fn reopen_and_migrate(dir: &TestDir) -> Connection {
    shutdown(open_plain(dir, ENV, clock()));
    let conn = db(dir);
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 11",
            [],
            |row| row.get(0),
        )
        .expect("migration row");
    assert_eq!(applied, 1);
    conn
}

pub(crate) fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |row| row.get::<_, i64>(0),
    )
    .expect("pragma")
        == 1
}

pub(crate) fn has_object(conn: &Connection, kind: &str, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
        params![kind, name],
        |row| row.get::<_, i64>(0),
    )
    .expect("sqlite_master")
        == 1
}

pub(crate) fn assert_peer_lane_schema(conn: &Connection) {
    let columns: &[(&str, &[&str])] = &[
        (
            "remote_dispatches",
            &[
                "include_untracked",
                "repo_common_dir",
                "wip_pack",
                "wip_removed_at_ms",
                "start_request",
                "start_acked_at_ms",
                "cancel_origin",
                "return_id",
                "return_attempt_id",
                "failure_reason",
                "peer_exit_proven_at_ms",
                "operator_confirmed_at_ms",
            ],
        ),
        (
            "quarantine_attempts",
            &[
                "origin_env_id",
                "repo_id",
                "owner_epoch",
                "dispatch_fence",
                "ref_name",
                "pack_names",
                "staged_at_ms",
                "pinned_at_ms",
                "gc_due_at_ms",
                "gc_claimed_at_ms",
                "gc_done_at_ms",
                "pin_ed25519",
            ],
        ),
        (
            "dispatch_worktrees",
            &["slot_released_at_ms", "failure_detail"],
        ),
        (
            "remote_commands",
            &["dispatch_id", "slot_claim", "exec_spec", "request_sha256"],
        ),
        (
            "mesh_roots_seen",
            &["kind", "path", "boot_id", "first_seen_ms", "last_seen_ms"],
        ),
    ];
    for (table, names) in columns {
        for column in *names {
            assert!(has_column(conn, table, column), "{table}.{column}");
        }
    }
    for trigger in [
        "remote_dispatches_terminal_needs_evidence",
        "remote_dispatches_return_identity_immutable",
        "remote_dispatches_snapshot_immutable",
        "quarantine_attempts_binding_immutable",
        "peer_outbox_payload_immutable",
    ] {
        assert!(has_object(conn, "trigger", trigger), "{trigger}");
    }
    for index in [
        "remote_dispatches_state_idx",
        "remote_dispatches_wip_gc_idx",
        "quarantine_attempts_gc_idx",
        "dispatch_worktrees_slot_held_idx",
        "remote_commands_dispatch_idx",
        "remote_commands_unproven_idx",
    ] {
        assert!(has_object(conn, "index", index), "{index}");
    }
}
