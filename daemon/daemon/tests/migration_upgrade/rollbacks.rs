use akort_daemon_kernel::storage::codec;
use rusqlite::{Connection, params};

/// Everything 0022 adds, with every compressed body back in its raw form; run it before [`ROLLBACK_0021`].
pub(crate) fn rollback_0022(conn: &Connection) {
    let tx = conn.unchecked_transaction().expect("begin");
    for table in ["transcript_items", "event_log", "state_snapshots"] {
        let encoded: Vec<i64> = tx
            .prepare(&format!("SELECT rowid FROM {table} WHERE codec <> 0"))
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("encoded rows")
            .collect::<Result<_, _>>()
            .expect("rowids");
        // The snapshot body is TEXT when raw, and its column's affinity does not convert a BLOB.
        let raw = match table {
            "state_snapshots" => "CAST(?1 AS TEXT)",
            _ => "?1",
        };
        for rowid in encoded {
            let (id, stored): (i64, Vec<u8>) = tx
                .query_row(
                    &format!("SELECT codec, body FROM {table} WHERE rowid = ?1"),
                    [rowid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("encoded row");
            let body = codec::decode(&format_args!("{table} rowid {rowid}"), id, &stored)
                .expect("a body the codec wrote");
            tx.execute(
                &format!("UPDATE {table} SET body = {raw}, codec = 0 WHERE rowid = ?2"),
                params![body.as_ref(), rowid],
            )
            .expect("raw body");
        }
    }
    tx.execute_batch(
        "UPDATE event_log_usage SET logged_bytes =
           (SELECT COALESCE(SUM(octet_length(body) + COALESCE(octet_length(scope), 0)), 0) FROM event_log);
         ALTER TABLE transcript_items DROP COLUMN codec;
         ALTER TABLE event_log DROP COLUMN codec;
         ALTER TABLE state_snapshots DROP COLUMN codec;
         DELETE FROM schema_migrations WHERE version = 22;",
    )
    .expect("0021 shape");
    tx.commit().expect("commit");
}

/// The 0008 bindings table 0021 rebuilt, with its rows.
pub(crate) const ROLLBACK_0021: &str = "
    CREATE TABLE project_repo_bindings_keep AS SELECT * FROM project_repo_bindings;
    DROP TABLE project_repo_bindings;
    CREATE TABLE project_repo_bindings (project_id TEXT PRIMARY KEY, repo_root TEXT NOT NULL CHECK (substr(repo_root,1,1) = '/'),
  updated_at TEXT NOT NULL);
    INSERT INTO project_repo_bindings SELECT * FROM project_repo_bindings_keep;
    DROP TABLE project_repo_bindings_keep;
    DELETE FROM schema_migrations WHERE version = 21;";

/// Everything 0020 adds, with its transcript rows back in `entities`; its indexes go with their tables.
pub(crate) const ROLLBACK_0020: &str = "
    INSERT INTO entities (kind, id, body, updated_cursor)
      SELECT 'transcript', id, body, updated_cursor FROM transcript_items;
    DROP TABLE event_log_floor;
    DROP TABLE event_log_usage;
    ALTER TABLE event_log DROP COLUMN committed_at_ms;
    DROP TABLE transcript_refs;
    DROP TABLE transcript_items;
    DELETE FROM schema_migrations WHERE version = 20;";

/// Everything 0019 adds; its index goes with its table.
pub(crate) const ROLLBACK_0019: &str = "
    DROP TABLE node_reconcile_moves;
    DROP TABLE node_reconcile_baselines;
    DROP TABLE node_upstreams;
    DROP TABLE node_pipelining;
    DROP TABLE plan_edge_policies;
    DELETE FROM schema_migrations WHERE version = 19;";

/// Everything 0018 adds.
pub(crate) const ROLLBACK_0018: &str = "
    DROP TABLE commit_dag_outcomes;
    DELETE FROM schema_migrations WHERE version = 18;";

/// Everything 0017 adds; its indexes go with their tables.
pub(crate) const ROLLBACK_0017: &str = "
    DROP TABLE project_tracked_folders;
    DROP TABLE project_settings;
    DELETE FROM schema_migrations WHERE version = 17;";

/// Everything 0016 adds; its indexes go with their tables.
pub(crate) const ROLLBACK_0016: &str = "
    DROP TABLE scheduled_tasks;
    DELETE FROM schema_migrations WHERE version = 16;";

/// Everything 0015 adds; its indexes go with their tables.
pub(crate) const ROLLBACK_0015: &str = "
    DROP TABLE transcript_attachments;
    DROP TABLE pr_hunks;
    DROP TABLE pr_changes;
    DROP TABLE push_tokens;
    ALTER TABLE account_sources DROP COLUMN label;
    DELETE FROM schema_migrations WHERE version = 15;";

/// Everything 0013 adds; its triggers and indexes go with their tables.
pub(crate) const ROLLBACK_0013: &str = "
    DROP VIEW account_sources_base_url_authority;
    DROP TABLE model_approval_grants;
    CREATE TABLE guardrail_events_keep AS SELECT * FROM guardrail_events;
    DROP TABLE guardrail_events;
    CREATE TABLE guardrail_events (
  event_id              TEXT PRIMARY KEY,
  mission_id            TEXT NOT NULL,
  kind                  TEXT NOT NULL CHECK (kind IN ('file_lock_conflict_prevented','exclusive_resource_queued','stale_sha_blocked','untriaged_finding_blocked')),
  plan_node_id          TEXT,
  detail                TEXT,
  occurred_at           TEXT NOT NULL
);
    INSERT INTO guardrail_events SELECT * FROM guardrail_events_keep;
    DROP TABLE guardrail_events_keep;
    CREATE INDEX guardrail_events_mission_idx ON guardrail_events (mission_id, kind);
    DELETE FROM schema_migrations WHERE version = 13;";

/// Everything 0012 adds; its triggers and indexes go with their tables.
pub(crate) const ROLLBACK_0012: &str = "
    DROP TABLE thread_read_grants;
    DROP TABLE account_sources;
    DROP TABLE model_approval_policies;
    DROP TABLE model_approval_bindings;
    DROP TABLE update_resume_list;
    DROP TABLE update_activations;
    DROP TABLE rotation_attempts;
    DROP TABLE import_sessions;
    DROP TABLE design_approvals;
    DROP TABLE browser_tab_policies;
    DROP TABLE lane_completion_witnesses;
    DELETE FROM schema_migrations WHERE version = 12;";

pub(crate) const SCHEMA: &str = "SELECT type, name, tbl_name, sql FROM sqlite_master
                      WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name";
