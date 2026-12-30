use rusqlite::Connection;

use super::support::{ENV, all_rows, db, fresh_db, has_object};
use super::wave4_case_rows::SHA_A;
use super::wave4_schema::assert_constraint_violation;
use crate::common::*;

#[tokio::test]
async fn pipelining_tables_enforce_their_checks_and_keep_rows() {
    let (dir, conn) = fresh_db("pipelining");
    for table in [
        "plan_edge_policies",
        "node_pipelining",
        "node_upstreams",
        "node_reconcile_baselines",
        "node_reconcile_moves",
    ] {
        assert!(has_object(&conn, "table", table), "{table} exists");
    }
    assert_eq!(
        all_rows(
            &conn,
            "SELECT m.tbl_name, i.name FROM sqlite_master m, pragma_index_info(m.name) i
             WHERE m.type = 'index' AND m.name = 'node_upstreams_prerequisite_idx'"
        ),
        vec![vec![
            "node_upstreams".to_owned().into(),
            "prerequisite_id".to_owned().into(),
        ]],
        "the prerequisite index exists"
    );
    conn.execute_batch(&format!(
        "INSERT INTO plan_edge_policies (edge_id, unlock_on) VALUES ('edge-1', 'code_ready');
         INSERT INTO node_pipelining (node_id, code_ready, code_ready_sha, code_ready_branch, final_sha)
         VALUES ('n-1', 1, '{SHA_A}', 'lane/n-1', NULL);"
    ))
    .expect("valid policy and mark");
    assert_pipelining_checks(&conn);
    let written = [
        "SELECT * FROM plan_edge_policies",
        "SELECT * FROM node_pipelining",
    ];
    let kept = written.map(|sql| all_rows(&conn, sql));
    assert!(kept.iter().all(|rows| rows.len() == 1));
    drop(conn);

    shutdown(open_plain(&dir, ENV, clock()));
    assert_eq!(
        written.map(|sql| all_rows(&db(&dir), sql)),
        kept,
        "reopening preserves the rows"
    );
}

/// Each case breaks one CHECK of an otherwise valid row; SQLite must name that CHECK.
fn assert_pipelining_checks(conn: &Connection) {
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    conn.execute_batch(&format!(
        "BEGIN;
         INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition)
         VALUES ('n-after', 'p', 'after_done');
         INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition, base_sha,
           consumed_contracts, final_sha, proven_upstream_sha, proven_tip, state, reconciled_sha, needs_json)
         VALUES
           ('n-none', 'p', 'speculative', '{SHA_A}', '[]', NULL, NULL, NULL, 'none', NULL, NULL),
           ('n-clean', 'p', 'speculative', '{SHA_A}', '[]', '{SHA_A}', '{SHA_A}', '{SHA_B}', 'clean', NULL, NULL),
           ('n-needs', 'p', 'speculative', '{SHA_A}', '[]', '{SHA_B}', NULL, NULL, 'needs_reconcile', NULL, '{{}}'),
           ('n-reconciled', 'p', 'speculative', '{SHA_A}', '[]', '{SHA_B}', NULL, NULL, 'reconciled', '{SHA_B}', NULL);
         INSERT INTO node_reconcile_baselines (node_id, baseline_sha, conflicts_json)
         VALUES ('n-1', '{SHA_A}', '[]');
         INSERT INTO node_reconcile_moves (node_id, repo_root, worktree_path, branch, old_tip, new_tip, plan_json)
         VALUES ('n-1', '/repo', '/repo/wt', 'lane/n-1', '{SHA_A}', '{SHA_B}', '{{}}');"
    ))
    .expect("valid rows");

    for (check, sql) in [
        (
            "edge_id != ''",
            "UPDATE plan_edge_policies SET edge_id = ''",
        ),
        (
            "unlock_on IN ('verified', 'code_ready')",
            "UPDATE plan_edge_policies SET unlock_on = 'merged'",
        ),
        ("node_id != ''", "UPDATE node_pipelining SET node_id = ''"),
        (
            "code_ready IN (0, 1)",
            "UPDATE node_pipelining SET code_ready = 2",
        ),
        (
            "length(code_ready_sha) IN (40, 64)",
            "UPDATE node_pipelining SET code_ready_sha = 'abc'",
        ),
        (
            "code_ready_branch != ''",
            "UPDATE node_pipelining SET code_ready_branch = ''",
        ),
        (
            "length(final_sha) IN (40, 64)",
            "UPDATE node_pipelining SET final_sha = 'abc'",
        ),
        (
            "dependent_id != ''",
            "UPDATE node_upstreams SET dependent_id = '' WHERE dependent_id = 'n-none'",
        ),
        (
            "prerequisite_id != ''",
            "UPDATE node_upstreams SET prerequisite_id = '' WHERE dependent_id = 'n-none'",
        ),
        (
            "disposition IN ('after_done', 'speculative')",
            "UPDATE node_upstreams SET disposition = 'later' WHERE dependent_id = 'n-after'",
        ),
        (
            "length(base_sha) IN (40, 64)",
            "UPDATE node_upstreams SET base_sha = 'abc' WHERE dependent_id = 'n-none'",
        ),
        (
            "length(final_sha) IN (40, 64)",
            "UPDATE node_upstreams SET final_sha = 'abc' WHERE dependent_id = 'n-none'",
        ),
        (
            "state IN ('none', 'clean', 'needs_reconcile', 'reconciled')",
            "UPDATE node_upstreams SET state = 'stale' WHERE dependent_id = 'n-none'",
        ),
        (
            "(base_sha IS NOT NULL)",
            &format!(
                "UPDATE node_upstreams SET base_sha = '{SHA_A}' WHERE dependent_id = 'n-after'"
            ),
        ),
        (
            "(base_sha IS NOT NULL)",
            "UPDATE node_upstreams SET base_sha = NULL WHERE dependent_id = 'n-none'",
        ),
        (
            "(consumed_contracts IS NOT NULL)",
            "UPDATE node_upstreams SET consumed_contracts = '[]' WHERE dependent_id = 'n-after'",
        ),
        (
            "(consumed_contracts IS NOT NULL)",
            "UPDATE node_upstreams SET consumed_contracts = NULL WHERE dependent_id = 'n-none'",
        ),
        (
            "(state IS NOT NULL)",
            "UPDATE node_upstreams SET state = 'none' WHERE dependent_id = 'n-after'",
        ),
        (
            "(state IS NOT NULL)",
            "UPDATE node_upstreams SET state = NULL WHERE dependent_id = 'n-none'",
        ),
        (
            "final_sha IS NULL AND proven_tip IS NULL AND bump_json IS NULL",
            &format!(
                "UPDATE node_upstreams SET final_sha = '{SHA_A}' WHERE dependent_id = 'n-after'"
            ),
        ),
        (
            "final_sha IS NULL AND proven_tip IS NULL AND bump_json IS NULL",
            &format!(
                "UPDATE node_upstreams SET proven_upstream_sha = '{SHA_A}', proven_tip = '{SHA_B}' WHERE dependent_id = 'n-after'"
            ),
        ),
        (
            "final_sha IS NULL AND proven_tip IS NULL AND bump_json IS NULL",
            "UPDATE node_upstreams SET bump_json = '{}' WHERE dependent_id = 'n-after'",
        ),
        (
            "(proven_upstream_sha IS NULL) = (proven_tip IS NULL)",
            "UPDATE node_upstreams SET proven_tip = NULL WHERE dependent_id = 'n-clean'",
        ),
        (
            "(proven_upstream_sha IS NULL) = (proven_tip IS NULL)",
            "UPDATE node_upstreams SET proven_upstream_sha = NULL WHERE dependent_id = 'n-clean'",
        ),
        (
            "(state IS 'reconciled') = (reconciled_sha IS NOT NULL)",
            "UPDATE node_upstreams SET reconciled_sha = NULL WHERE dependent_id = 'n-reconciled'",
        ),
        (
            "(state IS 'reconciled') = (reconciled_sha IS NOT NULL)",
            &format!(
                "UPDATE node_upstreams SET reconciled_sha = '{SHA_A}' WHERE dependent_id = 'n-none'"
            ),
        ),
        (
            "(state IS 'needs_reconcile') = (needs_json IS NOT NULL)",
            "UPDATE node_upstreams SET needs_json = NULL WHERE dependent_id = 'n-needs'",
        ),
        (
            "(state IS 'needs_reconcile') = (needs_json IS NOT NULL)",
            "UPDATE node_upstreams SET needs_json = '{}' WHERE dependent_id = 'n-none'",
        ),
        (
            "state IS NOT 'clean' OR final_sha IS base_sha",
            &format!(
                "UPDATE node_upstreams SET final_sha = '{SHA_B}' WHERE dependent_id = 'n-clean'"
            ),
        ),
        (
            "state IS NOT 'clean' OR final_sha IS base_sha",
            "UPDATE node_upstreams SET final_sha = NULL WHERE dependent_id = 'n-clean'",
        ),
        (
            "state IS NOT 'reconciled' OR final_sha IS NOT NULL",
            "UPDATE node_upstreams SET final_sha = NULL WHERE dependent_id = 'n-reconciled'",
        ),
        (
            "node_id != ''",
            "UPDATE node_reconcile_baselines SET node_id = ''",
        ),
        (
            "length(baseline_sha) IN (40, 64)",
            "UPDATE node_reconcile_baselines SET baseline_sha = 'abc'",
        ),
        (
            "node_id != ''",
            "UPDATE node_reconcile_moves SET node_id = ''",
        ),
        (
            "repo_root != ''",
            "UPDATE node_reconcile_moves SET repo_root = ''",
        ),
        (
            "worktree_path != ''",
            "UPDATE node_reconcile_moves SET worktree_path = ''",
        ),
        (
            "branch != ''",
            "UPDATE node_reconcile_moves SET branch = ''",
        ),
        (
            "length(old_tip) IN (40, 64)",
            "UPDATE node_reconcile_moves SET old_tip = 'abc'",
        ),
        (
            "length(new_tip) IN (40, 64)",
            "UPDATE node_reconcile_moves SET new_tip = 'abc'",
        ),
        (
            "old_tip != new_tip",
            "UPDATE node_reconcile_moves SET new_tip = old_tip",
        ),
    ] {
        assert_constraint_violation(conn, check, sql);
        let error = conn.execute_batch(sql).expect_err(check).to_string();
        assert!(
            error.contains(check),
            "{sql}: expected {check}, got {error}"
        );
    }
    conn.execute_batch("ROLLBACK").expect("drop the case rows");
}
