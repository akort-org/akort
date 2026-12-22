use crate::wave4_case_rows::SHA_A;

pub(crate) fn requester_binding_row(id: &str, mission: &str, agent: &str, scope: &str) -> String {
    format!(
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms,
           requester_mission_id, requester_agent_id, scope)
         VALUES ('{id}', 'f224-role', 'f224/route', 'f224-model', 'high', 'f224-acct', 1, 1,
                 'pending', 1, '{mission}', '{agent}', '{scope}')"
    )
}

pub(crate) fn approval_grant_row(id: &str, scope: &str, mission: &str) -> String {
    format!(
        "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
           selected_model, reasoning_effort, account_id, account_generation, policy_revision,
           granted_by, granted_at_ms)
         VALUES ('{id}', '{scope}', {mission}, 'f224-grant-role', 'f224/grant', 'f224-model',
                 'high', 'f224-acct', 1, 1, 'owner', 1)"
    )
}

pub(crate) fn witness_expr(plan: &str, node: &str, attempt: i64, test_ids: &str) -> String {
    format!(
        "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
           red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code,
           green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at)
         VALUES ({plan}, {node}, {attempt}, 'cargo test', {test_ids}, '{SHA_A}', 101, 'red-digest',
                 'red', '{SHA_A}', 0, 'green-digest', 'green', '{SHA_A}', '1 file', 1, 0, 1)"
    )
}
