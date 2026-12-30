use std::collections::BTreeSet;

use rusqlite::types::Value;

use super::account_fences::local_account;
use super::account_rows::daemon_configured_db;
use super::grants::wave4_db;
use super::guardrail_rows::refused_any;
use super::wave4_rows::refused_with;
use super::*;

/// A protected table without a rowid, its rows, and every way a write could take the key of one of them.
struct Keyed {
    table: &'static str,
    columns: &'static str,
    rows: Vec<String>,
    /// New rows whose primary key or live unique key a stored row holds.
    taken: Vec<String>,
    /// `SET .. WHERE ..` that moves one stored row onto the key of another.
    moves: Vec<&'static str>,
}

fn keyed(
    table: &'static str,
    columns: &'static str,
    rows: &[&str],
    taken: &[&str],
    moves: &[&'static str],
) -> Keyed {
    let owned = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
    Keyed {
        table,
        columns,
        rows: owned(rows),
        taken: owned(taken),
        moves: moves.to_vec(),
    }
}

fn keyed_tables() -> Vec<Keyed> {
    let sha = "a".repeat(40);
    let witness = |node: &str, passed: u32| {
        format!(
            "'p', '{node}', 1, 'c', '[]', '{sha}', 1, 'd', '', '{sha}', 0, 'd', '', '{sha}', '', {passed}, 0, 1"
        )
    };
    vec![
        keyed(
            "thread_read_grants",
            "grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id, target_mission_id, created_at_ms",
            &[
                "'g1', 'o', 'agent', 'a1', 't', 'm', 1",
                "'g2', 'o', 'agent', 'a2', 't', 'm', 1",
            ],
            &[
                "'g1', 'o', 'agent', 'a9', 't9', 'm', 2",
                "'g9', 'o', 'agent', 'a1', 't', 'm', 2",
            ],
            &[
                "grant_id = 'g1' WHERE grant_id = 'g2'",
                "grantee_id = 'a1' WHERE grant_id = 'g2'",
            ],
        ),
        keyed(
            "account_sources",
            "account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms",
            &[
                "'acct1', 'claude', 'org-1', 'custom', 0, 1, 'none', 'https://q.test', 'vault:q', 1, 1",
                "'acct2', 'claude', 'org-1', 'custom', 0, 0, 'none', 'https://q.test', 'vault:q', 1, 1",
                "'acct3', 'claude', 'org-3', 'custom', 0, 1, 'none', 'https://q.test', 'vault:q', 1, 1",
            ],
            &[
                "'acct1', 'claude', 'org-9', 'custom', 0, 0, 'none', 'https://r.test', 'vault:r', 2, 2",
                "'acct9', 'claude', 'org-1', 'custom', 0, 1, 'none', 'https://r.test', 'vault:r', 2, 2",
            ],
            &[
                "account_id = 'acct1' WHERE account_id = 'acct2'",
                "enabled = 1 WHERE account_id = 'acct2'",
                "provider_account_id = 'org-1', generation = 2 WHERE account_id = 'acct3'",
            ],
        ),
        keyed(
            "model_approval_policies",
            "role, model, require_owner_approval, policy_revision, updated_at_ms",
            &["'r1', 'm', 1, 1, 1", "'r2', 'm', 1, 1, 1"],
            &["'r1', 'm', 0, 9, 9"],
            &["role = 'r1', policy_revision = 2 WHERE role = 'r2'"],
        ),
        keyed(
            "model_approval_bindings",
            "approval_id, role, route_spec, selected_model, reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms, requester_mission_id, requester_agent_id",
            &[
                "'ap1', 'r1', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'm1', 'a1'",
                "'ap2', 'r2', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'm1', 'a1'",
                "'ap3', 'r1', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'm2', 'a2'",
            ],
            &[
                "'ap1', 'r9', 's', 'm', 'high', 'acct', 1, 1, 'pending', 2, 'm1', 'a1'",
                "'ap9', 'r1', 's', 'm', 'high', 'acct', 1, 1, 'pending', 2, 'm1', 'a1'",
            ],
            &[
                "approval_id = 'ap1' WHERE approval_id = 'ap2'",
                "role = 'r1' WHERE approval_id = 'ap2'",
                "requester_mission_id = 'm1', requester_agent_id = 'a1' WHERE approval_id = 'ap3'",
            ],
        ),
        keyed(
            "update_activations",
            "update_id, listed_at_ms",
            &["'u1', 1", "'u2', 1"],
            &["'u1', 2"],
            &["update_id = 'u1' WHERE update_id = 'u2'"],
        ),
        keyed(
            "rotation_attempts",
            "attempt_id, agent_id, provider, reason, outcome, started_at_ms",
            &[
                "'r1', 'a', 'claude', 'x', 'pending', 1",
                "'r2', 'a', 'claude', 'x', 'pending', 1",
            ],
            &["'r1', 'b', 'codex', 'y', 'pending', 2"],
            &["attempt_id = 'r1' WHERE attempt_id = 'r2'"],
        ),
        keyed(
            "design_approvals",
            "plan_id, node_id, revision, artifact_kind, artifact_ref, content_digest, gate_state, created_at_ms",
            &[
                "'p', 'n1', 1, 'external_fig', 'figma://f', 'd', 'pending', 1",
                "'p', 'n1', 2, 'external_fig', 'figma://f', 'd', 'pending', 1",
                "'p', 'n2', 1, 'external_fig', 'figma://f', 'd', 'pending', 1",
            ],
            &["'p', 'n1', 1, 'external_fig', 'figma://g', 'e', 'pending', 2"],
            &[
                "revision = 1 WHERE revision = 2",
                "node_id = 'n1' WHERE node_id = 'n2'",
            ],
        ),
        keyed(
            "browser_tab_policies",
            "binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms",
            &[
                "'b1', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1",
                "'b2', 'a', 'm', 'p', '2', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1",
            ],
            &[
                "'b1', 'a', 'm', 'p', '9', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 2",
                "'b9', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 2",
            ],
            &[
                "binding_id = 'b1' WHERE binding_id = 'b2'",
                "tab_id = '1' WHERE binding_id = 'b2'",
            ],
        ),
        keyed(
            "lane_completion_witnesses",
            "plan_id, node_id, attempt, test_command, test_ids, red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code, green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at",
            &[&witness("n1", 1), &witness("n2", 1)],
            &[&witness("n1", 9)],
            &["node_id = 'n1' WHERE node_id = 'n2'"],
        ),
    ]
}

/// The protected tables that keep a rowid, each with an insert whose `{k}` makes the row's keys unique.
const ROWID_TABLES: [(&str, &str, &str); 2] = [
    (
        "update_resume_list",
        "update_id, agent_id, listed_at_ms",
        "'u1', 'a{k}', 1",
    ),
    (
        "import_sessions",
        "import_id, actor, source_kind, source_path, state, created_at_ms, updated_at_ms",
        "'i{k}', 'o', 'repo', '/r', 'previewed', 1, 1",
    ),
];

fn names(conn: &Connection, sql: &str) -> Vec<String> {
    conn.prepare(sql)
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("names")
}

fn stored(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn
        .prepare(&format!("SELECT * FROM {table} ORDER BY 1, 2, 3"))
        .expect("prepare");
    let width = stmt.column_count();
    stmt.query_map([], |row| (0..width).map(|at| row.get(at)).collect())
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

#[test]
fn every_never_replaced_table_has_no_rowid_or_guards_it() {
    let conn = wave4_db();
    let guarded = names(
        &conn,
        "SELECT tbl_name FROM sqlite_master WHERE type = 'trigger' AND name = tbl_name || '_never_replaced'",
    );
    let without_rowid: Vec<&str> = keyed_tables().iter().map(|keyed| keyed.table).collect();
    let with_rowid = ROWID_TABLES.map(|(table, ..)| table);
    let covered: BTreeSet<&str> = (without_rowid.iter().copied())
        .chain(with_rowid)
        .chain(["model_approval_grants"])
        .collect();
    let guarded: BTreeSet<&str> = guarded.iter().map(String::as_str).collect();
    assert_eq!(guarded, covered);
    for table in &without_rowid {
        for alias in ["rowid", "_rowid_", "oid"] {
            let read = conn.prepare(&format!("SELECT {alias} FROM {table}"));
            assert!(read.is_err(), "{table} has a {alias}");
        }
    }
    let triggers = names(
        &conn,
        "SELECT DISTINCT tbl_name FROM sqlite_master WHERE type = 'trigger' AND name GLOB '*_rowid_*' ORDER BY 1",
    );
    assert_eq!(triggers, ["import_sessions", "update_resume_list"]);
}

#[test]
fn no_write_replaces_a_row_of_a_table_without_a_rowid() {
    let (dir, conn) = daemon_configured_db("replace-keyed");
    for Keyed {
        table,
        columns,
        rows,
        taken,
        moves,
    } in keyed_tables()
    {
        for values in &rows {
            conn.execute_batch(&format!(
                "INSERT INTO {table} ({columns}) VALUES ({values})"
            ))
            .unwrap_or_else(|e| panic!("{table}: {values}: {e}"));
        }
        let before = stored(&conn, table);
        assert_eq!(before.len(), rows.len());
        for values in &taken {
            for verb in ["INSERT", "INSERT OR REPLACE", "REPLACE"] {
                refused_with(
                    &conn,
                    &format!("{verb} INTO {table} ({columns}) VALUES ({values})"),
                    &format!("{table} rows are never replaced"),
                );
            }
        }
        for change in &moves {
            for verb in ["UPDATE", "UPDATE OR REPLACE"] {
                refused_any(&conn, &format!("{verb} {table} SET {change}"));
            }
        }
        assert_eq!(stored(&conn, table), before, "{table}");

        // Without its triggers each of these writes meets a real key conflict, so none was refused for another reason alone.
        let triggers = format!(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = '{table}'"
        );
        for trigger in names(&conn, &triggers) {
            conn.execute_batch(&format!("DROP TRIGGER {trigger}"))
                .expect("drop");
        }
        let inserts = (taken.iter())
            .map(|values| format!("INSERT INTO {table} ({columns}) VALUES ({values})"));
        let updates = moves
            .iter()
            .map(|change| format!("UPDATE {table} SET {change}"));
        for sql in inserts.chain(updates) {
            let error = conn.execute(&sql, []).expect_err(&sql);
            let code = error
                .sqlite_error()
                .map(|error| i32::from(error.extended_code));
            assert!(
                matches!(
                    code,
                    Some(
                        rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                            | rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                    )
                ),
                "{sql}: {error}"
            );
        }
    }
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_kept_rowid_is_never_replaced_or_rewritten() {
    let conn = wave4_db();
    conn.execute_batch("INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u1', 1)")
        .expect("activation");
    for (table, columns, values) in ROWID_TABLES {
        let insert = |k: &str| {
            conn.execute_batch(&format!(
                "INSERT INTO {table} ({columns}) VALUES ({})",
                values.replace("{k}", k)
            ))
            .unwrap_or_else(|e| panic!("{table}: omitted rowid {k}: {e}"));
        };
        let at = |verb: &str, rowid: i64, k: &str| {
            format!(
                "{verb} INTO {table} (rowid, {columns}) VALUES ({rowid}, {})",
                values.replace("{k}", k)
            )
        };
        insert("1");
        for verb in ["INSERT", "INSERT OR REPLACE"] {
            for (rowid, message) in [
                (1, "rows are never replaced"),
                (-1, "rowid -1 is reserved"),
                (-2, "rowids below -1 are reserved"),
            ] {
                refused_with(&conn, &at(verb, rowid, "x"), &format!("{table} {message}"));
            }
        }
        conn.execute_batch(&at("INSERT", 0, "0"))
            .unwrap_or_else(|e| panic!("{table}: a fresh rowid 0 inserts: {e}"));
        refused_with(
            &conn,
            &at("INSERT OR REPLACE", 0, "x"),
            &format!("{table} rows are never replaced"),
        );
        for change in ["rowid = 7", "rowid = 1 WHERE rowid = 0"] {
            refused_with(
                &conn,
                &format!("UPDATE OR REPLACE {table} SET {change}"),
                &format!("{table} rowid is immutable"),
            );
        }
        insert("2");
        let rowids: Vec<i64> = conn
            .prepare(&format!("SELECT rowid FROM {table} ORDER BY rowid"))
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rowids");
        assert_eq!(rowids, [0, 1, 2], "{table}");
    }
}

#[test]
fn epochs_and_revisions_are_integers() {
    let conn = wave4_db();
    local_account(&conn, "l1");
    conn.execute_batch(
        "UPDATE account_sources SET home_dev = 10, home_ino = 20, home_chain_pins = '[[1,2],[10,20]]'
         WHERE account_id = 'l1'",
    )
    .expect("initial pin");
    for generation in ["1.5", "'2x'", "X'02'"] {
        refused_with(
            &conn,
            &format!(
                "UPDATE account_sources SET generation = {generation}, home_ino = 99,
                   home_chain_pins = '[[1,2],[10,99]]' WHERE account_id = 'l1'"
            ),
            "account_sources generation must be an integer",
        );
        refused_with(
            &conn,
            &format!(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
                 VALUES ('frac', 'codex', 'frac', 'local', 0, 'local_harness', '/s/f', {generation}, 1, 1)"
            ),
            "account_sources generation must be an integer",
        );
    }
    conn.execute_batch(
        "INSERT INTO model_approval_policies (role, model, require_owner_approval, policy_revision, updated_at_ms)
           VALUES ('r', 'm', 1, 1, 1);",
    )
    .expect("policy");
    refused_with(
        &conn,
        "INSERT INTO model_approval_policies (role, model, require_owner_approval, policy_revision, updated_at_ms)
           VALUES ('r2', 'm', 1, 1.5, 1)",
        "model_approval_policies policy_revision must be an integer",
    );
    refused_with(
        &conn,
        "UPDATE model_approval_policies SET policy_revision = 1.5, require_owner_approval = 0
         WHERE role = 'r'",
        "model_approval_policies policy_revision must be an integer",
    );
    for (generation, revision) in [("1.5", "1"), ("1", "1.5"), ("'1x'", "1")] {
        refused_with(
            &conn,
            &format!(
                "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
                   reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms,
                   requester_mission_id, requester_agent_id)
                 VALUES ('ap', 'r', 's', 'm', 'high', 'l1', {generation}, {revision}, 'pending', 1, 'm1', 'a1')"
            ),
            "model_approval_bindings epochs are integers",
        );
        refused_any(
            &conn,
            &format!(
                "INSERT INTO model_approval_grants (grant_id, scope, role, route_spec, selected_model,
                   reasoning_effort, account_id, account_generation, policy_revision, granted_by,
                   granted_at_ms)
                 VALUES ('g', 'role', 'r', 's', 'm', 'high', 'l1', {generation}, {revision}, 'owner', 1)"
            ),
        );
    }
    conn.execute_batch(
        "INSERT INTO model_approval_grants (grant_id, scope, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, granted_by, granted_at_ms)
         VALUES ('g', 'role', 'r', 's', 'm', 'high', 'l1', 1, 1, 'owner', 1);",
    )
    .expect("an integer grant");
}
