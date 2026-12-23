use akort_daemon::clock::digest_hex;
use akort_daemon::storage::{RECEIPT_FORMAT_VERSION, migrate_through};
use akort_daemon::v1;
use prost::Message;
use rusqlite::{Connection, params};

use crate::common::*;
use crate::peer_lane_support::db;
use crate::query_plans::Rows;
use crate::released::{CHECKSUMS, all_rows, released};
use crate::rowid_0014::shipped_0014;
use crate::support::{
    AGENT_ROOT, DEVICE_A, DEVICE_B, ENV, MIGRATION_SQLS, MISSION_ID, PRINCIPAL_SHARED,
    STREAM_EPOCH, insert_0004_receipt, make_receipt, queue_request, seed_0004_schema,
};
use crate::wave4_case_rows::SHA_A;
use crate::wave4_schema::assert_wave4_schema;

/// Tables the predecessor populated, each read in a stable order.
pub(crate) fn predecessor_tables(last_version: i64) -> Vec<&'static str> {
    let mut tables = vec![
        "SELECT * FROM receipts ORDER BY actor, device_id, environment_id, client_request_id",
        "SELECT * FROM custom_role_bases ORDER BY role_key",
        "SELECT * FROM scope_ledgers ORDER BY mission_id, agent_id",
    ];
    if last_version >= 7 {
        tables.push(
            "SELECT event_id, mission_id, kind, plan_node_id, detail, occurred_at
             FROM guardrail_events ORDER BY event_id",
        );
    }
    if last_version >= 11 {
        tables.push("SELECT * FROM mesh_roots_seen ORDER BY kind, path");
    }
    if last_version >= 12 {
        tables.extend([
            "SELECT account_id, provider, provider_account_id, source_kind, priority, enabled,
                    refresh_owner, home_path, base_url, secret_ref, generation, created_at_ms, updated_at_ms
             FROM account_sources ORDER BY account_id",
            "SELECT role, model, require_owner_approval, min_remaining_quota_pct, policy_revision,
                    updated_at_ms
             FROM model_approval_policies ORDER BY role, model",
            "SELECT approval_id, role, route_spec, selected_model, reasoning_effort, account_id,
                    account_generation, policy_revision, state, requested_at_ms, decided_at_ms,
                    decided_by, used_at_ms
             FROM model_approval_bindings ORDER BY approval_id",
            "SELECT plan_id, node_id, revision, artifact_kind, artifact_ref, content_digest,
                    gate_state, approver, decided_at_ms, waiver_reason, created_at_ms
             FROM design_approvals ORDER BY plan_id, node_id, revision",
            "SELECT binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id,
                    origin, attachment, external_origin_approval, created_at_ms, revoked_at_ms
             FROM browser_tab_policies ORDER BY binding_id",
            "SELECT attempt_id, agent_id, provider, from_account_id, to_account_id, reason,
                    outcome, started_at_ms, finished_at_ms
             FROM rotation_attempts ORDER BY attempt_id",
            "SELECT plan_id, node_id, attempt, test_command, test_ids, red_at_sha, red_exit_code,
                    red_output_digest, red_excerpt, green_at_sha, green_exit_code,
                    green_output_digest, green_excerpt, head_sha, diffstat, tests_passed,
                    tests_failed, recorded_at
             FROM lane_completion_witnesses ORDER BY plan_id, node_id, attempt",
        ]);
    }
    tables
}

/// A real database built by the shipped migrator through `last_version`, holding 0004-era receipts
/// plus rows native to 0008 (and 0011 when reached).
fn seed_wave4_predecessor(name: &str, last_version: i64) -> (TestDir, Vec<Rows>) {
    let dir = TestDir::new(name);
    let mut conn = db(&dir);
    seed_0004_schema(&conn);
    conn.execute(
        "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
        params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
    )
    .expect("insert environment");
    let target = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some(MISSION_ID.into()),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 1,
        ..Default::default()
    };
    for (n, device) in [DEVICE_A, DEVICE_B].into_iter().enumerate() {
        let request_id = format!("req-wave4-{n}");
        let request = queue_request(&request_id, device, target.clone(), "message-1");
        let receipt = make_receipt(
            &request_id,
            target.clone(),
            &format!("queue-{n}"),
            n as u64 + 1,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            device,
            &request_id,
            "QueueMessage",
            &request.encode_to_vec(),
            &receipt.encode_to_vec(),
            n as i64 + 1,
            RECEIPT_FORMAT_VERSION,
        );
    }
    migrate_through(&mut conn, last_version).expect("migrate the predecessor");
    conn.execute(
        "INSERT INTO custom_role_bases (role_key, base_role, updated_at)
         VALUES ('custom:docs', 'implementer', '2026-11-02T00:00:00Z')",
        [],
    )
    .expect("0008-native role base");
    conn.execute(
        "INSERT INTO scope_ledgers (mission_id, agent_id, plan_node_id, revision, body, updated_at)
         VALUES (?1, ?2, 'node-1', 3, ?3, '2026-11-02T00:00:00Z')",
        params![MISSION_ID, AGENT_ROOT, lead_scope().encode_to_vec()],
    )
    .expect("0008-native scope ledger");
    if last_version >= 7 {
        conn.execute(
            "INSERT INTO guardrail_events (event_id, mission_id, kind, plan_node_id, detail, occurred_at)
             VALUES ('guardrail-0007', ?1, 'stale_sha_blocked', 'node-1', 'old sha', '2026-11-02T00:00:00Z')",
            params![MISSION_ID],
        )
        .expect("0007-native guardrail event");
    }
    if last_version >= 11 {
        conn.execute(
            "INSERT INTO mesh_roots_seen (kind, path, boot_id, first_seen_ms, last_seen_ms)
             VALUES ('work_root', '/srv/akort/old-work', 'boot-0011', 1, 2)",
            [],
        )
        .expect("0011-native row");
    }
    if last_version >= 12 {
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, generation, created_at_ms,
               updated_at_ms)
             VALUES ('acct-0012', 'claude', 'org-0012', 'custom', 1, 1, 'none',
                     'https://gw.test/v1', 'vault:old', 2, 1, 1)",
            [],
        )
        .expect("0012-native account source");
        conn.execute(
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('predecessor-role', 'predecessor-model', 1, 20, 1, 1)",
            [],
        )
        .expect("0012-native approval policy");
        conn.execute(
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state,
               requested_at_ms)
             VALUES ('binding-0012', 'predecessor-role', 'predecessor/route',
                     'predecessor-model', 'high', 'acct-0012', 1, 1, 'pending', 1)",
            [],
        )
        .expect("0012-native approval binding");
        conn.execute(
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES ('predecessor-plan', 'predecessor-node', 1, 'external_fig', 'figma://old',
                     'digest-old', 'pending', 1)",
            [],
        )
        .expect("0012-native design approval");
        conn.execute(
            "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
               frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
             VALUES ('binding-0012', 'agent', ?1, 'predecessor-profile', 'predecessor-tab', '0',
                     'predecessor-doc', 'https://predecessor.test', 'akort_tab_group', 'pending', 1)",
            params![MISSION_ID],
        )
        .expect("0012-native browser tab policy");
        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id, reason,
               outcome, started_at_ms)
             VALUES ('rotation-0012', 'predecessor-agent', 'claude', 'acct-0012', 'cooldown',
                     'pending', 1)",
            [],
        )
        .expect("0012-native rotation attempt");
        conn.execute(
            "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command,
               test_ids, red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha,
               green_exit_code, green_output_digest, green_excerpt, head_sha, diffstat,
               tests_passed, tests_failed, recorded_at)
             VALUES ('predecessor-plan', 'predecessor-node', 1, 'cargo test', '[\"t\"]', ?1, 101,
                     'red-digest', 'red', ?1, 0, 'green-digest', 'green', ?1, '1 file', 1, 0, 1)",
            params![SHA_A],
        )
        .expect("0012-native lane completion witness");
    }
    assert_eq!(all_rows(&conn, CHECKSUMS), released(last_version));
    let snapshot = predecessor_tables(last_version)
        .into_iter()
        .map(|sql| all_rows(&conn, sql))
        .collect::<Vec<_>>();
    assert_eq!(snapshot[0].len(), 2);
    assert!(snapshot.iter().all(|rows| !rows.is_empty()));
    (dir, snapshot)
}

fn lead_scope() -> v1::LeadScope {
    v1::LeadScope {
        objective: "ship wave 4".into(),
        in_scope: vec!["crates/akort-daemon".into()],
        invariants: vec!["0001..=0011 bytes never change".into()],
        ..Default::default()
    }
}

/// The ledger reads back through the production decoder after the upgrade.
fn assert_scope_survives(conn: &Connection) {
    let target = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some(MISSION_ID.into()),
        entity_id: Some(AGENT_ROOT.into()),
        ..Default::default()
    };
    let scope = akort_daemon::plan_engine::scope::get_scope(conn, &target).expect("scope reads");
    assert_eq!(
        (scope.objective, scope.in_scope, scope.invariants),
        (
            lead_scope().objective,
            lead_scope().in_scope,
            lead_scope().invariants
        )
    );
}

pub(crate) fn assert_wave4_upgrade(name: &str, last_version: i64) {
    let (dir, before) = seed_wave4_predecessor(name, last_version);
    let shipped_0013 = digest_hex(&[MIGRATION_SQLS[12].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 20, "{pass}: 1..=20 are applied");
        assert_eq!(
            &after[..12],
            released(12).as_slice(),
            "{pass}: 1..=12 keep their released checksums"
        );
        assert_eq!(
            after[12],
            vec![13.into(), shipped_0013.clone().into()],
            "{pass}: 0013 records the shipped sql"
        );
        assert_eq!(
            after[13],
            vec![14.into(), shipped_0014().into()],
            "{pass}: 0014 records the shipped sql"
        );
        let rows = predecessor_tables(last_version)
            .into_iter()
            .map(|sql| all_rows(&conn, sql))
            .collect::<Vec<_>>();
        assert_eq!(rows, before, "{pass}: predecessor rows survive");
        if last_version >= 12 {
            assert_eq!(
                all_rows(
                    &conn,
                    "SELECT requester_mission_id, requester_agent_id, scope
                     FROM model_approval_bindings WHERE approval_id = 'binding-0012'"
                ),
                vec![vec![
                    rusqlite::types::Value::Text(String::new()),
                    rusqlite::types::Value::Text(String::new()),
                    rusqlite::types::Value::Text("once".into()),
                ]],
                "{pass}: upgraded 0012 binding adopts the once defaults"
            );
            assert_eq!(
                all_rows(
                    &conn,
                    "SELECT home_dev, home_ino, home_chain_pins
                     FROM account_sources WHERE account_id = 'acct-0012'"
                ),
                vec![vec![
                    rusqlite::types::Value::Null,
                    rusqlite::types::Value::Null,
                    rusqlite::types::Value::Null,
                ]],
                "{pass}: upgraded 0012 account stays unpinned"
            );
        }
        assert_scope_survives(&conn);
    }
    assert_wave4_schema(&db(&dir));
}
