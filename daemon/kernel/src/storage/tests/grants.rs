use super::*;

pub(super) fn wave4_db() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open memory db");
    migrate_schema(&mut conn).expect("migrate");
    conn
}

pub(super) fn grant(id: &str, grantee: &str, thread: &str) -> ThreadReadGrant {
    ThreadReadGrant {
        grant_id: id.into(),
        grantor_principal: "owner".into(),
        grantee_kind: "agent".into(),
        grantee_id: grantee.into(),
        target_thread_id: thread.into(),
        target_mission_id: "mission-b".into(),
        created_at_ms: 1,
    }
}

#[test]
fn thread_read_grant_is_active_until_revoked_and_then_regrantable() {
    let conn = wave4_db();
    let first = grant("g1", "agent-a", "thread-b");
    insert_thread_read_grant(&conn, &first).expect("grant");
    assert_eq!(
        active_thread_read_grant(&conn, "agent", "agent-a", "thread-b").expect("lookup"),
        Some(first.clone())
    );
    assert_eq!(
        active_thread_read_grant(&conn, "agent", "agent-a", "thread-c").expect("lookup"),
        None,
        "a grant covers exactly its target thread"
    );
    assert!(
        insert_thread_read_grant(&conn, &grant("g2", "agent-a", "thread-b")).is_err(),
        "one active grant per grantee and thread"
    );
    assert!(revoke_thread_read_grant(&conn, "g1", "owner", 2).expect("revoke"));
    assert!(!revoke_thread_read_grant(&conn, "g1", "owner", 3).expect("re-revoke"));
    assert_eq!(
        active_thread_read_grant(&conn, "agent", "agent-a", "thread-b").expect("lookup"),
        None
    );
    insert_thread_read_grant(&conn, &grant("g2", "agent-a", "thread-b")).expect("regrant");
    assert!(
        conn.execute(
            "UPDATE thread_read_grants SET revoked_at_ms = NULL, revoked_by = NULL WHERE grant_id = 'g1'",
            []
        )
        .is_err(),
        "a revoked grant never comes back"
    );
}

pub(super) fn witness() -> LaneCompletionWitness {
    LaneCompletionWitness {
        plan_id: "plan-1".into(),
        node_id: "node-1".into(),
        attempt: 1,
        test_command: "cargo test -p akort-daemon".into(),
        test_ids: vec!["storage::tests::red".into()],
        red_at_sha: "a".repeat(40),
        red_exit_code: 101,
        red_output_digest: "d-red".into(),
        red_excerpt: "assertion failed".into(),
        green_at_sha: "b".repeat(40),
        green_exit_code: 0,
        green_output_digest: "d-green".into(),
        green_excerpt: "test result: ok".into(),
        head_sha: "c".repeat(40),
        diffstat: " 1 file changed, 2 insertions(+)".into(),
        tests_passed: 1,
        tests_failed: 0,
        recorded_at: 7,
    }
}

#[test]
fn lane_completion_witness_round_trips_and_is_written_once() {
    let conn = wave4_db();
    let w = witness();
    record_lane_completion_witness(&conn, &w).expect("record");
    assert_eq!(
        read_lane_completion_witness(&conn, "plan-1", "node-1", 1).expect("read"),
        Some(w.clone())
    );
    assert_eq!(
        read_lane_completion_witness(&conn, "plan-1", "node-1", 2).expect("read"),
        None
    );
    assert!(
        record_lane_completion_witness(&conn, &w).is_err(),
        "one witness per attempt"
    );
    assert!(
        conn.execute(
            "UPDATE lane_completion_witnesses SET green_exit_code = 0",
            []
        )
        .is_err(),
        "a witness is immutable"
    );
    let refused = |w: LaneCompletionWitness| record_lane_completion_witness(&conn, &w).is_err();
    assert!(
        refused(LaneCompletionWitness {
            attempt: 2,
            red_excerpt: "x".repeat(4097),
            ..witness()
        }),
        "red excerpt is bounded to 4096 bytes"
    );
    assert!(
        refused(LaneCompletionWitness {
            attempt: 2,
            green_excerpt: "é".repeat(2049),
            ..witness()
        }),
        "the excerpt bound counts bytes, not characters"
    );
    assert!(
        refused(LaneCompletionWitness {
            attempt: 2,
            red_exit_code: 0,
            ..witness()
        }),
        "a red run that passed is not red"
    );
    assert!(
        refused(LaneCompletionWitness {
            attempt: 2,
            green_exit_code: 1,
            ..witness()
        }),
        "a green run that failed is not green"
    );
    let edge = LaneCompletionWitness {
        attempt: 2,
        red_excerpt: "x".repeat(4096),
        ..witness()
    };
    record_lane_completion_witness(&conn, &edge).expect("4096 bytes fits");
}
