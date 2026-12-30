use rusqlite::{Connection, params};

use super::support::{fresh_db, has_column, has_object};

const PEER_DISPATCH: &str =
    "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id,
     origin_env_id, lease_expires_at, state, last_contact_ms)
     VALUES ('d1', 'repo', 'trusted', 'pool-0', 'env-a', 10, 'running', 1)";

fn assert_peer_lane_fence(conn: &Connection) {
    let defaults: (i64, i64) = conn
        .query_row(
            "SELECT owner_epoch, dispatch_fence FROM dispatch_worktrees WHERE dispatch_id = 'd1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("dispatch row");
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

const TERMINAL_STATES: [&str; 5] = [
    "completed",
    "no_change",
    "cancelled",
    "failed",
    "dispatch_orphaned_on_offline_peer",
];

fn assert_peer_lane_schema(conn: &Connection) {
    let columns: &[(&str, &[&str])] = &[
        (
            "remote_dispatches",
            &[
                "include_untracked",
                "repo_common_dir",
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

#[tokio::test]
async fn dispatch_fence_and_epoch_never_decrease() {
    let (_dir, conn) = fresh_db("peer-lane-fence");
    conn.execute(PEER_DISPATCH, []).expect("dispatch row");
    assert_peer_lane_fence(&conn);
}

#[tokio::test]
async fn peer_lane_has_every_column_index_and_trigger() {
    let (_dir, conn) = fresh_db("peer-lane-schema");
    assert_peer_lane_schema(&conn);
}

fn insert_dispatch(conn: &Connection, id: &str, state: &str, start_request: Option<&[u8]>) {
    conn.execute(
        "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
           owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state,
           updated_cursor, start_request)
         VALUES (?1, 'mission', ?1, 'agent', 'env-peer', 1, 1, '', '', 10, ?2, 1, ?3)",
        params![id, state, start_request],
    )
    .expect("dispatch row");
}

/// Moves a fresh `running` row to `state` in one UPDATE whose post-image also sets `evidence`.
fn terminal_write(
    conn: &Connection,
    id: &str,
    start_request: Option<&[u8]>,
    state: &str,
    evidence: &str,
) -> bool {
    insert_dispatch(conn, id, "running", start_request);
    conn.execute(
        &format!("UPDATE remote_dispatches SET state = ?2{evidence} WHERE dispatch_id = ?1"),
        params![id, state],
    )
    .is_ok()
}

#[tokio::test]
async fn terminal_needs_evidence_refuses_each_unbacked_terminal_write() {
    let (_dir, conn) = fresh_db("peer-lane-evidence");
    let started: Option<&[u8]> = Some(b"start");
    for (n, state) in TERMINAL_STATES.into_iter().enumerate() {
        assert!(
            !terminal_write(&conn, &format!("bare-{n}"), started, state, ""),
            "{state} without evidence"
        );
        assert!(
            !terminal_write(
                &conn,
                &format!("confirmed-{n}"),
                started,
                state,
                ", operator_confirmed_at_ms = 1"
            ) || state == "dispatch_orphaned_on_offline_peer",
            "operator confirmation backs only the orphaned state, not {state}"
        );
        assert!(
            terminal_write(&conn, &format!("e1-{n}"), None, state, ""),
            "E1: {state} with no committed Start"
        );
        assert!(
            terminal_write(
                &conn,
                &format!("e2-{n}"),
                started,
                state,
                ", return_id = 'ret', return_attempt_id = 'att'"
            ),
            "E2: {state} with a claimed return"
        );
        assert!(
            terminal_write(
                &conn,
                &format!("e3-{n}"),
                started,
                state,
                ", peer_exit_proven_at_ms = 1"
            ),
            "E3: {state} with a peer exit proof"
        );
    }
    assert!(
        terminal_write(
            &conn,
            "e4",
            started,
            "dispatch_orphaned_on_offline_peer",
            ", operator_confirmed_at_ms = 1"
        ),
        "E4: orphaned with an operator confirmation"
    );
    let unchanged: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM remote_dispatches WHERE dispatch_id LIKE 'bare-%' AND state = 'running'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(unchanged, 5, "a refused write leaves the row as it was");
    insert_dispatch(&conn, "active", "running", started);
    assert!(
        conn.execute(
            "UPDATE remote_dispatches SET state = 'cancel_requested' WHERE dispatch_id = 'active'",
            []
        )
        .is_ok(),
        "active to active needs no evidence"
    );
    insert_dispatch(&conn, "done", "completed", started);
    assert!(
        conn.execute(
            "UPDATE remote_dispatches SET state = 'failed' WHERE dispatch_id = 'done'",
            []
        )
        .is_ok(),
        "a row already terminal is outside the trigger"
    );
}

#[tokio::test]
async fn return_identity_is_written_once() {
    let (_dir, conn) = fresh_db("peer-lane-return-identity");
    insert_dispatch(&conn, "d", "running", Some(b"start"));
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run(
        "UPDATE remote_dispatches SET return_id = 'r1', return_attempt_id = 'a1' WHERE dispatch_id = 'd'"
    ));
    assert!(
        run(
            "UPDATE remote_dispatches SET return_id = 'r1', return_attempt_id = 'a1' WHERE dispatch_id = 'd'"
        ),
        "rewriting the same identity is a replay"
    );
    assert!(!run(
        "UPDATE remote_dispatches SET return_id = 'r2' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET return_attempt_id = 'a2' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET return_attempt_id = NULL WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET return_id = NULL WHERE dispatch_id = 'd'"
    ));
}

#[tokio::test]
async fn dispatch_snapshot_is_written_once() {
    let (_dir, conn) = fresh_db("peer-lane-snapshot");
    insert_dispatch(&conn, "d", "staging", None);
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run(
        "UPDATE remote_dispatches SET base_sha = 'b1', dispatched_sha = 't1' WHERE dispatch_id = 'd'"
    ));
    assert!(run(
        "UPDATE remote_dispatches SET start_request = x'01' WHERE dispatch_id = 'd'"
    ));
    assert!(
        run(
            "UPDATE remote_dispatches SET base_sha = 'b1', dispatched_sha = 't1', start_request = x'01'
             WHERE dispatch_id = 'd'"
        ),
        "the same snapshot is not a change"
    );
    assert!(!run(
        "UPDATE remote_dispatches SET dispatched_sha = 't2' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET base_sha = 'b2' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET start_request = x'02' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET start_request = NULL WHERE dispatch_id = 'd'"
    ));
}

#[tokio::test]
async fn attempt_binding_is_written_once() {
    let (_dir, conn) = fresh_db("peer-lane-binding");
    conn.execute(
        "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state)
         VALUES ('d', 'a', 'peer_receive', 'receiving')",
        [],
    )
    .expect("attempt");
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run(
        "UPDATE quarantine_attempts SET origin_env_id = 'env-a', repo_id = 'repo', owner_epoch = 1,
           dispatch_fence = 1, ref_name = 'refs/akort/dispatch/d/in'"
    ));
    assert!(
        run(
            "UPDATE quarantine_attempts SET pack_names = 'p1', state = 'staged', staged_at_ms = 5,
               pin_ed25519 = zeroblob(32)"
        ),
        "packs are recorded once the attempt is staged"
    );
    for (column, value) in [
        ("origin_env_id", "'env-b'"),
        ("repo_id", "'other'"),
        ("owner_epoch", "2"),
        ("dispatch_fence", "2"),
        ("ref_name", "'refs/akort/dispatch/x/in'"),
        ("pack_names", "'p2'"),
        ("origin_env_id", "NULL"),
        ("pack_names", "NULL"),
        (
            "pin_ed25519",
            "x'0101010101010101010101010101010101010101010101010101010101010101'",
        ),
        ("pin_ed25519", "NULL"),
    ] {
        assert!(
            !run(&format!(
                "UPDATE quarantine_attempts SET {column} = {value}"
            )),
            "{column} := {value}"
        );
    }
    assert!(
        run("UPDATE quarantine_attempts SET pinned_at_ms = 9, gc_due_at_ms = 10"),
        "pin and GC columns stay writable"
    );
}

#[tokio::test]
async fn peer_outbox_payload_is_never_updated() {
    let (_dir, conn) = fresh_db("peer-lane-outbox");
    conn.execute(
        "INSERT INTO peer_outbox (dest_env_id, message_id, payload, owner_epoch, dispatch_fence, state,
           created_cursor)
         VALUES ('env-a', 'm', x'01', 1, 1, 'pending', 1)",
        [],
    )
    .expect("outbox row");
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run("UPDATE peer_outbox SET state = 'sent'"));
    assert!(!run("UPDATE peer_outbox SET payload = x'02'"));
    assert!(
        !run("UPDATE peer_outbox SET payload = x'01'"),
        "even an identical rewrite is refused"
    );
    assert!(!run("UPDATE peer_outbox SET owner_epoch = 2"));
    assert!(!run("UPDATE peer_outbox SET dispatch_fence = 2"));
}
