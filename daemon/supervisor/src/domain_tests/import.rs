use std::path::Path;

use akort_daemon_mission::harness::workspace::DIR_BINDING_KIND;
use akort_daemon_workspace::docs::{REPO_BINDING_KIND, bind_repo, bound_root};
use akort_proto::v1;
use akort_proto::v1::IssueCode;

use crate::clock::ts;
use crate::daemon::{Actor, AkortDaemon, Command, DaemonConfig};
use crate::import::test_support::{
    IMPORT_PREFERENCES_META_KEY, IMPORTED_WORKSPACE_KIND, MCP_SERVERS, MISSIONS, PROJECTS,
    UNSCRUBBED_MIGRATION_REDACTED,
};
use crate::import::*;
use crate::mcp_config::{
    ExternalMcpServerConfig, MCP_SERVER_CONFIG_META_PREFIX, MCP_SERVER_GENERATION_META_PREFIX,
};
use crate::storage::{read_meta, set_meta};
use crate::test_support::TempDir;

mod removal;
mod reuse;
mod t3_code;
mod umcode_activity;
mod umcode_removal;
mod umcode_source;
mod umcode_support;
mod umcode_tree;
mod windows_roots;

#[tokio::test]
async fn the_writer_entry_never_scans_a_preview_source() {
    let state = TempDir::new("import-writer-state");
    let source = TempDir::new("import-writer-src");
    std::fs::create_dir_all(source.0.join(".git")).expect("git dir");
    let daemon = crate::domain_tests::open(DaemonConfig::new(&state.0)).expect("open daemon");
    let request = v1::PreviewImportRequest {
        source_ref: Some(v1::Ref {
            kind: "repo".into(),
            id: canonical(&source.0),
            ..Default::default()
        }),
        ..Default::default()
    };
    let decided = daemon
        .host(move |tx| <v1::PreviewImportRequest as Command>::decide(tx, &request).map(|_| ()))
        .await
        .expect("host write");
    assert_eq!(
        decided.err().and_then(|rejection| rejection.code()),
        Some(v1::IssueCode::Unsupported),
        "a preview decided without its admission scan must be refused"
    );
    daemon.shutdown();
}

fn owner() -> Actor {
    Actor::owner()
}

fn cmd_meta(daemon: &AkortDaemon, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: uuid::Uuid::now_v7().to_string(),
        target: Some(v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            ..Default::default()
        }),
        device_id: "desktop-local".into(),
        expected_revision,
    })
}

/// The canonical path as the daemon reports and stores it, without a Windows verbatim prefix.
fn canonical(path: &Path) -> String {
    strip_windows_verbatim(&std::fs::canonicalize(path).expect("canonical"))
        .to_string_lossy()
        .into_owned()
}

fn assert_completed(receipt: &v1::Receipt) {
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "expected completed receipt, got: {receipt:?}"
    );
}

fn ref_of(kind: &str, id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.into(),
        id: id.into(),
        ..Default::default()
    })
}

fn seed_t3_dir(dir: &Path, repo_root: &str, plain_dir_root: &str, missing_root: &str) -> String {
    std::fs::create_dir_all(dir).expect("t3 dir");
    let db = dir.join("statev2.sqlite");
    let sql = format!(
        "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                title TEXT,
                workspace_root TEXT,
                default_model_selection_json TEXT
             );
             CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT,
                title TEXT,
                model_selection_json TEXT,
                created_at TEXT,
                updated_at TEXT,
                archived_at TEXT
             );
             CREATE TABLE projection_thread_messages (
                message_id TEXT PRIMARY KEY,
                thread_id TEXT,
                role TEXT,
                text TEXT,
                created_at TEXT
             );
             INSERT INTO projection_projects VALUES
               ('p-repo', 'Repo Proj', '{repo_root}', '{{\"provider\":\"claude\",\"model\":\"claude-sonnet-4-6\"}}'),
               ('p-dir', 'Dir Proj', '{plain_dir_root}', NULL),
               ('p-gone', 'Old Proj', '{missing_root}', NULL);
             INSERT INTO projection_threads VALUES
               ('t-clean', 'p-repo', 'Fix auth', '{{\"provider\":\"claude\",\"model\":\"claude-sonnet-4-6\"}}', '2026-06-01T10:00:00Z', '2026-06-01T10:05:00Z', NULL),
               ('t-unparsed', 'p-dir', 'Leaked key thread', '{{\"provider\":\"codex\",\"model\":\"gpt-5\"}}', '2026-06-02T10:00:00Z', '2026-06-02T10:05:00Z', NULL);
             INSERT INTO projection_thread_messages VALUES
               ('m1', 't-clean', 'user', 'Please fix auth flow', '2026-06-01T10:00:01Z'),
               ('m2', 't-clean', 'assistant', 'Done fixing auth flow', '2026-06-01T10:00:02Z'),
               ('m3', 't-unparsed', 'user', '-----BEGIN RSA PRIVATE KEY-----\ntruncatedwithoutfooter', '2026-06-02T10:00:01Z'),
               ('m4', 't-unparsed', 'assistant', 'Acknowledged', '2026-06-02T10:00:02Z');"
    );
    seed_t3_snapshot_db(&db, &sql).expect("seed db");
    std::fs::write(
        dir.join("settings.json"),
        serde_json::json!({
            "defaultModelSelection": {
                "provider": "claude",
                "model": "claude-opus-4-6"
            },
            "defaultEffort": "high",
            "mcpServers": {
                "my-github__tool": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-github"],
                    "env": {
                        "NODE_ENV": "production",
                        "GITHUB_TOKEN": "ghp_shouldnotbedumped12345"
                    }
                },
                "my/github__tool": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-github"]
                },
                "linear": {
                    "url": "https://mcp.linear.app/mcp"
                },
                "broken": {
                    "url": "https://bad.example.com/mcp#frag"
                }
            }
        })
        .to_string(),
    )
    .expect("settings.json");
    canonical(dir)
}
