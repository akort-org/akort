// SPDX-License-Identifier: AGPL-3.0-only

mod sqlite;

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::harness::session_store::test_support::TempDir;
use crate::import::snapshots::{
    MigrationMcpServer, MigrationMcpTransport, REDACTED, T3_DB, load_snapshot_threads_turns, scan,
};
use crate::import::source::SourceKind;

pub(in crate::import) fn t3_db(path: &Path, sql: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(sql).unwrap();
}

const T3_BASE: &str = "CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY);
        CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT,
          text TEXT, created_at TEXT);
        CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT,
          role TEXT, streaming INTEGER, created_at TEXT, payload_json TEXT);";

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
fn t3_nested_mcp_transport_and_preferences_scrub_secrets() {
    let state = TempDir::new("snap-mcp-state");
    let source = TempDir::new("snap-mcp-src");
    let root = fs::canonicalize(&source.0).unwrap();
    t3_db(
        &root.join(T3_DB),
        &format!(
            "{T3_BASE}
                 INSERT INTO projection_threads VALUES ('t1');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '1');"
        ),
    );
    fs::write(
        root.join("settings.json"),
        serde_json::json!({
            "defaultModelSelection": {
                "instanceId": "anthropic-main",
                "model": "claude-opus-4-6",
                "options": { "reasoningEffort": "high" }
            },
            "mcpServers": {
                "local-tool": {
                    "enabled": true,
                    "transport": {
                        "type": "stdio",
                        "command": "npx",
                        "args": ["-y", "@acme/mcp", "--api-key", "supersecret", "--token=ghp_1234567890abcdef"],
                        "cwd": "/tmp",
                        "env": [
                            { "name": "NODE_ENV", "value": "production", "sensitive": false },
                            { "name": "LC_ALL", "value": "C.UTF-8", "sensitive": false },
                            { "name": "STRIPE_SECRET_KEY", "value": "sk-live-secret123456", "sensitive": true },
                            { "name": "CUSTOM_TOKEN", "value": "tok_secret123456", "sensitive": false }
                        ]
                    }
                },
                "remote-api": {
                    "enabled": false,
                    "transport": {
                        "type": "http",
                        "url": "https://user:pass123@mcp.example.com/rpc",
                        "headers": [
                            { "name": "Authorization", "value": "Bearer eyJabc.def.ghi", "sensitive": true }
                        ]
                    }
                },
                "legacy-flat": {
                    "command": "uvx",
                    "args": ["mcp-server"],
                    "env": {
                        "RUST_LOG": "info",
                        "API_KEY": "sk-secret12345678"
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
    let plan = scanned.migration.expect("plan");
    let prefs = plan.preferences.expect("preferences");
    assert_eq!(prefs.default_provider.as_deref(), Some("anthropic-main"));
    assert_eq!(prefs.default_model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(prefs.default_effort.as_deref(), Some("high"));

    let by_key: HashMap<&str, &MigrationMcpServer> = plan
        .mcp_servers
        .iter()
        .map(|s| (s.server_key.as_str(), s))
        .collect();
    match &by_key["local-tool"].transport {
        MigrationMcpTransport::Stdio {
            command,
            args,
            cwd,
            safe_env,
        } => {
            assert_eq!(command, "npx");
            assert_eq!(cwd.as_deref(), Some("/tmp"));
            assert_eq!(args[3], REDACTED);
            assert!(!args[4].contains("ghp_"));
            assert_eq!(
                safe_env.get("NODE_ENV").map(String::as_str),
                Some("production")
            );
            assert_eq!(safe_env.get("LC_ALL").map(String::as_str), Some("C.UTF-8"));
            assert!(!safe_env.contains_key("STRIPE_SECRET_KEY"));
            assert!(!safe_env.contains_key("CUSTOM_TOKEN"));
        }
        other => panic!("expected stdio, got {other:?}"),
    }
    assert!(!by_key["remote-api"].enabled_in_source);
    match &by_key["remote-api"].transport {
        MigrationMcpTransport::Http { url } => {
            assert!(!url.contains("pass123"));
            assert!(url.contains("mcp.example.com/rpc"));
        }
        other => panic!("expected http, got {other:?}"),
    }
    match &by_key["legacy-flat"].transport {
        MigrationMcpTransport::Stdio { safe_env, .. } => {
            assert_eq!(safe_env.get("RUST_LOG").map(String::as_str), Some("info"));
            assert!(!safe_env.contains_key("API_KEY"));
        }
        other => panic!("expected stdio, got {other:?}"),
    }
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
