use akort_daemon::clock::digest_hex;
use akort_daemon::storage::migrate_through;
use rusqlite::Connection;

use crate::common::*;
use crate::peer_lane_support::{db, has_object};
use crate::released::{CHECKSUMS, all_rows};
use crate::support::{ENV, MIGRATION_SQLS};
use crate::wave4_case_rows::SHA_A;
use crate::wave4_schema::assert_constraint_violation;

#[tokio::test]
async fn upgrade_0018_to_0019_adds_pipelining_tables() {
    const TABLES: [&str; 5] = [
        "plan_edge_policies",
        "node_pipelining",
        "node_upstreams",
        "node_reconcile_baselines",
        "node_reconcile_moves",
    ];
    const EXISTING: [&str; 3] = [
        "SELECT * FROM commit_dag_outcomes",
        "SELECT * FROM project_settings",
        "SELECT * FROM project_tracked_folders",
    ];
    let dir = TestDir::new("migration-0019-pipelining");
    let (before, checksums) = {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 18).expect("migrate through 18");
        for table in TABLES {
            assert!(!has_object(&conn, "table", table), "{table} is new in 0019");
        }
        conn.execute_batch(
            "INSERT INTO commit_dag_outcomes (actor, environment_id, client_request_id, device_id, outcome_json)
             VALUES ('agent-1', 'env-1', 'req-0018', 'dev-1', '{\"nodes\":[]}');
             INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, archived, updated_at)
             VALUES ('proj-0018', 'lucide', 'rocket', 'indigo', 0, '2026-01-01T00:00:00Z');
             INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name)
             VALUES ('proj-0018', 0, '/repos/frontend', 'frontend');",
        )
        .expect("0018-era rows");
        let before = EXISTING.map(|sql| all_rows(&conn, sql));
        assert!(before.iter().all(|rows| rows.len() == 1));
        (before, all_rows(&conn, CHECKSUMS))
    };

    let shipped_0019 = digest_hex(&[MIGRATION_SQLS[18].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied once");
        assert_eq!(
            &after[..18],
            checksums.as_slice(),
            "{pass}: 1..=18 keep their checksums"
        );
        assert_eq!(
            after[18],
            vec![19.into(), shipped_0019.clone().into()],
            "{pass}: 0019 records the shipped sql"
        );
        for table in TABLES {
            assert!(has_object(&conn, "table", table), "{pass}: {table} exists");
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
            "{pass}: the prerequisite index exists"
        );
        assert_eq!(
            EXISTING.map(|sql| all_rows(&conn, sql)),
            before,
            "{pass}: 0018-era rows survive"
        );
    }

    let conn = db(&dir);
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
        "reopening preserves 0019 rows"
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
    .expect("valid 0019 rows");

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
