use super::wave4_0013_rows::{approval_grant_row, requester_binding_row, witness_expr};
use super::wave4_case_rows::{
    Case, account_row, design_row, grant_row, import_row, ok, refused, tab_row,
};

pub(crate) fn wave4_0013_cases() -> Vec<Case> {
    let mut cases = vec![
        ok(
            "F202 executed_model_mismatch is a guardrail kind",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES ('f202-mismatch', 'm-f202', 'executed_model_mismatch', '2026-12-01T00:00:00Z')",
        ),
        refused(
            "F202 an unknown guardrail kind",
            "guardrail_events_kind",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES ('f202-bad-kind', 'm-f202', 'lead_direct_work', '2026-12-01T00:00:00Z')",
        ),
        refused(
            "F202 a NULL guardrail event id",
            "NOT NULL constraint failed: guardrail_events.event_id",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES (NULL, 'm-f202', 'stale_sha_blocked', '2026-12-01T00:00:00Z')",
        ),
        refused(
            "F202 an empty guardrail event id",
            "guardrail_events_event_id",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES ('', 'm-f202', 'stale_sha_blocked', '2026-12-01T00:00:00Z')",
        ),
        refused(
            "F202 a BLOB guardrail event id",
            "guardrail_events_event_id",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES (X'0102', 'm-f202', 'stale_sha_blocked', '2026-12-01T00:00:00Z')",
        ),
        // F224: once bindings are scoped to their requester and approval may widen the scope once.
        ok(
            "F224 first requester holds a pending once binding",
            &requester_binding_row("f224-b1", "m1", "a1", "once"),
        ),
        ok(
            "F224 second requester holds its own pending once binding",
            &requester_binding_row("f224-b2", "m2", "a2", "once"),
        ),
        refused(
            "F224 same requester duplicate live once binding",
            "model_approval_bindings rows are never replaced",
            &requester_binding_row("f224-b3", "m1", "a1", "once"),
        ),
        refused(
            "F224 pending binding scope change to mission",
            "an approval binding scope changes only when it is approved",
            "UPDATE model_approval_bindings SET scope = 'mission' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 pending binding scope change to role",
            "an approval binding scope changes only when it is approved",
            "UPDATE model_approval_bindings SET scope = 'role' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 requester_mission_id is immutable",
            "an approval binding requester is immutable",
            "UPDATE model_approval_bindings SET requester_mission_id = 'm9' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 requester_agent_id is immutable",
            "an approval binding requester is immutable",
            "UPDATE model_approval_bindings SET requester_agent_id = 'a9' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 an unknown binding scope",
            "model_approval_bindings_scope",
            &requester_binding_row("f224-badscope", "m8", "a8", "galaxy"),
        ),
        refused(
            "F400 a pending mission-scope binding is refused",
            "an approval binding starts with once scope",
            &requester_binding_row("f400-mission", "m7", "a7", "mission"),
        ),
        refused(
            "F400 a pending role-scope binding is refused",
            "an approval binding starts with once scope",
            &requester_binding_row("f400-role", "m7", "a7", "role"),
        ),
        refused(
            "F400 an invalid binding scope still reports the constraint",
            "model_approval_bindings_scope",
            &requester_binding_row("f400-forever", "m7", "a7", "forever"),
        ),
        ok(
            "F224 approval widens a once binding to the mission",
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
               decided_by = 'owner', scope = 'mission' WHERE approval_id = 'f224-b1'",
        ),
        ok(
            "F224 approval widens a once binding to the role",
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
               decided_by = 'owner', scope = 'role' WHERE approval_id = 'f224-b2'",
        ),
        refused(
            "F224 decided_by is final on an approved binding",
            "an approval decision is final",
            "UPDATE model_approval_bindings SET decided_by = 'mallory' WHERE approval_id = 'f224-b1'",
        ),
        ok(
            "F224 using the approved binding",
            "UPDATE model_approval_bindings SET state = 'used', used_at_ms = 3 WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 scope change on a used binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET scope = 'role' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 decided_by change on a used binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET decided_by = 'mallory' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 decided_at change on a used binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET decided_at_ms = 9 WHERE approval_id = 'f224-b1'",
        ),
        ok(
            "F224 a binding to deny",
            &requester_binding_row("f224-b4", "m3", "a3", "once"),
        ),
        ok(
            "F224 denying the binding",
            "UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = 2,
               decided_by = 'owner' WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 scope change on a denied binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET scope = 'mission' WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 decided_by change on a denied binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET decided_by = 'mallory' WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 decided_at change on a denied binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET decided_at_ms = 9 WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 deleting a used binding",
            "model_approval_bindings rows are never deleted",
            "DELETE FROM model_approval_bindings WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 deleting a denied binding",
            "model_approval_bindings rows are never deleted",
            "DELETE FROM model_approval_bindings WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 an unknown grant scope",
            "model_approval_grants_scope",
            &approval_grant_row("f224-g-badscope", "galaxy", "NULL"),
        ),
        refused(
            "F224 a mission grant needs a mission",
            "model_approval_grants_mission",
            &approval_grant_row("f224-g-null", "mission", "NULL"),
        ),
        refused(
            "F224 a mission grant needs a non-empty mission",
            "model_approval_grants_mission_id",
            &approval_grant_row("f224-g-empty", "mission", "''"),
        ),
        refused(
            "F224 a role grant refuses a mission",
            "model_approval_grants_mission",
            &approval_grant_row("f224-g-rolem", "role", "'m-f224'"),
        ),
        ok(
            "F224 a mission grant",
            &approval_grant_row("f224-g1", "mission", "'m-f224'"),
        ),
        ok(
            "F224 a role grant",
            &approval_grant_row("f224-g2", "role", "NULL"),
        ),
        refused(
            "F224 an active duplicate mission grant",
            "model_approval_grants rows are never replaced",
            &approval_grant_row("f224-g3", "mission", "'m-f224'"),
        ),
        refused(
            "F224 an active duplicate role grant",
            "model_approval_grants rows are never replaced",
            &approval_grant_row("f224-g4", "role", "NULL"),
        ),
        refused(
            "F224 a duplicate grant id",
            "model_approval_grants rows are never replaced",
            &approval_grant_row("f224-g1", "mission", "'m-other'"),
        ),
        refused(
            "F224 a grant inserted revoked",
            "a model approval grant starts active",
            "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
               selected_model, reasoning_effort, account_id, account_generation, policy_revision,
               granted_by, granted_at_ms, revoked_at_ms, revoked_by)
             VALUES ('f224-g-revoked', 'role', NULL, 'f224-grant-role-r', 'f224/grant-r', 'f224-model',
                     'high', 'f224-acct', 1, 1, 'owner', 1, 2, 'owner')",
        ),
        refused(
            "F224 a grant binding field is immutable",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET account_generation = 2 WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 a grant role is immutable",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET role = 'f224-other' WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 a grant mission is immutable",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET mission_id = 'm-other' WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 revocation needs its revoker",
            "model_approval_grants_revoker",
            "UPDATE model_approval_grants SET revoked_at_ms = 2 WHERE grant_id = 'f224-g1'",
        ),
        ok(
            "F224 revoking the mission grant",
            "UPDATE model_approval_grants SET revoked_at_ms = 2, revoked_by = 'owner'
             WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 reviving a revoked grant",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET revoked_at_ms = NULL, revoked_by = NULL
             WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 mutating a revoked grant",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET revoked_at_ms = 3 WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 mutating a revoked grant's binding",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET account_id = 'f224-acct2' WHERE grant_id = 'f224-g1'",
        ),
        ok(
            "F224 re-granting after revocation",
            &approval_grant_row("f224-g5", "mission", "'m-f224'"),
        ),
        refused(
            "F224 deleting a mission grant",
            "model_approval_grants rows are never deleted",
            "DELETE FROM model_approval_grants WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 deleting a role grant",
            "model_approval_grants rows are never deleted",
            "DELETE FROM model_approval_grants WHERE grant_id = 'f224-g2'",
        ),
        // F292: local homes pin once and a re-pin must bump the generation.
        ok(
            "F292 an unpinned local account",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES ('f292-local', 'codex', 'f292-local-acct', 'local', 0, 0, 'local_harness',
                     '/s/f292', 1, 1)",
        ),
        ok(
            "F292 initial home pin without a bump",
            "UPDATE account_sources SET home_dev = 10, home_ino = 20,
               home_chain_pins = '[[1,2],[10,20]]' WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 re-pinning home_ino without a bump",
            "an account binding change must bump its generation",
            "UPDATE account_sources SET home_ino = 21 WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 re-pinning chain pins without a bump",
            "an account binding change must bump its generation",
            "UPDATE account_sources SET home_chain_pins = '[]' WHERE account_id = 'f292-local'",
        ),
        ok(
            "F292 re-pinning home_ino with a bump",
            "UPDATE account_sources SET home_dev = 10, home_ino = 21,
               home_chain_pins = '[[1,2],[10,21]]', generation = 2 WHERE account_id = 'f292-local'",
        ),
        ok(
            "F292 re-pinning chain pins with a bump",
            "UPDATE account_sources SET home_dev = 10, home_ino = 22,
               home_chain_pins = '[[1,2],[10,22]]', generation = 3
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 unpinning a local home",
            "a pinned local account home is never unpinned",
            "UPDATE account_sources SET home_dev = NULL, home_ino = NULL, generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 unpinning local chain pins",
            "a pinned local account home is never unpinned",
            "UPDATE account_sources SET home_chain_pins = NULL, generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 unpaired home_dev update",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 11, home_ino = NULL, generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 non-array home_chain_pins",
            "account_sources_home_chain_pins",
            "UPDATE account_sources SET home_chain_pins = '{}', generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 BLOB home_chain_pins",
            "account_sources_home_chain_pins",
            "UPDATE account_sources SET home_chain_pins = CAST('[]' AS BLOB), generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 unpaired home_dev insertion",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, home_dev, created_at_ms, updated_at_ms)
             VALUES ('f292-unpaired', 'codex', 'f292-unpaired-acct', 'local', 0, 0, 'local_harness',
                     '/s/unpaired', 1, 1, 1)",
        ),
        ok(
            "F292 a local account inserted pinned",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, home_dev, home_ino, home_chain_pins,
               created_at_ms, updated_at_ms)
             VALUES ('f292-pinned', 'codex', 'f292-pinned-acct', 'local', 0, 0, 'local_harness',
                     '/s/pinned', 10, 20, '[[1,2],[10,20]]', 1, 1)",
        ),
        ok(
            "F292 a non-local account for pin checks",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f292-custom', 'claude', 'f292-custom-acct', 'custom', 0, 0, 'none',
                     'https://f292.test', 'vault:f292', 1, 1)",
        ),
        refused(
            "F292 pinning a non-local account",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 1, home_ino = 2 WHERE account_id = 'f292-custom'",
        ),
        // F401: complete pins with a non-empty integer pair chain whose leaf matches the home.
        refused(
            "F401 partial pin with dev and ino but no chain",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, home_dev, home_ino, created_at_ms, updated_at_ms)
             VALUES ('f401-partial', 'codex', 'f401-partial', 'local', 0, 0, 'local_harness',
                     '/s/partial', 10, 20, 1, 1)",
        ),
        refused(
            "F401 partial pin with chain but no dev or ino",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, home_chain_pins, created_at_ms, updated_at_ms)
             VALUES ('f401-chain-only', 'codex', 'f401-chain-only', 'local', 0, 0, 'local_harness',
                     '/s/chain-only', '[[1,2],[10,20]]', 1, 1)",
        ),
        refused(
            "F401 empty chain pin",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 10, home_ino = 20, home_chain_pins = '[]',
               generation = 5 WHERE account_id = 'f292-local'",
        ),
        refused(
            "F401 malformed chain element pin",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 1, home_ino = 2, home_chain_pins = '[[1,\"2\"]]',
               generation = 5 WHERE account_id = 'f292-local'",
        ),
        refused(
            "F401 chain leaf mismatch pin",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 10, home_ino = 20,
               home_chain_pins = '[[1,2],[99,99]]', generation = 5 WHERE account_id = 'f292-local'",
        ),
        // F397: implicit rowids are never replaced, nonpositive or rewritten.
        ok(
            "F397 a design row for rowid checks",
            "INSERT INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
               artifact_ref, content_digest, gate_state, created_at_ms)
             VALUES (50, 'f397-plan', 'f397-node', 1, 'external_fig', 'figma://f397', 'd', 'pending', 1)",
        ),
        refused(
            "F397 REPLACE colliding with an existing design rowid",
            "design_approvals rows are never replaced",
            "INSERT OR REPLACE INTO design_approvals (rowid, plan_id, node_id, revision,
               artifact_kind, artifact_ref, content_digest, gate_state, created_at_ms)
             VALUES (50, 'f397-plan', 'f397-other', 1, 'external_fig', 'figma://f397', 'd', 'pending', 1)",
        ),
        refused(
            "F397 rewriting a design rowid",
            "design_approvals rowid is immutable",
            "UPDATE design_approvals SET rowid = 99 WHERE node_id = 'f397-node'",
        ),
        refused(
            "F397 nonpositive design rowid",
            "design_approvals rowid -1 is reserved",
            "INSERT INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
               artifact_ref, content_digest, gate_state, created_at_ms)
             VALUES (-1, 'f397-plan', 'f397-neg', 1, 'external_fig', 'figma://f397', 'd', 'pending', 1)",
        ),
        // F255(3): a plain host[:port] authority.
        refused(
            "F255 a secret-looking port",
            "account_sources_base_url",
            &account_row("f255-1", "custom", "none", 0, "vault:f255", "https://host:sk-ant-raw/v1"),
        ),
        refused(
            "F255 port zero",
            "account_sources_base_url",
            &account_row("f255-2", "custom", "none", 0, "vault:f255", "https://host:0/v1"),
        ),
        refused(
            "F255 a leading-zero port",
            "account_sources_base_url",
            &account_row("f255-3", "custom", "none", 0, "vault:f255", "https://host:08080/v1"),
        ),
        refused(
            "F399 a bracketed host of only colons",
            "account_sources_base_url",
            &account_row("f399-1", "custom", "none", 0, "vault:f399", "https://[:::]"),
        ),
        refused(
            "F399 two compressed groups",
            "account_sources_base_url",
            &account_row("f399-2", "custom", "none", 0, "vault:f399", "https://[1::2::3]/v1"),
        ),
        refused(
            "F399 an IPv6 host with too few groups",
            "account_sources_base_url",
            &account_row("f399-3", "custom", "none", 0, "vault:f399", "https://[1:2]/v1"),
        ),
        refused(
            "F399 an IPv6 host with too many groups",
            "account_sources_base_url",
            &account_row(
                "f399-4",
                "custom",
                "none",
                0,
                "vault:f399",
                "https://[1:2:3:4:5:6:7::8]/v1",
            ),
        ),
        refused(
            "F399 a double-dot DNS host",
            "account_sources_base_url",
            &account_row("f399-5", "custom", "none", 0, "vault:f399", "https://example..test/v1"),
        ),
        refused(
            "F399 a leading-dot DNS host",
            "account_sources_base_url",
            &account_row("f399-6", "custom", "none", 0, "vault:f399", "https://.example.test/v1"),
        ),
        ok(
            "F406 a trailing-dot DNS host",
            &account_row("f399-ok-root", "custom", "none", 0, "vault:f399", "https://example.test./v1"),
        ),
        ok(
            "F406 a trailing-dot DNS host with an explicit port",
            &account_row(
                "f399-ok-root-port",
                "custom",
                "none",
                0,
                "vault:f399",
                "https://proxy.test.:443/v1",
            ),
        ),
        refused(
            "F406 a root-only DNS host",
            "account_sources_base_url",
            &account_row("f399-11", "custom", "none", 0, "vault:f399", "https://./v1"),
        ),
        refused(
            "F406 a root-only DNS host with a port",
            "account_sources_base_url",
            &account_row("f399-12", "custom", "none", 0, "vault:f399", "https://.:443/v1"),
        ),
        refused(
            "F406 a double trailing dot DNS host",
            "account_sources_base_url",
            &account_row("f399-13", "custom", "none", 0, "vault:f399", "https://example.test../v1"),
        ),
        refused(
            "F406 a leading and trailing dot DNS host",
            "account_sources_base_url",
            &account_row("f399-14", "custom", "none", 0, "vault:f399", "https://.example.test./v1"),
        ),
        refused(
            "F399 a DNS label starting with a hyphen",
            "account_sources_base_url",
            &account_row("f399-8", "custom", "none", 0, "vault:f399", "https://-bad.test/v1"),
        ),
        refused(
            "F399 a DNS label ending with a hyphen",
            "account_sources_base_url",
            &account_row("f399-9", "custom", "none", 0, "vault:f399", "https://bad-.test/v1"),
        ),
        refused(
            "F399 a DNS label over 63 characters",
            "account_sources_base_url",
            &account_row(
                "f399-10",
                "custom",
                "none",
                0,
                "vault:f399",
                &format!("https://{}.test/v1", "a".repeat(64)),
            ),
        ),
        ok(
            "F399 an IPv6 authority with a compressed group",
            &account_row(
                "f399-ok-1",
                "custom",
                "none",
                0,
                "vault:f399",
                "https://[::1:2:3:4:5:6:7]/v1",
            ),
        ),
        ok(
            "F399 a full eight-group IPv6 authority",
            &account_row(
                "f399-ok-2",
                "custom",
                "none",
                0,
                "vault:f399",
                "https://[1:2:3:4:5:6:7:8]/v1",
            ),
        ),
        refused(
            "F255 a non-hex bracketed host",
            "account_sources_base_url",
            &account_row("f255-4", "custom", "none", 0, "vault:f255", "https://[deadbeef]/v1"),
        ),
        refused(
            "F255 whitespace in the authority",
            "account_sources_base_url",
            &account_row("f255-5", "custom", "none", 0, "vault:f255", "https://a b.test/v1"),
        ),
        refused(
            "F255 a tab in the authority",
            "account_sources_base_url",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f255-6', 'claude', 'org-1', 'custom', 0, 0, 'none',
                     'https://host' || char(9) || '.test/v1', 'vault:f255', 1, 1)",
        ),
        refused(
            "F255 a NUL in the authority",
            "account_sources_base_url",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f255-7', 'claude', 'org-1', 'custom', 0, 0, 'none',
                     'https://host' || char(0) || '.test/v1', 'vault:f255', 1, 1)",
        ),
        ok(
            "F255 an IPv6 loopback authority",
            &account_row("f255-ok", "custom", "none", 0, "vault:f255", "https://[::1]:8443/v1"),
        ),
        // F171: append-only design, browser and rotation history.
        ok(
            "F171 a pending design",
            &design_row("f171-n", "external_fig", "figma://f171", "pending"),
        ),
        refused(
            "F171 pending design cannot be waived in place",
            "a pending design moves to approved or revise only; a waiver is a new revision",
            "UPDATE design_approvals SET gate_state = 'waived', approver = 'owner',
               decided_at_ms = 2, waiver_reason = 'skip' WHERE node_id = 'f171-n'",
        ),
        refused(
            "F171 deleting a design approval",
            "design_approvals rows are never deleted",
            "DELETE FROM design_approvals WHERE node_id = 'f171-n'",
        ),
        ok(
            "F171 a browser tab binding",
            &tab_row("f171-tab", "f171-tab", "akort_tab_group", "pending"),
        ),
        refused(
            "F171 deleting a browser tab binding",
            "browser_tab_policies rows are never deleted",
            "DELETE FROM browser_tab_policies WHERE binding_id = 'f171-tab'",
        ),
        ok(
            "F171 a pending rotation attempt",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               reason, outcome, started_at_ms)
             VALUES ('f171-rot', 'agent', 'claude', 'a1', 'cooldown', 'pending', 1)",
        ),
        refused(
            "F171 a switched rotation attempt needs a target",
            "a switched rotation attempt names a non-empty target account",
            "UPDATE rotation_attempts SET outcome = 'switched', finished_at_ms = 2
             WHERE attempt_id = 'f171-rot'",
        ),
        refused(
            "F171 deleting a rotation attempt",
            "rotation_attempts rows are never deleted",
            "DELETE FROM rotation_attempts WHERE attempt_id = 'f171-rot'",
        ),
        // F172: text keys refuse BLOBs and empty strings.
        refused(
            "F172 empty thread_read_grants grant_id",
            "thread_read_grants keys are non-empty text",
            &grant_row("''", "agent", "f172-empty"),
        ),
        refused(
            "F172 BLOB thread_read_grants grant_id",
            "thread_read_grants keys are non-empty text",
            &grant_row("X'6731'", "agent", "f172-blob"),
        ),
        refused(
            "F172 empty account_sources account_id",
            "account_sources keys are non-empty text",
            &account_row("", "custom", "none", 0, "vault:pk", "https://f172.test"),
        ),
        refused(
            "F172 BLOB account_sources account_id",
            "account_sources keys are non-empty text",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES (X'6731', 'claude', 'f172-blob-acct', 'custom', 0, 0, 'none',
                     'https://f172.test', 'vault:pk', 1, 1)",
        ),
        refused(
            "F172 empty model_approval_policies role",
            "model_approval_policies keys are non-empty text",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('', 'f172-model', 1, 20, 1, 1)",
        ),
        refused(
            "F172 BLOB model_approval_policies role",
            "model_approval_policies keys are non-empty text",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES (X'72', 'f172-model-b', 1, 20, 1, 1)",
        ),
        refused(
            "F172 empty model_approval_policies model",
            "model_approval_policies keys are non-empty text",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('f172-role', '', 1, 20, 1, 1)",
        ),
        refused(
            "F172 BLOB model_approval_policies model",
            "model_approval_policies keys are non-empty text",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('f172-role-b', X'6d', 1, 20, 1, 1)",
        ),
        refused(
            "F172 empty model_approval_bindings approval_id",
            "model_approval_bindings keys are non-empty text",
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
             VALUES ('', 'f172-b-role', 'f172/route', 'f172-model', 'high', 'f172-acct', 1, 1,
                     'pending', 1)",
        ),
        refused(
            "F172 BLOB model_approval_bindings approval_id",
            "model_approval_bindings keys are non-empty text",
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
             VALUES (X'62', 'f172-b-role-b', 'f172/route-b', 'f172-model', 'high', 'f172-acct', 1, 1,
                     'pending', 1)",
        ),
        refused(
            "F172 empty model_approval_grants grant_id",
            "model_approval_grants_text",
            "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
               selected_model, reasoning_effort, account_id, account_generation, policy_revision,
               granted_by, granted_at_ms)
             VALUES ('', 'role', NULL, 'f172-g-role', 'f172/grant', 'f172-model', 'high', 'f172-acct',
                     1, 1, 'owner', 1)",
        ),
        refused(
            "F172 BLOB model_approval_grants grant_id",
            "model_approval_grants_text",
            "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
               selected_model, reasoning_effort, account_id, account_generation, policy_revision,
               granted_by, granted_at_ms)
             VALUES (X'6731', 'role', NULL, 'f172-g-role-b', 'f172/grant', 'f172-model', 'high',
                     'f172-acct', 1, 1, 'owner', 1)",
        ),
        refused(
            "F172 empty update_activations update_id",
            "update_activations keys are non-empty text",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('', 1)",
        ),
        refused(
            "F172 BLOB update_activations update_id",
            "update_activations keys are non-empty text",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES (X'7532', 1)",
        ),
        ok(
            "F172 an activation for update_resume_list",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('f172-act', 1)",
        ),
        refused(
            "F172 empty update_resume_list update_id",
            "update_resume_list keys are non-empty text",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             VALUES ('', 'f172-agent', 1)",
        ),
        refused(
            "F172 BLOB update_resume_list update_id",
            "update_resume_list keys are non-empty text",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             VALUES (X'75', 'f172-agent-b', 1)",
        ),
        refused(
            "F172 empty update_resume_list agent_id",
            "update_resume_list keys are non-empty text",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             VALUES ('f172-act', '', 1)",
        ),
        refused(
            "F172 BLOB update_resume_list agent_id",
            "update_resume_list keys are non-empty text",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             VALUES ('f172-act', X'61', 1)",
        ),
        refused(
            "F172 empty rotation_attempts attempt_id",
            "rotation_attempts keys are non-empty text",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               reason, outcome, started_at_ms)
             VALUES ('', 'f172-agent', 'claude', 'a1', 'cooldown', 'pending', 1)",
        ),
        refused(
            "F172 BLOB rotation_attempts attempt_id",
            "rotation_attempts keys are non-empty text",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               reason, outcome, started_at_ms)
             VALUES (X'7239', 'f172-agent', 'claude', 'a1', 'cooldown', 'pending', 1)",
        ),
        refused(
            "F172 empty import_sessions import_id",
            "import_sessions keys are non-empty text",
            &import_row("", "repo", "previewed"),
        ),
        refused(
            "F172 BLOB import_sessions import_id",
            "import_sessions keys are non-empty text",
            "INSERT INTO import_sessions (import_id, actor, source_kind, source_path, state,
               created_at_ms, updated_at_ms) VALUES (X'69', 'owner', 'repo', '/r', 'previewed', 1, 1)",
        ),
        refused(
            "F172 empty design_approvals plan_id",
            "design_approvals keys and approver are non-empty text",
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES ('', 'f172-node', 1, 'external_fig', 'figma://f172', 'd', 'pending', 1)",
        ),
        refused(
            "F172 BLOB design_approvals plan_id",
            "design_approvals keys and approver are non-empty text",
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES (X'70', 'f172-node-b', 1, 'external_fig', 'figma://f172', 'd', 'pending', 1)",
        ),
        refused(
            "F172 empty design_approvals node_id",
            "design_approvals keys and approver are non-empty text",
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES ('f172-plan', '', 1, 'external_fig', 'figma://f172', 'd', 'pending', 1)",
        ),
        refused(
            "F172 BLOB design_approvals node_id",
            "design_approvals keys and approver are non-empty text",
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES ('f172-plan', X'6e', 1, 'external_fig', 'figma://f172', 'd', 'pending', 1)",
        ),
        refused(
            "F172 empty browser_tab_policies binding_id",
            "browser_tab_policies keys are non-empty text",
            "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
               frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
             VALUES ('', 'agent', 'm', 'prof', 'f172-tab', '0', 'doc', 'https://a.test',
                     'akort_tab_group', 'pending', 1)",
        ),
        refused(
            "F172 BLOB browser_tab_policies binding_id",
            "browser_tab_policies keys are non-empty text",
            "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
               frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
             VALUES (X'6239', 'agent', 'm', 'prof', 'f172-tab-b', '0', 'doc', 'https://a.test',
                     'akort_tab_group', 'pending', 1)",
        ),
        refused(
            "F172 empty lane_completion_witnesses plan_id",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("''", "'f172-node'", 1, "'[]'"),
        ),
        refused(
            "F172 BLOB lane_completion_witnesses plan_id",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("X'70'", "'f172-node'", 1, "'[]'"),
        ),
        refused(
            "F172 empty lane_completion_witnesses node_id",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("'f172-plan'", "''", 1, "'[]'"),
        ),
        refused(
            "F172 BLOB lane_completion_witnesses node_id",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("'f172-plan'", "X'6e'", 1, "'[]'"),
        ),
        refused(
            "F172 BLOB lane_completion_witnesses test_ids",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("'f172-plan'", "'f172-node'", 1, "CAST('[\"t\"]' AS BLOB)"),
        ),
        refused(
            "F172 jsonb lane_completion_witnesses test_ids",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("'f172-plan'", "'f172-node-b'", 1, "jsonb('[\"t\"]')"),
        ),
    ];
    let utf8_128 = "é".repeat(128);
    let utf8_129 = "é".repeat(129);
    cases.push(ok(
        "F172 128 two-byte provider_account_id characters fit 256 bytes",
        &format!(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f172-mb128', 'claude', '{utf8_128}', 'custom', 0, 0, 'none',
                     'https://f172.test', 'vault:pk', 1, 1)"
        ),
    ));
    cases.push(refused(
        "F172 129 two-byte provider_account_id characters exceed 256 bytes",
        "account_sources_provider_account_id",
        &format!(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f172-mb129', 'claude', '{utf8_129}', 'custom', 0, 0, 'none',
                     'https://f172.test', 'vault:pk', 1, 1)"
        ),
    ));
    let waived_512 = "é".repeat(512);
    let waived_513 = "é".repeat(513);
    cases.push(ok(
        "F172 512 two-byte waiver_reason characters fit 1024 bytes",
        &format!(
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver,
               decided_at_ms, waiver_reason, created_at_ms)
             VALUES ('f172-mb', 'f172-w512', 1, 'waived', 'owner', 1, '{waived_512}', 1)"
        ),
    ));
    cases.push(refused(
        "F172 513 two-byte waiver_reason characters exceed 1024 bytes",
        "waiver_reason IS NULL OR length(CAST(waiver_reason AS BLOB)) BETWEEN 1 AND 1024",
        &format!(
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver,
               decided_at_ms, waiver_reason, created_at_ms)
             VALUES ('f172-mb', 'f172-w513', 1, 'waived', 'owner', 1, '{waived_513}', 1)"
        ),
    ));
    // F410: epochs and revisions are integers, never REAL or text.
    cases.push(refused(
        "F410 fractional account_sources generation",
        "account_sources generation must be an integer",
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, base_url, secret_ref, generation, created_at_ms, updated_at_ms)
         VALUES ('f410-gen', 'claude', 'f410-gen', 'custom', 0, 0, 'none',
                 'https://f410.test', 'vault:f410', 1.5, 1, 1)",
    ));
    cases.push(refused(
        "F410 fractional model_approval_policies policy_revision",
        "model_approval_policies policy_revision must be an integer",
        "INSERT INTO model_approval_policies (role, model, require_owner_approval,
           min_remaining_quota_pct, policy_revision, updated_at_ms)
         VALUES ('f410-role', 'f410-model', 1, 20, 1.5, 1)",
    ));
    cases.push(refused(
        "F410 fractional model_approval_grants account_generation",
        "CHECK constraint failed: typeof(account_generation) = 'integer'",
        "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
           selected_model, reasoning_effort, account_id, account_generation, policy_revision,
           granted_by, granted_at_ms)
         VALUES ('f410-grant', 'role', NULL, 'f410-role', 'f410/grant', 'f410-model', 'high',
                 'f410-acct', 1.5, 1, 'owner', 1)",
    ));
    cases
}
