// SPDX-License-Identifier: AGPL-3.0-only
//! The classes, and the one of every SQLite table; the tests refuse an unlisted table.

use Class::{Blocks, History, Owned, Unrelated};

pub(super) enum Class<B> {
    /// A row the import did not create that names a created id refuses the removal.
    Blocks(B),
    /// Deleted with the import, or classified row by row in another table here.
    Owned,
    /// Kept on purpose, dangling ids included.
    History,
    /// Cannot name a created id, or only below a row that already blocks.
    Unrelated,
}

/// The id columns of a table and the rows still in force.
pub(super) struct Rows {
    pub(super) columns: &'static [&'static str],
    pub(super) live: &'static str,
}

impl Rows {
    pub(super) fn query(&self, table: &str) -> String {
        let columns = self.columns.join(", ");
        format!("SELECT {columns} FROM {table} WHERE {}", self.live)
    }
}

const fn any(columns: &'static [&'static str]) -> Class<Rows> {
    live(columns, "TRUE")
}

const fn live(columns: &'static [&'static str], live: &'static str) -> Class<Rows> {
    Blocks(Rows { columns, live })
}

pub(super) const SQL_TABLES: &[(&str, Class<Rows>)] = &[
    ("account_sources", Unrelated),
    (
        "agent_tokens",
        live(&["agent_id", "mission_id"], "revoked = 0"),
    ),
    ("archived_plan_nodes", any(&["mission_id", "node_id"])),
    ("asked_messages", any(&["mission_id"])),
    (
        "browser_tab_policies",
        live(&["actor", "mission_id"], "revoked_at_ms IS NULL"),
    ),
    ("commit_dag_outcomes", History),
    ("coord_revocations_seen", Unrelated),
    ("credential_accounts", Unrelated),
    ("credential_grants", Unrelated),
    ("credential_issuances", Unrelated),
    ("credential_revocations", Unrelated),
    ("custom_role_bases", Unrelated),
    ("delta_delivery_cursors", any(&["agent_id"])),
    ("design_approvals", any(&["plan_id", "node_id"])),
    ("device_keys", Unrelated),
    ("dispatch_credentials", Unrelated),
    ("dispatch_tombstones", Unrelated),
    // Work of another host: its lane and repo ids are that host's and may equal ours by chance.
    ("dispatch_worktrees", Unrelated),
    ("effect_ledger", any(&["mission_id", "target_id"])),
    ("effect_observations", Unrelated),
    ("entities", Owned),
    ("environment", Unrelated),
    ("event_log", History),
    ("event_log_floor", Unrelated),
    ("event_log_usage", Unrelated),
    ("guardrail_events", History),
    ("handoff_packets", any(&["thread_id"])),
    ("import_sessions", History),
    ("imported_sessions", Owned),
    ("imported_threads", Owned),
    ("inference_slot_leases", History),
    ("lane_completion_witnesses", any(&["plan_id", "node_id"])),
    ("mesh_peer_pins", Unrelated),
    // The docs index outlives the project; an Umcode session id is foreign and may equal ours by chance.
    (
        "meta",
        live(
            &["key"],
            "key NOT GLOB 'docs_rev:*' AND key NOT GLOB 'docs_invalid:*'
             AND key NOT GLOB 'import.umcode_session:*'",
        ),
    ),
    (
        "model_approval_bindings",
        any(&["requester_mission_id", "requester_agent_id"]),
    ),
    (
        "model_approval_grants",
        live(&["mission_id"], "revoked_at_ms IS NULL"),
    ),
    ("model_approval_policies", Unrelated),
    ("node_pipelining", any(&["node_id"])),
    ("node_reconcile_baselines", any(&["node_id"])),
    ("node_reconcile_moves", any(&["node_id"])),
    ("node_upstreams", any(&["dependent_id", "prerequisite_id"])),
    ("outbox", live(&["target_id"], "state != 'done'")),
    ("peer_outbox", Unrelated),
    ("peer_snapshot_cache", Unrelated),
    ("plan_edge_policies", any(&["edge_id"])),
    ("pr_changes", any(&["pr_id"])),
    ("pr_hunks", any(&["pr_id"])),
    ("project_doc_bodies", History),
    ("project_doc_paths", History),
    ("project_doc_sections", History),
    ("project_docs", History),
    ("project_docs_fts", History),
    ("project_docs_fts_config", History),
    ("project_docs_fts_content", History),
    ("project_docs_fts_data", History),
    ("project_docs_fts_docsize", History),
    ("project_docs_fts_idx", History),
    ("project_repo_bindings", Owned),
    ("project_settings", Owned),
    ("project_tracked_folders", Owned),
    ("push_tokens", Unrelated),
    ("quarantine_attempts", Unrelated),
    ("read_challenges", Unrelated),
    ("read_nonce_seen", Unrelated),
    ("receipts", History),
    ("recovery_attempts", History),
    ("recovery_batches", History),
    ("recovery_leads", live(&["lead_id"], "unresolved = 1")),
    ("recovery_outcomes", History),
    ("remote_command_logs", Unrelated),
    ("remote_commands", any(&["mission_id", "lane_id"])),
    (
        "remote_dispatches",
        any(&["mission_id", "lane_id", "agent_id", "repo_id"]),
    ),
    (
        "resource_scopes",
        live(&["project_id", "agent_id"], "ended_at IS NULL"),
    ),
    ("review_telemetry", History),
    ("rotation_attempts", any(&["agent_id"])),
    ("schema_migrations", Unrelated),
    (
        "scope_ledgers",
        any(&["mission_id", "agent_id", "plan_node_id"]),
    ),
    ("session_handles", live(&["agent_id"], "state != 'closed'")),
    ("stage_nudges", any(&["agent_id"])),
    ("staged_batches", Unrelated),
    ("staged_chunks", Unrelated),
    ("state_snapshots", Owned),
    (
        "thread_read_grants",
        live(
            &["grantee_id", "target_thread_id", "target_mission_id"],
            "revoked_at_ms IS NULL",
        ),
    ),
    ("tool_output_totals", Unrelated),
    ("tool_outputs", any(&["thread_id", "item_id"])),
    ("tool_results", any(&["agent_id"])),
    ("transcript_attachments", Owned),
    // Foreign rows on a created thread are `verify::extra_transcripts`, which reads by thread index.
    ("transcript_items", Owned),
    ("transcript_refs", Owned),
    ("update_activations", Unrelated),
    (
        "update_resume_list",
        live(&["agent_id"], "resumed_at_ms IS NULL"),
    ),
    ("usage_calls", History),
    ("watcher_cursors", Unrelated),
    ("watcher_runs", Unrelated),
];
