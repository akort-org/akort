// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::fs;

use super::{T3_BASE, t3_db};
use crate::harness::session_store::test_support::TempDir;
use crate::import::snapshots::{MigrationMcpServer, MigrationMcpTransport, REDACTED, T3_DB, scan};
use crate::import::source::SourceKind;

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
