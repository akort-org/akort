use rusqlite::Connection;

use super::*;

fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

#[test]
fn load_fails_closed_on_an_undecodable_row() {
    let sha = sha('1');
    let speculative = format!(
        "INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition, base_sha,
            consumed_contracts, state, bump_json, needs_json) VALUES ('n', 'p', 'speculative', '{sha}'"
    );
    for (table, insert) in [
        (
            "plan_edge_policies",
            "INSERT INTO plan_edge_policies VALUES ('bad', 'someday')".to_owned(),
        ),
        (
            "node_upstreams",
            "INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition)
             VALUES ('n', 'p', 'maybe')"
                .to_owned(),
        ),
        (
            "node_upstreams",
            format!(
                "INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition, base_sha)
                 VALUES ('n', 'p', 'after_done', '{sha}')"
            ),
        ),
        (
            "node_upstreams",
            format!("{speculative}, '{{', 'none', NULL, NULL)"),
        ),
        (
            "node_upstreams",
            format!("{speculative}, '{{}}', 'done', NULL, NULL)"),
        ),
        (
            "node_upstreams",
            format!("{speculative}, '{{}}', 'none', '[]', NULL)"),
        ),
        (
            "node_upstreams",
            format!("{speculative}, '{{}}', 'needs_reconcile', NULL, '{{\"reason\":\"x\"}}')"),
        ),
        (
            "node_reconcile_baselines",
            format!("INSERT INTO node_reconcile_baselines VALUES ('n', '{sha}', '{{}}')"),
        ),
        (
            "node_reconcile_moves",
            format!(
                "INSERT INTO node_reconcile_moves
                 VALUES ('n', '/r', '/w', 'b', '{sha}', '{}', '{{}}')",
                "2".repeat(40)
            ),
        ),
    ] {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch(include_str!(
            "../../../../kernel/migrations/0019_speculative_pipelining.sql"
        ))
        .expect("schema");
        assert_eq!(load(&conn).expect("empty"), PipeliningState::default());
        conn.execute_batch("PRAGMA ignore_check_constraints = ON")
            .expect("allow corruption");
        conn.execute_batch(&insert).expect("corrupt row");
        let error = load(&conn).expect_err(&insert).to_string();
        assert!(
            error.starts_with(&format!("undecodable {table} row")),
            "{insert}: {error}"
        );
    }
}
