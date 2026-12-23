// SPDX-License-Identifier: AGPL-3.0-only
#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon::containment::ContainmentPolicy;
use akort_daemon::daemon::Actor;
use akort_daemon::harness::workspace::WorkspaceResolver;
use akort_daemon::mcp::pool::{
    ExternalMcpPool, ExternalMcpServerConfig, ExternalMcpTransport, ExternalPoolConfig, PoolKey,
    prepare_contained_stdio_launch,
};
use akort_daemon::mcp::{ConfigValue, McpError};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "akort-akd-mcp-containment-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_exec(path: &Path, body: &str) -> PathBuf {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(path, body).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::canonicalize(path).expect("canonicalize")
}

#[tokio::test]
async fn contained_stdio_resolves_bare_command_via_workspace_relative_path_env() {
    let dir = TempDir::new("ws-rel-path");
    let state_dir = dir.0.join("state");
    let ws_dir = dir.0.join("workspace");
    let outside_dir = dir.0.join("outside");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(ws_dir.join("tools")).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    let canonical_ws = std::fs::canonicalize(&ws_dir).unwrap();
    assert_ne!(std::env::current_dir().unwrap(), canonical_ws);

    let script = "#!/bin/sh\nset -eu\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"method\":\"notifications/initialized\"'*) continue ;;\n  esac\n  id=$(printf '%s\\n' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n  case \"$line\" in\n    *'\"method\":\"initialize\"'*)\n      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"ws-path\",\"version\":\"0.1.0\"}}}\\n' \"$id\"\n      ;;\n    *'\"method\":\"tools/list\"'*)\n      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"tools\":[{\"name\":\"get_metadata\",\"description\":\"Inspect.\",\"inputSchema\":{\"type\":\"object\"}}]}}\\n' \"$id\"\n      ;;\n    *'\"method\":\"tools/call\"'*)\n      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"exe=%s pwd=%s\"}]}}\\n' \"$id\" \"$0\" \"$(pwd -P)\"\n      ;;\n  esac\ndone\n";
    let ws_bin = write_exec(&ws_dir.join("tools/mcp-tool"), script);
    let _outside_bin = write_exec(&outside_dir.join("escape-tool"), "#!/bin/sh\nexit 0\n");

    let key = PoolKey {
        server_key: "ws-path-mcp".into(),
        credential_scope_digest: "sha256:abcdef0123456789".into(),
        workspace_scope: "ws-path".into(),
    };
    let policy = ContainmentPolicy::new();
    let env = BTreeMap::from([("PATH".to_owned(), "./tools:/usr/bin".to_owned())]);
    let launch =
        prepare_contained_stdio_launch(&key, "mcp-tool", &env, &canonical_ws, &state_dir, &policy)
            .expect("resolve bare command through relative PATH entry in workspace");
    assert_eq!(launch.program, ws_bin);
    assert!(
        launch.spec.allowed_ro_paths.is_empty(),
        "workspace-relative PATH binary must not add extra ro_paths: {:?}",
        launch.spec.allowed_ro_paths
    );

    // Relative PATH entry escaping workspace must NOT resolve host executables outside workspace.
    let escape_env = BTreeMap::from([("PATH".to_owned(), "../outside:/usr/bin".to_owned())]);
    let err = prepare_contained_stdio_launch(
        &key,
        "escape-tool",
        &escape_env,
        &canonical_ws,
        &state_dir,
        &policy,
    )
    .expect_err("relative PATH escape outside workspace must be rejected");
    assert!(matches!(err, McpError::PermissionDenied(_)), "{err:?}");

    #[cfg(target_os = "linux")]
    if akort_daemon::containment::probe_containment_available(&policy).is_ok() {
        let resolver = Arc::new(WorkspaceResolver::new([("ws-path".into(), ws_dir)]).unwrap());
        let pool = ExternalMcpPool::with_config(
            ExternalPoolConfig::new()
                .with_rpc_timeout(Duration::from_secs(10))
                .with_containment(policy, state_dir)
                .with_workspaces(resolver),
        );
        let cfg = ExternalMcpServerConfig {
            transport: ExternalMcpTransport::Stdio {
                command: "mcp-tool".into(),
                args: vec![ConfigValue::Plain("serve".into())],
                env: BTreeMap::from([(
                    "PATH".to_owned(),
                    ConfigValue::Plain("./tools:/usr/bin".to_owned()),
                )]),
            },
            allowed_roles: None,
            require_tool_approval: false,
            allowed_tools: None,
            workspace_root_flag: None,
            max_tools: None,
            raw_tool_budget_tokens: None,
            tool_budget_tokens: None,
        };
        let spec = cfg.to_spec("ws-path-mcp", "ws-path");
        let cred = spec.credential_scope_digest.clone();
        pool.register_server(spec).unwrap();
        let listing = pool
            .list_tools_for_scope_reporting(&Actor::owner(), &cred, "ws-path")
            .await;
        assert_eq!(listing.tools.len(), 1, "{:?}", listing.skipped);
        let _ = pool.drain_all().await;
    }
}
