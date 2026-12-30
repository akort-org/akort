// SPDX-License-Identifier: AGPL-3.0-only
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::containment::ContainmentPolicy;
use crate::daemon::Actor;
use crate::harness::session_store::test_support::TempDir;
use crate::harness::workspace::WorkspaceResolver;
use crate::mcp::pool::{
    ExternalMcpPool, ExternalMcpServerSpec, ExternalMcpTransport, ExternalPoolConfig,
};

const SERVER: &str = r#"#!/bin/sh
read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'
read l; read l; printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}\n'
exec cat >/dev/null
"#;

/// A child writes the script: a descriptor of our own could leak into another test's fork and block the exec.
fn write_server(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .arg(SERVER)
        .status()
        .unwrap();
    assert!(status.success());
}

fn config(workspace: &Path) -> ExternalPoolConfig {
    let resolver = WorkspaceResolver::new([("ws".to_owned(), workspace.to_owned())]).unwrap();
    ExternalPoolConfig::new().with_workspaces(Arc::new(resolver))
}

/// Starts `command` as a server of the workspace; the refusal, if there is one.
async fn launch(config: ExternalPoolConfig, command: &str) -> Option<McpError> {
    let pool = ExternalMcpPool::with_config(config);
    let transport = ExternalMcpTransport::Stdio {
        command: command.to_owned(),
        args: Vec::new(),
        env: BTreeMap::new(),
    };
    pool.register_server(ExternalMcpServerSpec::new("probe", transport, "cred", "ws"))
        .unwrap();
    let mut listing = pool
        .list_tools_for_scope_reporting(&Actor::owner(), "cred", "ws")
        .await;
    pool.shutdown(tokio::time::Instant::now() + Duration::from_secs(2))
        .await;
    listing.skipped.pop().map(|(_, error)| error)
}

fn assert_refused(error: Option<McpError>) {
    let error = error.expect("akortd in the workspace must be refused");
    assert_eq!(error.code(), "PERMISSION_DENIED");
    let message = error.to_string();
    for part in ["inside the workspace", "CARGO_TARGET_DIR"] {
        assert!(message.contains(part), "{message}");
    }
}

#[tokio::test]
async fn akortd_does_not_start_from_the_workspace() {
    let dir = TempDir::new("mcp-protected-in");
    let workspace = dir.0.join("ws");
    let akortd = workspace.join("target/debug/akortd");
    write_server(&akortd);
    let command = akortd.to_str().unwrap();
    let protecting = || config(&workspace).with_protected_executable(&akortd);
    assert_refused(launch(protecting(), command).await);
    assert_refused(launch(protecting(), "./target/debug/akortd").await);

    let state = dir.0.join("state");
    std::fs::create_dir(&state).unwrap();
    let contained = protecting().with_containment(ContainmentPolicy::new(), state);
    assert_refused(launch(contained, command).await);

    let link = dir.0.join("akortd-link");
    std::os::unix::fs::symlink(&akortd, &link).unwrap();
    assert_refused(launch(protecting(), link.to_str().unwrap()).await);

    // An agent may turn the binary into a link that leads out of the workspace.
    let outside = dir.0.join("bin/other");
    write_server(&outside);
    std::fs::remove_file(&akortd).unwrap();
    std::os::unix::fs::symlink(&outside, &akortd).unwrap();
    assert_refused(launch(protecting(), command).await);
}

#[tokio::test]
async fn akortd_outside_and_other_servers_inside_the_workspace_start() {
    let dir = TempDir::new("mcp-protected-out");
    let workspace = dir.0.join("ws");
    let akortd = dir.0.join("bin/akortd");
    write_server(&akortd);
    write_server(&workspace.join("tools/server"));
    let protecting = || config(&workspace).with_protected_executable(&akortd);
    for command in [akortd.to_str().unwrap(), "./tools/server"] {
        let refused = launch(protecting(), command).await;
        assert!(refused.is_none(), "{command}: {refused:?}");
    }
}
