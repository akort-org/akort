use super::wave4_case_rows::{
    Case, SHA_A, account_row, binding_row, design_row, grant_row, import_row, ok, refused, tab_row,
    witness_row,
};

pub(crate) fn wave4_cases() -> Vec<Case> {
    let a =
        |id, kind, owner, enabled, secret, url| account_row(id, kind, owner, enabled, secret, url);
    vec![
        ok("a read grant", &grant_row("'g1'", "principal", "t")),
        refused(
            "a grant inserted revoked",
            "a read grant starts active",
            "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id, target_mission_id, created_at_ms, revoked_at_ms, revoked_by) VALUES ('g5', 'owner', 'agent', 'q', 't', 'm', 1, 2, 'owner')",
        ),
        refused(
            "a second active grant for one pair",
            "thread_read_grants rows are never replaced",
            &grant_row("'g2'", "principal", "t"),
        ),
        refused(
            "an unknown grantee kind",
            "thread_read_grants_grantee_kind",
            &grant_row("'g3'", "device", "t3"),
        ),
        refused(
            "a NULL grant id",
            "NOT NULL constraint failed: thread_read_grants.grant_id",
            &grant_row("NULL", "principal", "t4"),
        ),
        refused(
            "a revocation without its revoker",
            "thread_read_grants_revoker",
            "UPDATE thread_read_grants SET revoked_at_ms = 2 WHERE grant_id = 'g1'",
        ),
        refused(
            "retargeting a grant",
            "a read grant is immutable",
            "UPDATE thread_read_grants SET target_thread_id = 'other' WHERE grant_id = 'g1'",
        ),
        refused(
            "renaming a grant",
            "a read grant is immutable",
            "UPDATE thread_read_grants SET grant_id = 'g9' WHERE grant_id = 'g1'",
        ),
        ok(
            "revoking it",
            "UPDATE thread_read_grants SET revoked_at_ms = 2, revoked_by = 'owner' WHERE grant_id = 'g1'",
        ),
        refused(
            "reviving a revoked grant",
            "a read grant is immutable",
            "UPDATE thread_read_grants SET revoked_at_ms = NULL, revoked_by = NULL WHERE grant_id = 'g1'",
        ),
        ok(
            "a local source",
            &a("a1", "local", "local_harness", 1, "keychain:a1", ""),
        ),
        refused(
            "a second enabled refresh owner for one provider account",
            "account_sources rows are never replaced",
            &a(
                "a2",
                "cliproxy",
                "cliproxy",
                1,
                "keychain:proxy",
                "https://proxy.test",
            ),
        ),
        ok(
            "the same provider account disabled behind the proxy",
            &a(
                "a2",
                "cliproxy",
                "cliproxy",
                0,
                "keychain:proxy",
                "https://proxy.test",
            ),
        ),
        refused(
            "enabling the second owner",
            "account_sources rows are never replaced",
            "UPDATE account_sources SET enabled = 1 WHERE account_id = 'a2'",
        ),
        refused(
            "an unknown source kind",
            "account_sources_source_kind",
            &a("a3", "remote", "none", 0, "vault:r", "https://r.test"),
        ),
        refused(
            "an unknown provider",
            "account_sources_provider",
            &a("a3", "custom", "none", 0, "vault:r", "https://r.test")
                .replace("'claude'", "'anthropic'"),
        ),
        refused(
            "a raw key in secret_ref",
            "account_sources_secret_ref",
            &a(
                "a4",
                "custom",
                "none",
                0,
                "sk-ant-raw",
                "https://gw.test/v1",
            ),
        ),
        refused(
            "credentials in the base url",
            "account_sources_base_url",
            &a(
                "a4",
                "custom",
                "none",
                0,
                "vault:gw",
                "https://user:pass@gw.test/v1",
            ),
        ),
        refused(
            "a non-http base url",
            "account_sources_base_url",
            &a("a4", "custom", "none", 0, "vault:gw", "file:///etc/passwd"),
        ),
        ok(
            "a custom source with a vault ref",
            &a("a4", "custom", "none", 0, "vault:gw", "https://gw.test/v1"),
        ),
        refused(
            "a local source without its isolated home",
            "account_sources_local_home",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, created_at_ms, updated_at_ms) VALUES ('a5', 'codex', 'u5', 'local', 0, 0, 'local_harness', 1, 1)",
        ),
        refused(
            "a cliproxy source refreshed by the local harness",
            "account_sources_local_owner",
            &a(
                "a6",
                "cliproxy",
                "local_harness",
                0,
                "keychain:p",
                "https://proxy.test",
            ),
        ),
        ok(
            "bumping a generation",
            "UPDATE account_sources SET generation = 2 WHERE account_id = 'a1'",
        ),
        refused(
            "a generation that goes backwards",
            "account generation never decreases",
            "UPDATE account_sources SET generation = 1 WHERE account_id = 'a1'",
        ),
        refused(
            "an endpoint change without a bump",
            "an account binding change must bump its generation",
            "UPDATE account_sources SET base_url = 'https://gw2.test/v1' WHERE account_id = 'a4'",
        ),
        refused(
            "a secret change without a bump",
            "an account binding change must bump its generation",
            "UPDATE account_sources SET secret_ref = 'vault:gw2' WHERE account_id = 'a4'",
        ),
        ok(
            "an endpoint change with a bump",
            "UPDATE account_sources SET base_url = 'https://gw2.test/v1', generation = 2 WHERE account_id = 'a4'",
        ),
        refused(
            "a query string in the base url",
            "account_sources_base_url",
            &a(
                "a7",
                "custom",
                "none",
                0,
                "vault:gw",
                "https://gw.test/v1?key=raw",
            ),
        ),
        refused(
            "a fragment in the base url",
            "account_sources_base_url",
            &a(
                "a7",
                "custom",
                "none",
                0,
                "vault:gw",
                "https://gw.test/v1#raw",
            ),
        ),
        ok(
            "a Windows drive-letter home",
            r"INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, home_path, created_at_ms, updated_at_ms) VALUES ('w1', 'codex', 'w1', 'local', 0, 1, 'local_harness', 'C:\Users\me\akort\w1', 1, 1)",
        ),
        ok(
            "a Windows UNC home",
            r"INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, home_path, created_at_ms, updated_at_ms) VALUES ('w2', 'codex', 'w2', 'local', 0, 1, 'local_harness', '\\server\share\w2', 1, 1)",
        ),
        refused(
            "an empty home",
            "account_sources_home_path",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, home_path, created_at_ms, updated_at_ms) VALUES ('w3', 'codex', 'w3', 'local', 0, 1, 'local_harness', '', 1, 1)",
        ),
        refused(
            "deleting an account",
            "accounts are disabled, never deleted",
            "DELETE FROM account_sources WHERE account_id = 'a4'",
        ),
        ok(
            "an approval policy",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval, min_remaining_quota_pct, policy_revision, updated_at_ms) VALUES ('implementer', 'gpt-6.3-astra', 1, 20, 1, 1)",
        ),
        refused(
            "a quota floor over 100%",
            "model_approval_policies_quota_pct",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval, min_remaining_quota_pct, policy_revision, updated_at_ms) VALUES ('lead', 'm', 0, 101, 1, 1)",
        ),
        refused(
            "a policy change without a bump",
            "a policy change must bump its revision",
            "UPDATE model_approval_policies SET require_owner_approval = 0 WHERE role = 'implementer'",
        ),
        ok(
            "a policy change with a bump",
            "UPDATE model_approval_policies SET require_owner_approval = 0, policy_revision = 2 WHERE role = 'implementer'",
        ),
        refused(
            "deleting a policy",
            "policies are relaxed by a revision bump, never deleted",
            "DELETE FROM model_approval_policies WHERE role = 'implementer'",
        ),
        ok("a pending binding", &binding_row("ap1", "pending")),
        refused(
            "a second live binding for the exact tuple",
            "model_approval_bindings rows are never replaced",
            &binding_row("ap2", "pending"),
        ),
        refused(
            "an unknown binding state",
            "model_approval_bindings_state",
            &format!(
                "DROP TRIGGER model_approval_bindings_insert_pending; {}",
                binding_row("ap3", "expired").replace("'high'", "'low'")
            ),
        ),
        refused(
            "a binding inserted approved",
            "an approval binding starts pending",
            &binding_row("ap3", "approved").replace("'high'", "'low'"),
        ),
        refused(
            "using a pending binding",
            "approval bindings move pending -> approved|denied -> used only",
            "UPDATE model_approval_bindings SET state = 'used', decided_at_ms = 2, decided_by = 'owner', used_at_ms = 3 WHERE approval_id = 'ap1'",
        ),
        ok(
            "approving it",
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2, decided_by = 'owner' WHERE approval_id = 'ap1'",
        ),
        ok(
            "using it",
            "UPDATE model_approval_bindings SET state = 'used', used_at_ms = 3 WHERE approval_id = 'ap1'",
        ),
        refused(
            "reusing a used binding",
            "approval bindings move pending -> approved|denied -> used only",
            "UPDATE model_approval_bindings SET state = 'approved', used_at_ms = NULL WHERE approval_id = 'ap1'",
        ),
        ok(
            "a new binding once the old one is used",
            &binding_row("ap2", "pending"),
        ),
        refused(
            "rebinding to another account generation",
            "an approval binding tuple is immutable",
            "UPDATE model_approval_bindings SET account_generation = 2 WHERE approval_id = 'ap2'",
        ),
        ok(
            "an update",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u1', 1); INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', 'agent', 1)",
        ),
        refused(
            "an activation inserted committed",
            "an activation starts uncommitted",
            "INSERT INTO update_activations (update_id, listed_at_ms, activation_committed, activation_committed_at_ms) VALUES ('u2', 1, 1, 1)",
        ),
        refused(
            "a resume entry inserted resumed",
            "a resume entry starts unresumed",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms, resumed_at_ms) VALUES ('u1', 'agent-2', 1, 2)",
        ),
        refused(
            "a NULL update id",
            "NOT NULL constraint failed: update_activations.update_id",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES (NULL, 1)",
        ),
        refused(
            "a resume entry for an unknown update",
            "FOREIGN KEY constraint failed",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u-none', 'agent', 1)",
        ),
        refused(
            "resuming before the activation commits",
            "agents resume only after the activation commits",
            "UPDATE update_resume_list SET resumed_at_ms = 2 WHERE update_id = 'u1'",
        ),
        refused(
            "a committed flag without its timestamp",
            "update_activations_committed_at",
            "UPDATE update_activations SET activation_committed = 1 WHERE update_id = 'u1'",
        ),
        ok(
            "committing the activation",
            "UPDATE update_activations SET activation_committed = 1, activation_committed_at_ms = 2 WHERE update_id = 'u1'",
        ),
        refused(
            "uncommitting it",
            "a committed activation is final",
            "UPDATE update_activations SET activation_committed = 0, activation_committed_at_ms = NULL WHERE update_id = 'u1'",
        ),
        ok(
            "resuming the agent",
            "UPDATE update_resume_list SET resumed_at_ms = 3 WHERE update_id = 'u1'",
        ),
        refused(
            "resuming it twice",
            "an agent resumes once per update",
            "UPDATE update_resume_list SET resumed_at_ms = 4 WHERE update_id = 'u1'",
        ),
        ok(
            "a rotation attempt",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id, to_account_id, reason, outcome, started_at_ms) VALUES ('r1', 'agent', 'claude', 'a1', 'a2', 'rate_limited', 'pending', 1)",
        ),
        refused(
            "an attempt inserted finished",
            "a rotation attempt starts pending",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms, finished_at_ms) VALUES ('r2', 'agent', 'claude', 'x', 'switched', 1, 2)",
        ),
        ok(
            "an attempt with no target yet",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id, reason, outcome, started_at_ms) VALUES ('r3', 'agent', 'claude', 'a1', 'cooldown', 'pending', 1)",
        ),
        ok(
            "assigning the target while switching",
            "UPDATE rotation_attempts SET to_account_id = 'a4', outcome = 'switched', finished_at_ms = 2 WHERE attempt_id = 'r3'",
        ),
        refused(
            "an unknown outcome",
            "rotation_attempts_outcome",
            "DROP TRIGGER rotation_attempts_insert_pending; INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms, finished_at_ms) VALUES ('r2', 'agent', 'claude', 'x', 'maybe', 1, 2)",
        ),
        refused(
            "a finished attempt without its end",
            "rotation_attempts_finished_at",
            "UPDATE rotation_attempts SET outcome = 'switched' WHERE attempt_id = 'r1'",
        ),
        ok(
            "finishing it",
            "UPDATE rotation_attempts SET outcome = 'switched', finished_at_ms = 2 WHERE attempt_id = 'r1'",
        ),
        refused(
            "retargeting a pending attempt",
            "a rotation attempt is immutable once finished",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, to_account_id, reason, outcome, started_at_ms) VALUES ('r4', 'agent', 'claude', 'a1', 'x', 'pending', 1); UPDATE rotation_attempts SET to_account_id = 'a4' WHERE attempt_id = 'r4'",
        ),
        refused(
            "reopening a finished attempt",
            "a rotation attempt is immutable once finished",
            "UPDATE rotation_attempts SET outcome = 'pending', finished_at_ms = NULL WHERE attempt_id = 'r1'",
        ),
        ok("an import preview", &import_row("i1", "repo", "previewed")),
        refused(
            "an unknown import state",
            "import_sessions_state",
            &format!(
                "DROP TRIGGER import_sessions_insert_previewed; {}",
                import_row("i2", "repo", "imported")
            ),
        ),
        refused(
            "an import inserted committed",
            "an import starts previewed",
            &import_row("i2", "repo", "committed"),
        ),
        refused(
            "an unknown import source",
            "import_sessions_source_kind",
            &import_row("i2", "tarball", "previewed"),
        ),
        refused(
            "committing an unstaged import",
            "import sessions move previewed -> staged -> committed -> removed",
            "UPDATE import_sessions SET state = 'committed' WHERE import_id = 'i1'",
        ),
        refused(
            "moving an import to another path",
            "an import identity is immutable",
            "UPDATE import_sessions SET source_path = '/other' WHERE import_id = 'i1'",
        ),
        ok(
            "staging",
            "UPDATE import_sessions SET state = 'staged' WHERE import_id = 'i1'",
        ),
        ok(
            "committing",
            "UPDATE import_sessions SET state = 'committed' WHERE import_id = 'i1'",
        ),
        refused(
            "cancelling a committed import",
            "import sessions move previewed -> staged -> committed -> removed",
            "UPDATE import_sessions SET state = 'cancelled' WHERE import_id = 'i1'",
        ),
        ok(
            "removing it",
            "UPDATE import_sessions SET state = 'removed' WHERE import_id = 'i1'",
        ),
        refused(
            "reviving a removed import",
            "import sessions move previewed -> staged -> committed -> removed",
            "UPDATE import_sessions SET state = 'staged' WHERE import_id = 'i1'",
        ),
        ok(
            "a pending design",
            &design_row("n", "akort_design", "ui/home.akd", "pending"),
        ),
        ok(
            "a pending .akdesign design",
            &design_row("akdesign", "akort_design", "ui/home.akdesign", "pending"),
        ),
        ok(
            "a pending .fig design at the repository root",
            &design_row("fig", "akort_design", "home.fig", "pending"),
        ),
        refused(
            "a native design under another extension",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", "ui/home.json", "pending"),
        ),
        refused(
            "a native design under the retired extension",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", "ui/home.akort.design.json", "pending"),
        ),
        refused(
            "a native design under an upper-case extension",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", "ui/home.AKD", "pending"),
        ),
        refused(
            "a .akd design without a file stem",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", "ui/.akd", "pending"),
        ),
        refused(
            "a bare .akd design path",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", ".akd", "pending"),
        ),
        refused(
            "a .akdesign design without a file stem",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", "ui/.akdesign", "pending"),
        ),
        refused(
            "a bare .akdesign design path",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", ".akdesign", "pending"),
        ),
        refused(
            "a .fig design without a file stem",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", "ui/.fig", "pending"),
        ),
        refused(
            "a bare .fig design path",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", ".fig", "pending"),
        ),
        refused(
            "an unknown artifact kind",
            "design_approvals_artifact_kind",
            &design_row("n2", "sketch", "ui/home.sketch", "pending"),
        ),
        refused(
            "a design inserted approved",
            "a design revision starts pending or waived",
            &design_row("n2", "external_fig", "figma://f", "approved"),
        ),
        refused(
            "an over-long design digest",
            "design_approvals_digest_len",
            &design_row("n2", "external_fig", "figma://f", "pending")
                .replace("'d'", "substr(hex(zeroblob(129)), 1, 129)"),
        ),
        refused(
            "an unknown gate state",
            "design_approvals_gate_state",
            &format!(
                "DROP TRIGGER design_approvals_insert_initial; {}",
                design_row("n2", "external_fig", "figma://f", "skipped")
            ),
        ),
        refused(
            "an approval without an approver",
            "design_approvals_approver",
            "UPDATE design_approvals SET gate_state = 'approved', decided_at_ms = 2 WHERE node_id = 'n'",
        ),
        refused(
            "swapping a pending artifact",
            "a design revision is immutable",
            "UPDATE design_approvals SET content_digest = 'd2' WHERE node_id = 'n'",
        ),
        refused(
            "moving a design to another node",
            "a design revision is immutable",
            "UPDATE design_approvals SET node_id = 'n9' WHERE node_id = 'n'",
        ),
        ok(
            "approving",
            "UPDATE design_approvals SET gate_state = 'approved', approver = 'owner', decided_at_ms = 2 WHERE node_id = 'n'",
        ),
        refused(
            "reopening an approved design",
            "a design gate decision is final",
            "UPDATE design_approvals SET gate_state = 'pending', approver = NULL, decided_at_ms = NULL WHERE node_id = 'n'",
        ),
        refused(
            "a waiver without a reason",
            "design_approvals_waiver",
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver, decided_at_ms, created_at_ms) VALUES ('p', 'w', 1, 'waived', 'owner', 1, 1)",
        ),
        ok(
            "a waiver with a reason and no artifact",
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver, decided_at_ms, waiver_reason, created_at_ms) VALUES ('p', 'w', 1, 'waived', 'owner', 1, 'backend only', 1)",
        ),
        refused(
            "a pending gate without an artifact",
            "design_approvals_needs_artifact",
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, created_at_ms) VALUES ('p', 'x', 1, 'pending', 1)",
        ),
        ok(
            "a tab binding",
            &tab_row("b1", "7", "akort_tab_group", "pending"),
        ),
        refused(
            "a duplicate active binding",
            "browser_tab_policies rows are never replaced",
            &tab_row("b2", "7", "akort_tab_group", "pending"),
        ),
        refused(
            "an unattached tab",
            "browser_tab_policies_attachment",
            &tab_row("b3", "8", "any_tab", "not_required"),
        ),
        refused(
            "a binding inserted approved",
            "a browser binding starts live and undecided",
            &tab_row("b3", "8", "user_attached", "approved"),
        ),
        refused(
            "a binding inserted revoked",
            "a browser binding starts live and undecided",
            &tab_row("b3", "8", "user_attached", "pending")
                .replace("created_at_ms)", "created_at_ms, revoked_at_ms)")
                .replace("'pending', 1)", "'pending', 1, 2)"),
        ),
        refused(
            "an unknown approval state",
            "browser_tab_policies_approval",
            &format!(
                "DROP TRIGGER browser_tab_policies_insert_initial; {}",
                tab_row("b3", "8", "user_attached", "granted")
            ),
        ),
        refused(
            "a NULL binding id",
            "NOT NULL constraint failed: browser_tab_policies.binding_id",
            &tab_row("b3", "8", "user_attached", "pending").replace("'b3'", "NULL"),
        ),
        refused(
            "moving a binding to another document",
            "a browser binding is immutable",
            "UPDATE browser_tab_policies SET document_id = 'doc2' WHERE binding_id = 'b1'",
        ),
        ok(
            "approving the external origin",
            "UPDATE browser_tab_policies SET external_origin_approval = 'approved' WHERE binding_id = 'b1'",
        ),
        refused(
            "flipping an approved origin back",
            "external origin approval moves pending -> approved|denied only",
            "UPDATE browser_tab_policies SET external_origin_approval = 'pending' WHERE binding_id = 'b1'",
        ),
        ok(
            "revoking the binding",
            "UPDATE browser_tab_policies SET revoked_at_ms = 2 WHERE binding_id = 'b1'",
        ),
        refused(
            "reviving a revoked binding",
            "a revoked browser binding is final",
            "UPDATE browser_tab_policies SET revoked_at_ms = NULL WHERE binding_id = 'b1'",
        ),
        ok(
            "rebinding after revocation",
            &tab_row("b2", "7", "akort_tab_group", "pending"),
        ),
        ok("a witness", &witness_row(1, "[\"t\"]", SHA_A, "'fail'")),
        refused(
            "test ids that are not a JSON array",
            "lane_completion_witnesses_test_ids",
            &witness_row(2, "t", SHA_A, "'fail'"),
        ),
        refused(
            "test ids that are not strings",
            "test_ids is a JSON array of strings",
            &witness_row(2, "[1]", SHA_A, "'fail'"),
        ),
        refused(
            "an over-long output digest",
            "lane_completion_witnesses_red_digest",
            &witness_row(2, "[]", SHA_A, "'fail'")
                .replace("'dr'", "substr(hex(zeroblob(129)), 1, 129)"),
        ),
        refused(
            "a non-hex sha",
            "lane_completion_witnesses_red_sha",
            &witness_row(2, "[]", "HEAD", "'fail'"),
        ),
        refused(
            "an over-long excerpt",
            "lane_completion_witnesses_red_excerpt",
            &witness_row(2, "[]", SHA_A, "substr(hex(zeroblob(4097)), 1, 4097)"),
        ),
        refused(
            "rewriting a witness",
            "a lane completion witness is immutable",
            "UPDATE lane_completion_witnesses SET tests_failed = 1 WHERE plan_id = 'p'",
        ),
    ]
}
