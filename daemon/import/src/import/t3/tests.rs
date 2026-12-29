// SPDX-License-Identifier: AGPL-3.0-only

pub(super) mod logs;
mod settings;
mod sqlite;

use std::fs;
use std::path::Path;

use crate::harness::session_store::test_support::TempDir;
use crate::import::add_t3_lookup_indexes;
use crate::import::snapshots::{T3_DB, load_snapshot_threads_turns, scan};
use crate::import::source::SourceKind;

pub(in crate::import) fn t3_db(path: &Path, sql: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(sql).unwrap();
    add_t3_lookup_indexes(&conn).unwrap();
}

const T3_BASE: &str = "CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY);
        CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT,
          text TEXT, created_at TEXT);
        CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT,
          role TEXT, streaming INTEGER, created_at TEXT, payload_json TEXT);
        CREATE INDEX idx_projection_thread_messages_thread_created_id
          ON projection_thread_messages(thread_id, created_at, message_id);
        CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
          ON orchestration_v2_projection_messages(thread_id, created_at, message_id);";

#[test]
fn t3_preview_and_commit_loader_handle_malformed_and_bounded_turns() {
    let state = TempDir::new("snap-t3-state");
    let source = TempDir::new("snap-t3-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let db = root.join(T3_DB);
    t3_db(
        &db,
        &format!(
            "{T3_BASE}
                INSERT INTO projection_threads VALUES ('big'), ('bad'), ('ok'), ('sys'), ('empty');
                WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 40)
                  INSERT INTO projection_thread_messages SELECT 'b' || i, 'big', 'user', 'q' || i, printf('%06d', i) FROM n;
                INSERT INTO projection_thread_messages VALUES ('s1', 'sys', 'system', 'tool output', '1');
                INSERT INTO projection_thread_messages VALUES ('s2', 'sys', 'user', 'kept', '2');
                INSERT INTO orchestration_v2_projection_messages VALUES
                  ('x1', 'bad', 'user', 0, '1', 'not json'),
                  ('x2', 'ok', 'user', 0, '1', '{{\"text\":\"fine\"}}'),
                  ('x3', 'ok', 'assistant', 1, '2', '{{\"text\":\"still streaming\"}}');"
        ),
    );
    let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
    let plan = scanned.migration.expect("migration plan");
    let ids: Vec<&str> = plan.threads.iter().map(|t| t.thread_id.as_str()).collect();
    assert!(!ids.contains(&"empty"), "0-message threads are skipped");
    assert!(ids.contains(&"big") && ids.contains(&"ok") && ids.contains(&"sys"));

    let loaded = load_snapshot_threads_turns(
        SourceKind::T3Code,
        &root,
        &state.0,
        &[
            "thread:big".into(),
            "thread:ok".into(),
            "thread:sys".into(),
            "thread:bad".into(),
        ],
        10,
    )
    .unwrap();
    assert_eq!(loaded["thread:big"].turns.len(), 10);
    assert_eq!(loaded["thread:big"].truncated_earlier, 31);
    assert_eq!(loaded["thread:big"].turns[0].text, "q31");
    assert_eq!(loaded["thread:big"].turns[9].text, "q40");
    assert_eq!(loaded["thread:ok"].turns.len(), 1);
    assert_eq!(loaded["thread:ok"].turns[0].text, "fine");
    assert_eq!(loaded["thread:sys"].turns.len(), 1);
    assert_eq!(loaded["thread:sys"].turns[0].text, "kept");
    assert!(loaded["thread:bad"].turns.is_empty());
}

#[test]
fn t3_subagents_archived_and_deleted_threads_are_excluded() {
    let state = TempDir::new("snap-sub-state");
    let source = TempDir::new("snap-sub-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let db = root.join(T3_DB);
    t3_db(
        &db,
        "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT,
                default_model_selection_json TEXT, deleted_at TEXT, archived_at TEXT
             );
             CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, default_provider TEXT,
                active_provider_thread_id TEXT, created_at TEXT, updated_at TEXT,
                archived_at TEXT, deleted_at TEXT, payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_subagents (
                subagent_id TEXT PRIMARY KEY, thread_id TEXT, child_thread_id TEXT
             );
             CREATE TABLE orchestration_v2_projection_provider_threads (
                provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, provider TEXT,
                driver TEXT, provider_instance_id TEXT, payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_messages (
                message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT,
                streaming INTEGER, created_at TEXT, payload_json TEXT
             );
             INSERT INTO projection_projects VALUES
               ('p-active', 'Akort', '/projects/akort', '{\"model\":\"claude-opus-4-6\"}', NULL, NULL),
               ('p-deleted', 'Old', '/projects/old', NULL, '2026-01-01', NULL),
               ('p-arch', 'Arch', '/projects/arch', NULL, NULL, '2026-01-02');
             INSERT INTO orchestration_v2_projection_threads VALUES
               ('t-top', 'p-active', 'Top Thread', 'claudeAgent', 'pt-1', '2026-01-01', '2026-01-05', NULL, NULL, '{\"lineage\":{}}'),
               ('t-sub-lineage', 'p-active', 'Child 1', 'claudeAgent', NULL, '2026-01-01', '2026-01-06', NULL, NULL, '{\"lineage\":{\"parentThreadId\":\"t-top\"}}'),
               ('t-sub-table', 'p-active', 'Child 2', 'claudeAgent', NULL, '2026-01-01', '2026-01-07', NULL, NULL, NULL),
               ('t-arch', 'p-active', 'Archived', 'claudeAgent', NULL, '2026-01-01', '2026-01-08', '2026-01-09', NULL, '{}'),
               ('t-del', 'p-active', 'Deleted', 'claudeAgent', NULL, '2026-01-01', '2026-01-08', NULL, '2026-01-09', '{}');
             INSERT INTO orchestration_v2_projection_subagents VALUES ('sub-1', 't-top', 't-sub-table');
             INSERT INTO orchestration_v2_projection_provider_threads VALUES
               ('pt-1', 't-top', 'claudeAgent', 'claude', 'inst-1', '{\"nativeThreadRef\":{\"nativeId\":\"sess-abc\"}}');
             INSERT INTO orchestration_v2_projection_messages VALUES
               ('m1', 't-top', 'user', 0, '2026-01-01', '{\"text\":\"hello top\"}'),
               ('m2', 't-sub-lineage', 'user', 0, '2026-01-01', '{\"text\":\"child 1\"}'),
               ('m3', 't-sub-table', 'user', 0, '2026-01-01', '{\"text\":\"child 2\"}'),
               ('m4', 't-arch', 'user', 0, '2026-01-01', '{\"text\":\"arch\"}'),
               ('m5', 't-del', 'user', 0, '2026-01-01', '{\"text\":\"del\"}');",
    );
    let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
    let plan = scanned.migration.expect("plan");
    assert_eq!(plan.projects.len(), 1);
    assert_eq!(plan.projects[0].project_key, "p-active");
    assert_eq!(
        plan.projects[0].default_model.as_deref(),
        Some("claude-opus-4-6")
    );
    assert_eq!(plan.threads.len(), 1);
    let thread = &plan.threads[0];
    assert_eq!(thread.thread_id, "t-top");
    assert_eq!(thread.source_path, "thread:t-top");
    assert_eq!(thread.provider.as_deref(), Some("claude"));
    assert_eq!(thread.native_session_id.as_deref(), Some("sess-abc"));
    assert_eq!(thread.message_count, 1);
}

#[test]
fn t3_preview_skips_threads_with_only_system_or_streaming_messages() {
    let state = TempDir::new("snap-sys-only-state");
    let source = TempDir::new("snap-sys-only-src");
    let root = fs::canonicalize(&source.0).unwrap();
    t3_db(
        &root.join(T3_DB),
        &format!(
            "{T3_BASE}
                 INSERT INTO projection_threads VALUES ('only-sys'), ('only-stream'), ('real');
                 INSERT INTO projection_thread_messages VALUES ('m1', 'only-sys', 'system', 'sys only', '1');
                 INSERT INTO orchestration_v2_projection_messages VALUES
                   ('m2', 'only-stream', 'assistant', 1, '1', '{{\"text\":\"in flight\"}}'),
                   ('m3', 'real', 'user', 0, '1', '{{\"text\":\"visible\"}}');"
        ),
    );
    let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
    let ids: Vec<String> = scanned
        .migration
        .unwrap()
        .threads
        .into_iter()
        .map(|t| t.thread_id)
        .collect();
    assert_eq!(ids, vec!["real"]);
}
