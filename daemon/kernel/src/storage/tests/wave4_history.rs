use super::grants::wave4_db;
use super::guardrail_rows::refused_any;

#[test]
fn wave4_history_is_never_deleted_or_rewritten() {
    let conn = wave4_db();
    conn.execute_batch(
        "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
           content_digest, gate_state, created_at_ms)
           VALUES ('p', 'n', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);
         INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
           frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
           VALUES ('b1', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1);
         INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id, reason, outcome, started_at_ms)
           VALUES ('r1', 'a', 'claude', 'x', 'cooldown', 'pending', 1);",
    )
    .expect("rows");
    refused_any(
        &conn,
        "UPDATE design_approvals SET gate_state = 'waived', approver = 'o', decided_at_ms = 2,
           waiver_reason = 'skip' WHERE node_id = 'n'",
    );
    refused_any(&conn, "DELETE FROM design_approvals");
    refused_any(
        &conn,
        "UPDATE design_approvals SET gate_state = 'approved', approver = '', decided_at_ms = 2 WHERE node_id = 'n'",
    );
    for (plan, node, approver) in [
        ("''", "'n2'", "NULL"),
        ("'p'", "''", "NULL"),
        ("'p'", "X'6e33'", "NULL"),
    ] {
        refused_any(
            &conn,
            &format!(
                "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
                   content_digest, gate_state, approver, created_at_ms)
                 VALUES ({plan}, {node}, 1, 'external_fig', 'figma://f', 'd', 'pending', {approver}, 1)"
            ),
        );
    }
    refused_any(
        &conn,
        "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver,
           decided_at_ms, waiver_reason, created_at_ms)
         VALUES ('p', 'w', 1, 'waived', '', 1, 'backend only', 1)",
    );
    conn.execute_batch("UPDATE design_approvals SET gate_state = 'revise', approver = 'o', decided_at_ms = 2 WHERE node_id = 'n'")
        .expect("pending -> revise");

    conn.execute_batch("UPDATE browser_tab_policies SET revoked_at_ms = 2")
        .expect("revoke");
    refused_any(&conn, "DELETE FROM browser_tab_policies");
    for at in 0..8 {
        let mut values = [
            "'b9'",
            "'a'",
            "'m'",
            "'p'",
            "'9'",
            "'0'",
            "'d'",
            "'https://a.test'",
        ];
        values[at] = "''";
        refused_any(
            &conn,
            &format!(
                "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
                   frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
                 VALUES ({}, 'akort_tab_group', 'pending', 1)",
                values.join(", ")
            ),
        );
    }

    refused_any(
        &conn,
        "UPDATE rotation_attempts SET outcome = 'switched', finished_at_ms = 2 WHERE attempt_id = 'r1'",
    );
    refused_any(
        &conn,
        "UPDATE rotation_attempts SET to_account_id = '' WHERE attempt_id = 'r1'",
    );
    conn.execute_batch("UPDATE rotation_attempts SET outcome = 'failed', finished_at_ms = 2 WHERE attempt_id = 'r1'")
        .expect("finish without a target");
    refused_any(&conn, "DELETE FROM rotation_attempts");
    for (attempt, agent, provider, from, to) in [
        ("''", "'a'", "'claude'", "NULL", "NULL"),
        ("'r2'", "''", "'claude'", "NULL", "NULL"),
        ("'r2'", "'a'", "''", "NULL", "NULL"),
        ("'r2'", "'a'", "'claude'", "''", "NULL"),
        ("'r2'", "'a'", "'claude'", "NULL", "''"),
        ("X'7232'", "'a'", "'claude'", "NULL", "NULL"),
    ] {
        refused_any(
            &conn,
            &format!(
                "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
                   to_account_id, reason, outcome, started_at_ms)
                 VALUES ({attempt}, {agent}, {provider}, {from}, {to}, 'x', 'pending', 1)"
            ),
        );
    }
}

#[test]
fn wave4_text_keys_and_test_ids_refuse_blobs_and_empties() {
    let conn = wave4_db();
    for key in ["''", "X'6731'"] {
        refused_any(
            &conn,
            &format!(
                "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
                   target_thread_id, target_mission_id, created_at_ms) VALUES ({key}, 'o', 'agent', 'a', 't', 'm', 1)"
            ),
        );
        refused_any(
            &conn,
            &format!(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
                 VALUES ({key}, 'codex', 'k', 'local', 0, 'local_harness', '/s/k', 1, 1)"
            ),
        );
        refused_any(
            &conn,
            &format!(
                "INSERT INTO model_approval_policies (role, model, require_owner_approval, policy_revision, updated_at_ms)
                 VALUES ({key}, 'm', 1, 1, 1)"
            ),
        );
        refused_any(
            &conn,
            &format!(
                "INSERT INTO model_approval_policies (role, model, require_owner_approval, policy_revision, updated_at_ms)
                 VALUES ('r', {key}, 1, 1, 1)"
            ),
        );
        refused_any(
            &conn,
            &format!(
                "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
                   reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms,
                   requester_mission_id, requester_agent_id)
                 VALUES ({key}, 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'm1', 'a1')"
            ),
        );
        refused_any(
            &conn,
            &format!("INSERT INTO update_activations (update_id, listed_at_ms) VALUES ({key}, 1)"),
        );
        refused_any(
            &conn,
            &format!(
                "INSERT INTO import_sessions (import_id, actor, source_kind, source_path, state,
                   created_at_ms, updated_at_ms) VALUES ({key}, 'o', 'repo', '/r', 'previewed', 1, 1)"
            ),
        );
    }
    conn.execute_batch("INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u1', 1)")
        .expect("activation");
    refused_any(
        &conn,
        "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', '', 1)",
    );
    refused_any(
        &conn,
        "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', X'61', 1)",
    );
    for (mission, agent) in [("X'6d'", "'a1'"), ("'m1'", "X'61'")] {
        refused_any(
            &conn,
            &format!(
                "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
                   reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms,
                   requester_mission_id, requester_agent_id)
                 VALUES ('ap', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, {mission}, {agent})"
            ),
        );
    }

    let sha = "a".repeat(40);
    let witness = |plan: &str, node: &str, test_ids: &str| {
        format!(
            "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
               red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code,
               green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at)
             VALUES ({plan}, {node}, 1, 'c', {test_ids}, '{sha}', 1, 'd', '', '{sha}', 0, 'd', '', '{sha}', '', 1, 0, 1)"
        )
    };
    refused_any(&conn, &witness("'p'", "'n'", "CAST('[\"t\"]' AS BLOB)"));
    refused_any(&conn, &witness("'p'", "'n'", "jsonb('[\"t\"]')"));
    refused_any(&conn, &witness("''", "'n'", "'[]'"));
    refused_any(&conn, &witness("'p'", "''", "'[]'"));
    refused_any(&conn, &witness("X'70'", "'n'", "'[]'"));
    conn.execute_batch(&witness("'p'", "'n'", "'[\"t\"]'"))
        .expect("a text witness");
}
