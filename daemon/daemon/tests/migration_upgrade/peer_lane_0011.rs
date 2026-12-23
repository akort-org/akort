use akort_daemon::{AkortDaemon, DaemonConfig, DaemonError};
use rusqlite::{Connection, params};

use crate::common::*;
use crate::peer_lane_support::{
    PEER_DISPATCH, ROLLBACK_0011, TERMINAL_STATES, assert_peer_lane_fence, assert_peer_lane_schema,
    fresh_db, reopen_and_migrate,
};
use crate::support::ENV;

#[tokio::test]
async fn peer_lane_0011_on_a_fresh_db() {
    let dir = TestDir::new("migration-0011-fresh");
    shutdown(open_plain(&dir, ENV, clock()));
    let conn = Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
    conn.execute(PEER_DISPATCH, []).expect("dispatch row");
    assert_peer_lane_fence(&conn);
}

#[tokio::test]
async fn peer_lane_0011_upgrade_from_0010() {
    let dir = TestDir::new("migration-0011-upgrade");
    shutdown(open_plain(&dir, ENV, clock()));
    {
        // Roll the database back to its 0010 shape, with a pre-0011 peer dispatch row.
        let conn =
            Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
        conn.execute_batch(ROLLBACK_0011).expect("0010 shape");
        conn.execute(PEER_DISPATCH, [])
            .expect("pre-0011 dispatch row");
    }
    let conn = reopen_and_migrate(&dir);
    assert_peer_lane_fence(&conn);
    assert_peer_lane_schema(&conn);
}

#[tokio::test]
async fn peer_lane_0011_adds_every_column_index_trigger_and_table() {
    let (_dir, conn) = fresh_db("migration-0011-schema");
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
    let (_dir, conn) = fresh_db("migration-0011-evidence");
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
    let (_dir, conn) = fresh_db("migration-0011-return-identity");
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
    let (_dir, conn) = fresh_db("migration-0011-snapshot");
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
    let (_dir, conn) = fresh_db("migration-0011-binding");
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
    let (_dir, conn) = fresh_db("migration-0011-outbox");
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

#[tokio::test]
async fn mesh_roots_seen_keys_each_root_once_per_kind() {
    let (_dir, conn) = fresh_db("migration-0011-roots");
    let insert = |kind: &str, path: &str| {
        conn.execute(
            "INSERT INTO mesh_roots_seen (kind, path, boot_id, first_seen_ms, last_seen_ms)
             VALUES (?1, ?2, 'boot', 1, 1)",
            params![kind, path],
        )
        .is_ok()
    };
    assert!(insert("work_root", "/w"));
    assert!(insert("cgroup_runs", "/w"), "kinds are keyed separately");
    assert!(!insert("work_root", "/w"));
    assert!(!insert("state_root", "/s"), "unknown kind");
}

/// A 0010 database with every mesh table populated by terminal rows and one row of each active kind.
fn seed_0010_mesh_rows(conn: &Connection) {
    for (n, state) in TERMINAL_STATES.into_iter().enumerate() {
        conn.execute(
            "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
               owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state,
               updated_cursor)
             VALUES (?1, 'mission', ?1, 'agent', 'env-peer', 1, 1, 'b', 't', 10, ?2, 1)",
            params![format!("t{n}"), state],
        )
        .expect("terminal dispatch");
    }
    conn.execute_batch(
        "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha)
         VALUES ('t0', 'a0', 'peer_receive', 'staged', 'tip'),
                ('t1', 'a1', 'origin_return', 'staged', 'tip');",
    )
    .expect("attempts");
}

const ACTIVE_0010_DISPATCH: &str =
    "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
       owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state, updated_cursor)
     VALUES (?1, 'mission', ?1, 'agent', 'env-peer', 1, 1, 'b', 't', 10, ?2, 1)";

fn dispatch_start(conn: &Connection, id: &str) -> (Option<Vec<u8>>, Option<i64>) {
    conn.query_row(
        "SELECT start_request, start_acked_at_ms FROM remote_dispatches WHERE dispatch_id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .expect("dispatch")
}

#[tokio::test]
async fn a_quiescent_0010_db_upgrades_cleanly() {
    let (dir, conn) = fresh_db("migration-0011-quiescent");
    conn.execute_batch(ROLLBACK_0011).expect("0010 shape");
    seed_0010_mesh_rows(&conn);
    drop(conn);
    let conn = reopen_and_migrate(&dir);
    assert_peer_lane_schema(&conn);
    for n in 0..TERMINAL_STATES.len() {
        assert_eq!(
            dispatch_start(&conn, &format!("t{n}")),
            (Some(Vec::new()), Some(0)),
            "terminal legacy rows carry an empty Start"
        );
    }
    assert!(
        conn.execute(
            "UPDATE remote_dispatches SET state = 'failed', wip_removed_at_ms = 1 WHERE dispatch_id = 't0'",
            []
        )
        .is_ok(),
        "terminal legacy rows never meet the evidence trigger"
    );
}

#[tokio::test]
async fn terminal_backfill_leaves_active_rows_untouched() {
    let (dir, conn) = fresh_db("migration-0011-backfill-active");
    conn.execute_batch(ROLLBACK_0011).expect("0010 shape");
    seed_0010_mesh_rows(&conn);
    let active = [
        "staging",
        "dispatched",
        "running",
        "completing",
        "cancel_requested",
        "pending_credential_expiry",
    ];
    for state in active {
        conn.execute(ACTIVE_0010_DISPATCH, params![format!("a-{state}"), state])
            .expect("active dispatch");
    }
    drop(conn);
    let conn = reopen_and_migrate(&dir);
    for state in active {
        assert_eq!(
            dispatch_start(&conn, &format!("a-{state}")),
            (None, None),
            "{state} keeps no Start"
        );
    }
    for n in 0..TERMINAL_STATES.len() {
        assert_eq!(
            dispatch_start(&conn, &format!("t{n}")),
            (Some(Vec::new()), Some(0))
        );
    }
}

#[tokio::test]
async fn a_0010_upgrade_leaves_every_staged_attempt_unpinned() {
    let (dir, conn) = fresh_db("migration-0011-backfill-pins");
    conn.execute_batch(ROLLBACK_0011).expect("0010 shape");
    seed_0010_mesh_rows(&conn);
    conn.execute(PEER_DISPATCH, []).expect("legacy lane");
    conn.execute(
        "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha)
         VALUES ('d1', 'a-d1', 'peer_receive', 'staged', 'tip')",
        [],
    )
    .expect("attempt of a legacy lane");
    drop(conn);
    let conn = reopen_and_migrate(&dir);
    let rows: Vec<(String, String, bool)> = conn
        .prepare(
            "SELECT attempt_id, direction,
                    pinned_at_ms IS NULL AND origin_env_id IS NULL AND gc_due_at_ms IS NULL
             FROM quarantine_attempts ORDER BY attempt_id",
        )
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    let unpinned =
        |attempt: &str, direction: &str| (attempt.to_owned(), direction.to_owned(), true);
    assert_eq!(
        rows,
        vec![
            unpinned("a-d1", "peer_receive"),
            unpinned("a0", "peer_receive"),
            unpinned("a1", "origin_return"),
        ],
        "no legacy attempt is pinned, bound or scheduled for GC"
    );
}

#[tokio::test]
async fn a_db_stamped_with_a_draft_0011_is_refused_by_checksum() {
    // FNV-64 of the draft 0011 (lane fence columns only) that earlier dev builds recorded.
    const DRAFT_0011_CHECKSUM: &str = "b74cfe87eaf61feb";
    let (dir, conn) = fresh_db("migration-0011-draft");
    conn.execute(
        "UPDATE schema_migrations SET checksum = ?1 WHERE version = 11",
        params![DRAFT_0011_CHECKSUM],
    )
    .expect("stamp the draft checksum");
    drop(conn);
    let opened = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ENV, ENV)
            .with_clock(clock()),
    );
    match opened {
        Err(DaemonError::MigrationChecksum {
            version, recorded, ..
        }) => assert_eq!((version, recorded.as_str()), (11, DRAFT_0011_CHECKSUM)),
        Err(other) => panic!("expected a checksum refusal, got {other}"),
        Ok(daemon) => {
            shutdown(daemon);
            panic!("a draft-0011 database opened");
        }
    }
}
