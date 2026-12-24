use super::account_fences::local_account;
use super::grants::wave4_db;
use super::guardrail_rows::refused_any;
use super::wave4_rows::refused_with;
use super::*;

/// Each sentinel-guarded table with an insert whose `{k}` makes the row's keys unique.
fn sentinel_guarded_rows() -> Vec<(&'static str, &'static str, String)> {
    let sha = "a".repeat(40);
    vec![
        ("thread_read_grants", "grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id, target_mission_id, created_at_ms", "'g{k}', 'o', 'agent', 'a{k}', 't', 'm', 1".into()),
        ("account_sources", "account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms", "'acct{k}', 'claude', 'org-{k}', 'custom', 0, 0, 'none', 'https://q.test', 'vault:q', 1, 1".into()),
        ("model_approval_policies", "role, model, require_owner_approval, min_remaining_quota_pct, policy_revision, updated_at_ms", "'r{k}', 'm', 1, 20, 1, 1".into()),
        ("model_approval_bindings", "approval_id, role, route_spec, selected_model, reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms", "'ap{k}', 'r{k}', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1".into()),
        ("update_activations", "update_id, listed_at_ms", "'u{k}', 1".into()),
        ("update_resume_list", "update_id, agent_id, listed_at_ms", "'uold', 'a{k}', 1".into()),
        ("rotation_attempts", "attempt_id, agent_id, provider, reason, outcome, started_at_ms", "'r{k}', 'a', 'claude', 'x', 'pending', 1".into()),
        ("import_sessions", "import_id, actor, source_kind, source_path, state, created_at_ms, updated_at_ms", "'i{k}', 'o', 'repo', '/r', 'previewed', 1, 1".into()),
        ("design_approvals", "plan_id, node_id, revision, artifact_kind, artifact_ref, content_digest, gate_state, created_at_ms", "'p', 'n{k}', 1, 'external_fig', 'figma://f', 'd', 'pending', 1".into()),
        ("browser_tab_policies", "binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms", "'b{k}', 'a', 'm', 'p', '{k}', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1".into()),
        ("lane_completion_witnesses", "plan_id, node_id, attempt, test_command, test_ids, red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code, green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at", format!("'p', 'n{{k}}', 1, 'c', '[]', '{sha}', 1, 'd', '', '{sha}', 0, 'd', '', '{sha}', '', 1, 0, 1")),
    ]
}

#[test]
fn a_legacy_rowid_below_the_sentinel_never_blocks_omitted_rowid_inserts() {
    let tables = sentinel_guarded_rows();
    let guarded: i64 = {
        let mut conn = Connection::open_in_memory().expect("open");
        migrate(&mut conn).expect("migrate");
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE '%\\_rowid\\_not\\_sentinel' ESCAPE '\\'",
            [],
            |row| row.get(0),
        )
        .expect("sentinel triggers")
    };
    assert_eq!(
        guarded,
        tables.len() as i64,
        "every sentinel-guarded table is covered"
    );
    for predecessor in [12, 13] {
        let mut conn = Connection::open_in_memory().expect("open");
        migrate_through(&mut conn, predecessor).expect("predecessor");
        for (table, columns, values) in &tables {
            conn.execute_batch(&format!(
                "INSERT INTO {table} (rowid, {columns}) VALUES (-3, {}), (-2, {})",
                values.replace("{k}", "old"),
                values.replace("{k}", "top")
            ))
            .unwrap_or_else(|e| panic!("{predecessor}/{table}: legacy rows: {e}"));
            if predecessor == 13 {
                refused_with(
                    &conn,
                    &format!(
                        "INSERT INTO {table} ({columns}) VALUES ({})",
                        values.replace("{k}", "pre")
                    ),
                    &format!("{table} rowid -1 is reserved"),
                );
            }
        }
        migrate(&mut conn).expect("0014");
        for (table, columns, values) in &tables {
            let rowids: Vec<i64> = conn
                .prepare(&format!("SELECT rowid FROM {table} ORDER BY rowid"))
                .expect("prepare")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rowids");
            assert_eq!(
                rowids,
                vec![-3, 0],
                "{predecessor}/{table}: only the top row lifts"
            );
            for k in ["n1", "n2"] {
                conn.execute_batch(&format!(
                    "INSERT INTO {table} ({columns}) VALUES ({})",
                    values.replace("{k}", k)
                ))
                .unwrap_or_else(|e| panic!("{predecessor}/{table}: omitted-rowid insert {k}: {e}"));
            }
            refused_with(
                &conn,
                &format!(
                    "INSERT OR REPLACE INTO {table} (rowid, {columns}) VALUES (-1, {})",
                    values.replace("{k}", "s1")
                ),
                &format!("{table} rowid -1 is reserved"),
            );
            refused_with(
                &conn,
                &format!(
                    "INSERT OR REPLACE INTO {table} (rowid, {columns}) VALUES (-2, {})",
                    values.replace("{k}", "s2")
                ),
                &format!("{table} rowids below -1 are reserved"),
            );
            refused_with(
                &conn,
                &format!("UPDATE OR REPLACE {table} SET rowid = 7 WHERE rowid = 0"),
                &format!("{table} rowid is immutable"),
            );
            let rowids: Vec<i64> = conn
                .prepare(&format!("SELECT rowid FROM {table} ORDER BY rowid"))
                .expect("prepare")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rowids");
            assert_eq!(rowids, vec![-3, 0, 1, 2], "{predecessor}/{table}");
        }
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
                   reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
                 VALUES ('ap', 'r', 's', 'm', 'high', 'l1', {generation}, {revision}, 'pending', 1)"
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

#[test]
fn legacy_leading_zero_ports_normalize_with_a_generation_bump() {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_through(&mut conn, 12).expect("0012");
    conn.execute_batch(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES ('cp', 'claude', 'cp', 'cliproxy', 0, 0, 'cliproxy', 'https://proxy.test:0443/v1', 'keychain:p', 1, 1),
                ('v6', 'claude', 'v6', 'custom', 0, 0, 'none', 'https://[::1]:08443', 'vault:g', 1, 1),
                ('v6p', 'claude', 'v6p', 'custom', 0, 0, 'none', 'http://[::1]:00080/a/b', 'vault:g', 1, 1),
                ('bare', 'claude', 'bare', 'custom', 0, 0, 'none', 'http://bare.test:080', 'vault:g', 1, 1),
                ('ok', 'claude', 'ok', 'custom', 0, 0, 'none', 'https://ok.test:443/v1', 'vault:g', 1, 1),
                ('zero', 'claude', 'zero', 'custom', 0, 0, 'none', 'https://zero.test:0000/v1', 'vault:g', 1, 1),
                ('big', 'claude', 'big', 'custom', 0, 0, 'none', 'https://big.test:065536', 'vault:g', 1, 1),
                ('dot', 'claude', 'dot', 'custom', 0, 0, 'none', 'https://proxy.test.:0443/v1', 'vault:g', 1, 1);",
    )
    .expect("legacy accounts");
    migrate(&mut conn).expect("0013");
    let row = |id: &str| -> (String, i64) {
        conn.query_row(
            "SELECT base_url, generation FROM account_sources WHERE account_id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("row")
    };
    assert_eq!(row("cp"), ("https://proxy.test:443/v1".into(), 2));
    assert_eq!(row("v6"), ("https://[::1]:8443".into(), 2));
    assert_eq!(row("v6p"), ("http://[::1]:80/a/b".into(), 2));
    assert_eq!(row("bare"), ("http://bare.test:80".into(), 2));
    assert_eq!(row("ok"), ("https://ok.test:443/v1".into(), 1));
    assert_eq!(row("zero"), ("https://zero.test:0000/v1".into(), 1));
    assert_eq!(row("big"), ("https://big.test:065536".into(), 1));
    assert_eq!(row("dot"), ("https://proxy.test.:443/v1".into(), 2));
    conn.execute_batch(
        "UPDATE account_sources SET base_url = base_url, generation = 3 WHERE account_id = 'dot'",
    )
    .expect("the normalized absolute host revalidates");
    let (base_url, generation) = row("cp");
    akort_proto::validate_account_source(&v1::AccountSource {
        kind: Some(v1::AccountSourceKind::Cliproxy as i32),
        harness_key: "claude".into(),
        upstream_identity: "cp".into(),
        base_url: Some(base_url),
        secret_ref: Some("keychain:p".into()),
        refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
        generation: generation as u64,
        ..Default::default()
    })
    .expect("the normalized source validates");
    conn.execute_batch("UPDATE account_sources SET enabled = 1 WHERE account_id IN ('cp', 'v6')")
        .expect("the normalized accounts re-enable");
}

#[test]
fn wave4_rowids_are_never_replaced_or_rewritten() {
    let conn = wave4_db();
    conn.execute_batch(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
           VALUES ('acct', 'claude', 'org-1', 'cliproxy', 0, 0, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1);
         INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
           content_digest, gate_state, created_at_ms)
           VALUES ('p', 'n', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);
         INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
           frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
           VALUES ('b1', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1);
         INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms)
           VALUES ('r1', 'a', 'claude', 'x', 'pending', 1);
         INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
           VALUES ('ap1', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1);",
    )
    .expect("rows");
    let tables = [
        (
            "account_sources",
            "(rowid, account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms) VALUES ({rowid}, 'acct2', 'claude', 'org-2', 'custom', 0, 0, 'none', 'https://q.test', 'vault:q', 1, 1)",
        ),
        (
            "design_approvals",
            "(rowid, plan_id, node_id, revision, artifact_kind, artifact_ref, content_digest, gate_state, created_at_ms) VALUES ({rowid}, 'p', 'n2', 1, 'external_fig', 'figma://g', 'd', 'pending', 1)",
        ),
        (
            "browser_tab_policies",
            "(rowid, binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms) VALUES ({rowid}, 'b2', 'a', 'm', 'p', '2', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1)",
        ),
        (
            "rotation_attempts",
            "(rowid, attempt_id, agent_id, provider, reason, outcome, started_at_ms) VALUES ({rowid}, 'r2', 'a', 'claude', 'x', 'pending', 1)",
        ),
        (
            "model_approval_bindings",
            "(rowid, approval_id, role, route_spec, selected_model, reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms) VALUES ({rowid}, 'ap2', 'r2', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1)",
        ),
    ];
    for (table, values) in tables {
        refused_with(
            &conn,
            &format!(
                "INSERT OR REPLACE INTO {table} {}",
                values.replace("{rowid}", "1")
            ),
            &format!("{table} rows are never replaced"),
        );
        for statement in ["INSERT", "INSERT OR REPLACE"] {
            refused_with(
                &conn,
                &format!(
                    "{statement} INTO {table} {}",
                    values.replace("{rowid}", "-1")
                ),
                &format!("{table} rowid -1 is reserved"),
            );
        }
        refused_with(
            &conn,
            &format!("UPDATE OR REPLACE {table} SET rowid = 7"),
            &format!("{table} rowid is immutable"),
        );
        conn.execute_batch(&format!(
            "INSERT INTO {table} {}",
            values.replace("{rowid}", "0")
        ))
        .unwrap_or_else(|e| panic!("{table}: a fresh rowid 0 inserts: {e}"));
        refused_with(
            &conn,
            &format!(
                "INSERT OR REPLACE INTO {table} {}",
                values.replace("{rowid}", "0")
            ),
            &format!("{table} rows are never replaced"),
        );
        refused_with(
            &conn,
            &format!("UPDATE OR REPLACE {table} SET rowid = 1 WHERE rowid = 0"),
            &format!("{table} rowid is immutable"),
        );
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(count, 2, "{table} lost no row");
    }
}
