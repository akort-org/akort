pub(crate) const WAVE4_TABLES: [&str; 12] = [
    "thread_read_grants",
    "account_sources",
    "model_approval_policies",
    "model_approval_bindings",
    "model_approval_grants",
    "update_activations",
    "update_resume_list",
    "rotation_attempts",
    "import_sessions",
    "design_approvals",
    "browser_tab_policies",
    "lane_completion_witnesses",
];

/// `None` means the write must be accepted; `Some(text)` means it must be refused with exactly that constraint.
pub(crate) type Case = (&'static str, Option<&'static str>, String);

pub(crate) fn ok(name: &'static str, sql: &str) -> Case {
    (name, None, sql.to_owned())
}

pub(crate) fn refused(name: &'static str, reason: &'static str, sql: &str) -> Case {
    (name, Some(reason), sql.to_owned())
}

pub(crate) const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub(crate) fn grant_row(id: &str, kind: &str, thread: &str) -> String {
    format!(
        "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
           target_thread_id, target_mission_id, created_at_ms)
         VALUES ({id}, 'owner', '{kind}', 'p', '{thread}', 'm', 1)"
    )
}

pub(crate) fn account_row(
    id: &str,
    kind: &str,
    owner: &str,
    enabled: i64,
    secret: &str,
    url: &str,
) -> String {
    let (home, url) = if kind == "local" {
        ("'/s/accounts/claude/a'".to_owned(), "NULL".to_owned())
    } else {
        ("NULL".to_owned(), format!("'{url}'"))
    };
    format!(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, home_path, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES ('{id}', 'claude', 'org-1', '{kind}', 0, {enabled}, '{owner}', {home}, {url},
                 '{secret}', 1, 1)"
    )
}

pub(crate) fn binding_row(id: &str, state: &str) -> String {
    let (decided_at, decided_by, used_at) = match state {
        "pending" => ("NULL", "NULL", "NULL"),
        "used" => ("2", "'owner'", "3"),
        _ => ("2", "'owner'", "NULL"),
    };
    format!(
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms,
           decided_at_ms, decided_by, used_at_ms, requester_mission_id, requester_agent_id)
         VALUES ('{id}', 'implementer', 'implementer/primary', 'gpt-6.3-astra', 'high', 'a1', 1, 1,
                 '{state}', 1, {decided_at}, {decided_by}, {used_at}, 'm', 'agent')"
    )
}

pub(crate) fn import_row(id: &str, kind: &str, state: &str) -> String {
    format!(
        "INSERT INTO import_sessions (import_id, actor, source_kind, source_path, state, created_at_ms,
           updated_at_ms) VALUES ('{id}', 'owner', '{kind}', '/r', '{state}', 1, 1)"
    )
}

pub(crate) fn design_row(node: &str, kind: &str, artifact: &str, state: &str) -> String {
    let decided = if state == "pending" {
        "NULL, NULL"
    } else {
        "'owner', 2"
    };
    format!(
        "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
           content_digest, gate_state, approver, decided_at_ms, created_at_ms)
         VALUES ('p', '{node}', 1, '{kind}', '{artifact}', 'd', '{state}', {decided}, 1)"
    )
}

pub(crate) fn tab_row(id: &str, tab: &str, attachment: &str, approval: &str) -> String {
    format!(
        "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id, frame_id,
           document_id, origin, attachment, external_origin_approval, created_at_ms)
         VALUES ('{id}', 'agent', 'm', 'prof', '{tab}', '0', 'doc', 'https://a.test', '{attachment}',
                 '{approval}', 1)"
    )
}

pub(crate) fn witness_row(
    attempt: i64,
    test_ids: &str,
    red_sha: &str,
    red_excerpt: &str,
) -> String {
    format!(
        "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
           red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code,
           green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at)
         VALUES ('p', 'n', {attempt}, 'cargo test', '{test_ids}', '{red_sha}', 101, 'dr', {red_excerpt},
                 '{SHA_A}', 0, 'dg', 'ok', '{SHA_A}', '1 file', 1, 0, 1)"
    )
}
