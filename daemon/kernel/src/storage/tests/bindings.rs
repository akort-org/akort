use super::account_rows::daemon_configured_db;
use super::grants::wave4_db;
use super::guardrail_rows::refused_any;
use super::wave4_rows::refused_with;
use super::*;

fn request_binding(
    conn: &Connection,
    id: &str,
    mission: &str,
    agent: &str,
    scope: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state,
           requested_at_ms, requester_mission_id, requester_agent_id, scope)
         VALUES (?1, 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, 1,
                 'pending', 1, ?2, ?3, ?4)",
        params![id, mission, agent, scope],
    )
}

#[test]
fn once_bindings_are_scoped_to_their_requester() {
    let (dir, conn) = daemon_configured_db("once-requester");
    request_binding(&conn, "b1", "m1", "a1", "once").expect("first requester");
    request_binding(&conn, "b2", "m2", "a2", "once")
        .expect("a second requester holds its own live binding");
    assert!(
        request_binding(&conn, "b3", "m1", "a1", "once").is_err(),
        "same requester collides"
    );
    refused_with(
        &conn,
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state,
           requested_at_ms, requester_mission_id, requester_agent_id)
         VALUES ('b1', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'm9', 'a9')",
        "model_approval_bindings rows are never replaced",
    );
    refused_with(
        &conn,
        "INSERT OR REPLACE INTO model_approval_bindings (approval_id, role, route_spec,
           selected_model, reasoning_effort, account_id, account_generation, policy_revision,
           state, requested_at_ms, requester_mission_id, requester_agent_id)
         VALUES ('b9', 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, 1,
                 'pending', 1, 'm1', 'a1')",
        "model_approval_bindings rows are never replaced",
    );
    conn.execute(
        "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
           decided_by = 'owner', scope = 'mission' WHERE approval_id = 'b1'",
        [],
    )
    .expect("approval widens scope to the mission");
    request_binding(&conn, "b4", "m1", "a1", "once")
        .expect("a widened binding no longer holds the once key");

    for scope in ["mission", "role"] {
        refused_with(
            &conn,
            &format!(
                "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
                   reasoning_effort, account_id, account_generation, policy_revision, state,
                   requested_at_ms, requester_mission_id, requester_agent_id, scope)
                 VALUES ('w-{scope}', 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, 1,
                         'pending', 1, 'm7', 'a7', '{scope}')"
            ),
            "an approval binding starts with once scope",
        );
    }
    refused_with(
        &conn,
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state,
           requested_at_ms, requester_mission_id, requester_agent_id, scope)
         VALUES ('w-forever', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'm7', 'a7', 'forever')",
        "model_approval_bindings_scope",
    );
    // b1 now shares b4's requester and tuple, so any of these would delete b4 if it went through.
    for (id, change) in [
        ("b1", "scope = 'once'"),
        ("b1", "approval_id = 'b4'"),
        (
            "b2",
            "requester_mission_id = 'm1', requester_agent_id = 'a1'",
        ),
    ] {
        refused_any(
            &conn,
            &format!(
                "UPDATE OR REPLACE model_approval_bindings SET {change} WHERE approval_id = '{id}'"
            ),
        );
    }
    let kept: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT approval_id, scope, state FROM model_approval_bindings ORDER BY approval_id",
        )
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    let row =
        |id: &str, scope: &str, state: &str| (id.to_owned(), scope.to_owned(), state.to_owned());
    assert_eq!(
        kept,
        [
            row("b1", "mission", "approved"),
            row("b2", "once", "pending"),
            row("b4", "once", "pending"),
        ]
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_binding_without_a_requester_is_refused() {
    let conn = wave4_db();
    for (mission, agent) in [("", "a1"), ("m1", ""), ("", "")] {
        let refused = request_binding(&conn, "b1", mission, agent, "once");
        let code = refused.expect_err("empty requester").sqlite_error_code();
        assert_eq!(code, Some(rusqlite::ErrorCode::ConstraintViolation));
    }
    for (column, value) in [
        ("requester_mission_id", "'m1'"),
        ("requester_agent_id", "'a1'"),
    ] {
        refused_any(
            &conn,
            &format!(
                "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
                   reasoning_effort, account_id, account_generation, policy_revision, state,
                   requested_at_ms, {column})
                 VALUES ('b1', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, {value})"
            ),
        );
    }
    request_binding(&conn, "b1", "m1", "a1", "once").expect("a named requester");
}

#[test]
fn binding_scope_widens_only_on_approval_and_terminal_bindings_are_frozen() {
    let conn = wave4_db();
    request_binding(&conn, "p1", "m1", "a1", "once").expect("pending");
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET scope = 'role' WHERE approval_id = 'p1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET requester_agent_id = 'a2' WHERE approval_id = 'p1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET scope = 'galaxy', state = 'approved', decided_at_ms = 2, decided_by = 'o' WHERE approval_id = 'p1'",
    );
    conn.execute(
        "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
           decided_by = 'owner', scope = 'role' WHERE approval_id = 'p1'",
        [],
    )
    .expect("approve as a role grant");
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET scope = 'once' WHERE approval_id = 'p1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET decided_by = 'mallory' WHERE approval_id = 'p1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET decided_at_ms = 9 WHERE approval_id = 'p1'",
    );
    conn.execute(
        "UPDATE model_approval_bindings SET state = 'used', used_at_ms = 3 WHERE approval_id = 'p1'",
        [],
    )
    .expect("use it");
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET used_at_ms = 4 WHERE approval_id = 'p1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET scope = 'mission' WHERE approval_id = 'p1'",
    );

    request_binding(&conn, "d1", "m2", "a2", "once").expect("pending");
    conn.execute(
        "UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = 2, decided_by = 'owner' WHERE approval_id = 'd1'",
        [],
    )
    .expect("deny");
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET decided_by = 'other' WHERE approval_id = 'd1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_bindings SET decided_at_ms = 5 WHERE approval_id = 'd1'",
    );
    for id in ["p1", "d1"] {
        refused_with(
            &conn,
            &format!("DELETE FROM model_approval_bindings WHERE approval_id = '{id}'"),
            "model_approval_bindings rows are never deleted",
        );
    }
}

fn grant_sql(id: &str, scope: &str, mission: &str) -> String {
    format!(
        "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
           selected_model, reasoning_effort, account_id, account_generation, policy_revision,
           granted_by, granted_at_ms)
         VALUES ('{id}', '{scope}', {mission}, 'implementer', 'implementer/primary', 'm', 'high',
                 'acct', 1, 1, 'owner', 1)"
    )
}

#[test]
fn model_approval_grants_bind_scope_and_revoke_once() {
    let (dir, conn) = daemon_configured_db("approval-grants");
    conn.execute_batch(&grant_sql("g1", "mission", "'m1'"))
        .expect("mission grant");
    conn.execute_batch(&grant_sql("g2", "mission", "'m2'"))
        .expect("another mission");
    conn.execute_batch(&grant_sql("g3", "role", "NULL"))
        .expect("role grant");
    refused_any(&conn, &grant_sql("g4", "mission", "NULL"));
    refused_any(&conn, &grant_sql("g4", "role", "'m1'"));
    refused_any(&conn, &grant_sql("g4", "mission", "''"));
    refused_any(&conn, &grant_sql("g4", "galaxy", "NULL"));
    refused_with(
        &conn,
        &grant_sql("", "role", "NULL").replace("'m', 'high'", "'m-empty-id', 'high'"),
        "model_approval_grants_text",
    );
    refused_with(
        &conn,
        &grant_sql("g4", "role", "NULL")
            .replace("'owner'", "''")
            .replace("'m', 'high'", "'m-empty-grantor', 'high'"),
        "model_approval_grants_text",
    );
    assert!(
        conn.prepare("SELECT rowid FROM model_approval_grants")
            .is_err(),
        "model_approval_grants has no implicit rowid to replace"
    );
    refused_with(
        &conn,
        &grant_sql("g4", "mission", "'m1'"),
        "model_approval_grants rows are never replaced",
    );
    refused_with(
        &conn,
        &grant_sql("g4", "role", "NULL"),
        "model_approval_grants rows are never replaced",
    );
    refused_with(
        &conn,
        &grant_sql("g1", "mission", "'m9'").replace("INSERT", "INSERT OR REPLACE"),
        "model_approval_grants rows are never replaced",
    );
    refused_any(
        &conn,
        &grant_sql("g5", "mission", "'m5'")
            .replace(
                "granted_at_ms)",
                "granted_at_ms, revoked_at_ms, revoked_by)",
            )
            .replace("'owner', 1)", "'owner', 1, 2, 'owner')"),
    );
    refused_any(
        &conn,
        "UPDATE model_approval_grants SET revoked_at_ms = 2 WHERE grant_id = 'g1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_grants SET revoked_by = '', revoked_at_ms = 2 WHERE grant_id = 'g1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_grants SET account_generation = 2 WHERE grant_id = 'g1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_grants SET mission_id = 'm7' WHERE grant_id = 'g1'",
    );
    conn.execute_batch("UPDATE model_approval_grants SET revoked_at_ms = 2, revoked_by = 'owner' WHERE grant_id = 'g1'")
        .expect("revoke");
    refused_any(
        &conn,
        "UPDATE model_approval_grants SET revoked_at_ms = NULL, revoked_by = NULL WHERE grant_id = 'g1'",
    );
    refused_any(
        &conn,
        "UPDATE model_approval_grants SET revoked_at_ms = 3 WHERE grant_id = 'g1'",
    );
    conn.execute_batch(&grant_sql("g6", "mission", "'m1'"))
        .expect("re-grant after revocation");
    for id in ["g1", "g3"] {
        refused_with(
            &conn,
            &format!("DELETE FROM model_approval_grants WHERE grant_id = '{id}'"),
            "model_approval_grants rows are never deleted",
        );
    }
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}
