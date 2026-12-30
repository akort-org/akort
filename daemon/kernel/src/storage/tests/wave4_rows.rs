use super::account_rows::daemon_configured_db;
use super::model_approval::{SPAWN, approved_binding};
use super::*;

pub(super) fn refused_with(conn: &Connection, sql: &str, message: &str) {
    match conn.execute_batch(sql) {
        Err(rusqlite::Error::SqliteFailure(_, Some(got))) if got.contains(message) => {}
        other => panic!("{sql}\nexpected {message:?}, got {other:?}"),
    }
}

#[test]
fn replace_cannot_restart_an_epoch_or_revive_a_used_approval() {
    let (dir, conn) = daemon_configured_db("replace-epochs");
    conn.execute_batch(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES ('acct', 'claude', 'org-1', 'cliproxy', 0, 'cliproxy', 'https://proxy.test',
                 'keychain:p', 1, 1);
         INSERT INTO model_approval_policies (role, model, require_owner_approval,
           min_remaining_quota_pct, policy_revision, updated_at_ms)
         VALUES ('implementer', 'm', 1, 20, 2, 1);",
    )
    .expect("account and policy");
    approved_binding(&conn, "ap1");
    conn.execute_batch(
        "UPDATE account_sources SET secret_ref = 'keychain:p2', generation = 2;
         UPDATE model_approval_policies SET min_remaining_quota_pct = 5, policy_revision = 3;",
    )
    .expect("bump both epochs");
    refused_with(
        &conn,
        "INSERT OR REPLACE INTO account_sources (account_id, provider, provider_account_id,
           source_kind, priority, refresh_owner, base_url, secret_ref, generation,
           created_at_ms, updated_at_ms)
         VALUES ('acct', 'claude', 'org-1', 'cliproxy', 0, 'cliproxy', 'https://proxy.test',
                 'keychain:p', 1, 1, 1)",
        "account_sources rows are never replaced",
    );
    refused_with(
        &conn,
        "INSERT OR REPLACE INTO account_sources (account_id, provider, provider_account_id,
           source_kind, priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES ('acct-alias', 'claude', 'org-1', 'cliproxy', 0, 'cliproxy', 'https://proxy.test',
                 'keychain:p', 1, 1)",
        "account_sources rows are never replaced",
    );
    refused_with(
        &conn,
        "REPLACE INTO model_approval_policies (role, model, require_owner_approval,
           min_remaining_quota_pct, policy_revision, updated_at_ms)
         VALUES ('implementer', 'm', 1, 20, 2, 1)",
        "model_approval_policies rows are never replaced",
    );
    assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("stale"));
    let stale = SPAWN;
    assert!(
        !consume_model_approval(&conn, "ap1", &stale, 4).expect("still stale"),
        "the epochs stayed at 2, so the approval for 1 never comes back"
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn update_or_replace_cannot_enable_a_second_refresh_owner() {
    let (dir, conn) = daemon_configured_db("replace-owner");
    conn.execute_batch(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES ('a1', 'claude', 'org-1', 'cliproxy', 0, 1, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1),
                ('a2', 'claude', 'org-1', 'custom', 1, 0, 'none', 'https://g.test', 'vault:g', 1, 1);",
    )
    .expect("two sources");
    refused_with(
        &conn,
        "UPDATE OR REPLACE account_sources SET enabled = 1 WHERE account_id = 'a2'",
        "account_sources rows are never replaced",
    );
    let accounts: i64 = conn
        .query_row("SELECT COUNT(*) FROM account_sources", [], |row| row.get(0))
        .expect("count");
    assert_eq!(accounts, 2, "no account was deleted by the conflict");
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replace_cannot_reset_any_wave4_terminal_row() {
    let (dir, conn) = daemon_configured_db("replace-terminal");
    conn.execute_batch(&format!(
        "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
           target_thread_id, target_mission_id, created_at_ms) VALUES ('g1', 'o', 'agent', 'a', 't', 'm', 1);
         UPDATE thread_read_grants SET revoked_at_ms = 2, revoked_by = 'o';
         INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms,
           requester_mission_id, requester_agent_id)
           VALUES ('ap1', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'm1', 'a1');
         UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = 2, decided_by = 'o';
         INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u1', 1);
         INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', 'a', 1);
         UPDATE update_activations SET activation_committed = 1, activation_committed_at_ms = 2;
         UPDATE update_resume_list SET resumed_at_ms = 3;
         INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms)
           VALUES ('r1', 'a', 'claude', 'x', 'pending', 1);
         UPDATE rotation_attempts SET outcome = 'failed', finished_at_ms = 2;
         INSERT INTO import_sessions (import_id, actor, source_kind, source_path, state,
           created_at_ms, updated_at_ms) VALUES ('i1', 'o', 'repo', '/r', 'previewed', 1, 1);
         UPDATE import_sessions SET state = 'cancelled';
         INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
           content_digest, gate_state, created_at_ms)
           VALUES ('p', 'n', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);
         UPDATE design_approvals SET gate_state = 'revise', approver = 'o', decided_at_ms = 2;
         INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
           frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
           VALUES ('b1', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1);
         UPDATE browser_tab_policies SET revoked_at_ms = 2;
         INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
           red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code,
           green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at)
           VALUES ('p', 'n', 1, 'c', '[]', '{sha}', 1, 'd', '', '{sha}', 0, 'd', '', '{sha}', '', 1, 0, 1);",
        sha = "a".repeat(40)
    ))
    .expect("terminal rows");
    let sha = "a".repeat(40);
    let replays = [
        ("thread_read_grants", "INSERT OR REPLACE INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id, target_mission_id, created_at_ms) VALUES ('g1', 'o', 'agent', 'a', 't', 'm', 1)".to_owned()),
        ("model_approval_bindings", "REPLACE INTO model_approval_bindings (approval_id, role, route_spec, selected_model, reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms, requester_mission_id, requester_agent_id) VALUES ('ap1', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'm1', 'a1')".to_owned()),
        ("update_activations", "REPLACE INTO update_activations (update_id, listed_at_ms) VALUES ('u1', 1)".to_owned()),
        ("update_resume_list", "REPLACE INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', 'a', 1)".to_owned()),
        ("rotation_attempts", "REPLACE INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms) VALUES ('r1', 'a', 'claude', 'x', 'pending', 1)".to_owned()),
        ("import_sessions", "REPLACE INTO import_sessions (import_id, actor, source_kind, source_path, state, created_at_ms, updated_at_ms) VALUES ('i1', 'o', 'repo', '/r', 'previewed', 1, 1)".to_owned()),
        ("design_approvals", "REPLACE INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref, content_digest, gate_state, created_at_ms) VALUES ('p', 'n', 1, 'external_fig', 'figma://g', 'd2', 'pending', 1)".to_owned()),
        ("browser_tab_policies", "REPLACE INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms) VALUES ('b1', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1)".to_owned()),
        ("lane_completion_witnesses", format!("REPLACE INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids, red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code, green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at) VALUES ('p', 'n', 1, 'c2', '[]', '{sha}', 1, 'd', '', '{sha}', 0, 'd', '', '{sha}', '', 9, 0, 1)")),
    ];
    for (table, sql) in &replays {
        refused_with(&conn, sql, &format!("{table} rows are never replaced"));
    }
    refused_with(
        &conn,
        "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
           target_thread_id, target_mission_id, created_at_ms) VALUES ('g2', 'o', 'agent', 'a', 't', 'm', 1);
         INSERT OR REPLACE INTO thread_read_grants (grant_id, grantor_principal, grantee_kind,
           grantee_id, target_thread_id, target_mission_id, created_at_ms)
           VALUES ('g3', 'o', 'agent', 'a', 't', 'm', 2)",
        "thread_read_grants rows are never replaced",
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}
