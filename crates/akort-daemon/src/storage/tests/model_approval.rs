use super::grants::wave4_db;
use super::*;

pub(super) fn approved_binding(conn: &Connection, id: &str) {
    approved_binding_at(conn, id, 2);
}

fn approved_binding_at(conn: &Connection, id: &str, policy_revision: i64) {
    conn.execute(
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state,
           requested_at_ms, requester_mission_id, requester_agent_id)
         VALUES (?1, 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, ?2,
                 'pending', 1, 'mission-1', 'agent-1')",
        params![id, policy_revision],
    )
    .expect("pending binding");
    conn.execute(
        "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
           decided_by = 'owner' WHERE approval_id = ?1",
        params![id],
    )
    .expect("approve");
}

pub(super) const SPAWN: ResolvedSpawn<'static> = ResolvedSpawn {
    role: "implementer",
    route_spec: "implementer/primary",
    selected_model: "m",
    reasoning_effort: "high",
    account_id: "acct",
    account_generation: 1,
    policy_revision: 2,
    requester_mission_id: "mission-1",
    requester_agent_id: "agent-1",
};

fn policy_less_fixture() -> Connection {
    let conn = wave4_db();
    conn.execute_batch(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES ('acct', 'claude', 'org-1', 'cliproxy', 0, 'cliproxy', 'https://proxy.test',
                 'keychain:p', 1, 1);",
    )
    .expect("account");
    conn
}

fn approval_fixture() -> Connection {
    let conn = policy_less_fixture();
    conn.execute_batch(
        "INSERT INTO model_approval_policies (role, model, require_owner_approval,
           min_remaining_quota_pct, policy_revision, updated_at_ms)
         VALUES ('implementer', 'm', 1, 20, 2, 1);",
    )
    .expect("policy");
    conn
}

#[test]
fn an_approval_is_consumed_once_while_its_bindings_are_current() {
    let conn = approval_fixture();
    approved_binding(&conn, "ap1");
    assert!(consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("consume"));
    assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 4).expect("replay"));
    assert!(!consume_model_approval(&conn, "ap-none", &SPAWN, 4).expect("unknown"));
}

#[test]
fn the_implicit_default_policy_is_consumable_at_revision_one() {
    let conn = policy_less_fixture();
    approved_binding_at(&conn, "ap1", 1);
    let spawn = ResolvedSpawn {
        policy_revision: 1,
        ..SPAWN
    };
    assert!(consume_model_approval(&conn, "ap1", &spawn, 3).expect("default policy consumes"));
    assert!(!consume_model_approval(&conn, "ap1", &spawn, 4).expect("replay"));
}

#[test]
fn an_explicit_policy_row_stales_a_revision_one_default_approval() {
    let conn = policy_less_fixture();
    approved_binding_at(&conn, "ap1", 1);
    conn.execute_batch(
        "INSERT INTO model_approval_policies (role, model, require_owner_approval,
           min_remaining_quota_pct, policy_revision, updated_at_ms)
         VALUES ('implementer', 'm', 1, 20, 2, 1);",
    )
    .expect("explicit policy");
    let default = ResolvedSpawn {
        policy_revision: 1,
        ..SPAWN
    };
    assert!(!consume_model_approval(&conn, "ap1", &default, 3).expect("staled by explicit row"));
    let explicit = ResolvedSpawn {
        policy_revision: 2,
        ..SPAWN
    };
    assert!(
        !consume_model_approval(&conn, "ap1", &explicit, 3).expect("binding still holds rev 1")
    );
}

#[test]
fn a_requester_mismatch_cannot_consume_another_requesters_approval() {
    let conn = approval_fixture();
    approved_binding(&conn, "ap1");
    for spawn in [
        ResolvedSpawn {
            requester_mission_id: "mission-2",
            ..SPAWN
        },
        ResolvedSpawn {
            requester_agent_id: "agent-2",
            ..SPAWN
        },
    ] {
        assert!(
            !consume_model_approval(&conn, "ap1", &spawn, 3).expect("requester mismatch"),
            "{spawn:?}"
        );
    }
    assert!(consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("matching requester"));
}

#[test]
fn a_requesterless_legacy_binding_cannot_be_consumed() {
    let conn = approval_fixture();
    conn.execute_batch(
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state,
           requested_at_ms)
         VALUES ('legacy', 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, 2,
                 'pending', 1);
         UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
           decided_by = 'owner' WHERE approval_id = 'legacy';",
    )
    .expect("legacy approved binding");
    assert!(!consume_model_approval(&conn, "legacy", &SPAWN, 3).expect("requester mismatch"));
    let empty = ResolvedSpawn {
        requester_mission_id: "",
        requester_agent_id: "",
        ..SPAWN
    };
    assert!(!consume_model_approval(&conn, "legacy", &empty, 3).expect("requester-less"));
    let empty_agent = ResolvedSpawn {
        requester_agent_id: "",
        ..SPAWN
    };
    assert!(!consume_model_approval(&conn, "legacy", &empty_agent, 3).expect("empty agent"));
}

#[test]
fn a_grant_is_verified_only_for_its_scope_requester_and_live_epochs() {
    let conn = approval_fixture();
    conn.execute_batch(
        "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
           selected_model, reasoning_effort, account_id, account_generation, policy_revision,
           granted_by, granted_at_ms)
         VALUES ('g-mission', 'mission', 'mission-1', 'implementer', 'implementer/primary',
                 'm', 'high', 'acct', 1, 2, 'owner', 1),
                ('g-role', 'role', NULL, 'implementer', 'implementer/primary',
                 'm', 'high', 'acct', 1, 2, 'owner', 1);",
    )
    .expect("grants");
    assert!(
        verify_model_approval_grant(&conn, "g-mission", "mission", Some("mission-1"), &SPAWN)
            .expect("mission grant")
    );
    assert!(
        !verify_model_approval_grant(&conn, "g-mission", "mission", Some("mission-2"), &SPAWN)
            .expect("other mission")
    );
    assert!(
        !verify_model_approval_grant(&conn, "g-mission", "mission", None, &SPAWN)
            .expect("scope mismatch")
    );
    assert!(
        verify_model_approval_grant(&conn, "g-role", "role", None, &SPAWN).expect("role grant")
    );
    assert!(
        !verify_model_approval_grant(&conn, "g-role", "role", Some("mission-1"), &SPAWN)
            .expect("mission id on role grant is invalid")
    );
    conn.execute(
        "UPDATE account_sources SET secret_ref = 'keychain:p2', generation = 2
         WHERE account_id = 'acct'",
        [],
    )
    .expect("bump generation");
    assert!(
        !verify_model_approval_grant(&conn, "g-role", "role", None, &SPAWN)
            .expect("stale generation")
    );
}

#[test]
fn an_approval_is_consumed_only_for_its_exact_tuple() {
    let conn = approval_fixture();
    approved_binding(&conn, "ap1");
    let mismatches = [
        ResolvedSpawn {
            role: "lead",
            ..SPAWN
        },
        ResolvedSpawn {
            route_spec: "implementer/fallback-1",
            ..SPAWN
        },
        ResolvedSpawn {
            selected_model: "m2",
            ..SPAWN
        },
        ResolvedSpawn {
            reasoning_effort: "xhigh",
            ..SPAWN
        },
        ResolvedSpawn {
            account_id: "acct-2",
            ..SPAWN
        },
        ResolvedSpawn {
            account_generation: 2,
            ..SPAWN
        },
        ResolvedSpawn {
            policy_revision: 3,
            ..SPAWN
        },
    ];
    for spawn in &mismatches {
        assert!(
            !consume_model_approval(&conn, "ap1", spawn, 3).expect("consume"),
            "{spawn:?} must not consume an approval for {SPAWN:?}"
        );
    }
    assert!(consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("exact tuple"));
}

#[test]
fn an_account_endpoint_change_stales_its_approvals() {
    let conn = approval_fixture();
    approved_binding(&conn, "ap1");
    assert!(
        conn.execute(
            "UPDATE account_sources SET base_url = 'https://other.test' WHERE account_id = 'acct'",
            []
        )
        .is_err(),
        "an endpoint change without a generation bump is refused"
    );
    conn.execute(
        "UPDATE account_sources SET base_url = 'https://other.test', generation = 2
         WHERE account_id = 'acct'",
        [],
    )
    .expect("bumped change");
    assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("stale generation"));
    let current = ResolvedSpawn {
        account_generation: 2,
        ..SPAWN
    };
    assert!(
        !consume_model_approval(&conn, "ap1", &current, 3).expect("row still binds 1"),
        "a caller on the new generation cannot consume an approval for the old one"
    );
}

#[test]
fn a_policy_change_stales_its_approvals() {
    let conn = approval_fixture();
    approved_binding(&conn, "ap1");
    assert!(
        conn.execute(
            "UPDATE model_approval_policies SET min_remaining_quota_pct = 5",
            []
        )
        .is_err(),
        "a policy change without a revision bump is refused"
    );
    conn.execute(
        "UPDATE model_approval_policies SET min_remaining_quota_pct = 5, policy_revision = 3",
        [],
    )
    .expect("bumped change");
    assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("stale revision"));
}

#[test]
fn a_disabled_account_stales_its_approvals() {
    let conn = approval_fixture();
    approved_binding(&conn, "ap1");
    conn.execute("UPDATE account_sources SET enabled = 0", [])
        .expect("disable");
    assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("disabled account"));
}

#[test]
fn recreating_a_policy_or_account_cannot_revive_an_old_epoch() {
    let conn = approval_fixture();
    approved_binding(&conn, "ap1");
    assert!(
        conn.execute("DELETE FROM model_approval_policies", [])
            .is_err(),
        "a policy cannot be deleted and recreated at revision 1"
    );
    assert!(
        conn.execute("DELETE FROM account_sources", []).is_err(),
        "an account cannot be deleted and recreated at generation 1"
    );
    conn.execute(
        "UPDATE model_approval_policies SET require_owner_approval = 0, policy_revision = 3",
        [],
    )
    .expect("relax by bump");
    assert!(
        conn.execute(
            "UPDATE model_approval_policies SET require_owner_approval = 1, policy_revision = 1",
            []
        )
        .is_err(),
        "a revision never returns to a value an old approval holds"
    );
    assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("stale"));
}
