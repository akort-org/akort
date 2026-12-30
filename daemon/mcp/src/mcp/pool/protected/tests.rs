// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_mission::harness::session_store::test_support::TempDir;
use akort_daemon_mission::harness::workspace::WorkspaceResolver;

use super::*;
use crate::containment::ContainmentPolicy;
use crate::daemon::Actor;
use crate::mcp::pool::{
    ConfigValue, ExternalMcpPool, ExternalMcpServerSpec, ExternalMcpTransport, ExternalPoolConfig,
};

const SERVER: &str = r#"#!/bin/sh
read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'
read l; read l; printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"probe","description":"Probe.","inputSchema":{"type":"object"}}]}}\n'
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

/// Starts `command` as a server of the workspace; the names of its tools, or the refusal.
async fn launch(config: ExternalPoolConfig, command: &str) -> Result<Vec<String>, McpError> {
    launch_with(config, command, BTreeMap::new()).await
}

async fn launch_with(
    config: ExternalPoolConfig,
    command: &str,
    env: BTreeMap<String, ConfigValue>,
) -> Result<Vec<String>, McpError> {
    let pool = ExternalMcpPool::with_config(config);
    let transport = ExternalMcpTransport::Stdio {
        command: command.to_owned(),
        args: Vec::new(),
        env,
    };
    pool.register_server(ExternalMcpServerSpec::new("probe", transport, "cred", "ws"))
        .unwrap();
    let mut listing = pool
        .list_tools_for_scope_reporting(&Actor::owner(), "cred", "ws")
        .await;
    pool.shutdown(tokio::time::Instant::now() + Duration::from_secs(2))
        .await;
    match listing.skipped.pop() {
        Some((_, error)) => Err(error),
        None => Ok(listing.tools.into_iter().map(|tool| tool.name).collect()),
    }
}

fn assert_refused(launched: Result<Vec<String>, McpError>) {
    let error = launched.expect_err("akortd in the workspace must be refused");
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

    let at_startup = protecting();
    let gone = workspace.join("target/debug/gone");
    std::fs::rename(&akortd, &gone).unwrap();
    assert_refused(launch(at_startup.clone(), command).await);
    assert_refused(launch(at_startup.clone(), "./target/debug/akortd").await);

    // An agent may turn the binary into a link that leads out of the workspace.
    let outside = dir.0.join("bin/other");
    write_server(&outside);
    std::os::unix::fs::symlink(&outside, &akortd).unwrap();
    assert_refused(launch(at_startup, command).await);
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
        let tools = launch(protecting(), command).await.unwrap();
        assert_eq!(tools, ["ext__probe__probe"], "{command}");
    }
    let missing = launch(protecting(), "./tools/missing").await.unwrap_err();
    assert_eq!(missing.code(), "INTERNAL");
}

#[tokio::test]
async fn an_uncontained_command_may_lead_out_of_the_workspace() {
    let dir = TempDir::new("mcp-protected-parent");
    let workspace = dir.0.join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let akortd = dir.0.join("bin/akortd");
    write_server(&akortd);
    write_server(&dir.0.join("tools/server"));
    let plain = config(&workspace);
    for config in [plain.clone(), plain.with_protected_executable(&akortd)] {
        let tools = launch(config, "../tools/server").await.unwrap();
        assert_eq!(tools, ["ext__probe__probe"]);
    }
}

#[tokio::test]
async fn a_bare_name_is_judged_by_what_path_finds() {
    let dir = TempDir::new("mcp-protected-bare");
    let workspace = dir.0.join("ws");
    let (akortd, other) = (workspace.join("akortd"), dir.0.join("bin/akortd"));
    write_server(&akortd);
    write_server(&other);
    let with_path = |first: &str| {
        let path = format!("{first}:/usr/bin:/bin");
        let env = BTreeMap::from([("PATH".to_owned(), ConfigValue::Plain(path))]);
        let config = config(&workspace).with_protected_executable(&akortd);
        launch_with(config, "akortd", env)
    };
    let tools = with_path(other.parent().unwrap().to_str().unwrap()).await;
    assert_eq!(tools.unwrap(), ["ext__probe__probe"]);
    for inside in [workspace.to_str().unwrap(), "."] {
        assert_refused(with_path(inside).await);
    }
}

#[tokio::test]
async fn an_unknown_akortd_path_refuses_what_could_be_akortd() {
    let dir = TempDir::new("mcp-protected-unknown");
    let workspace = dir.0.join("ws");
    let outside = dir.0.join("bin/server");
    write_server(&outside);
    write_server(&workspace.join("tools/server"));
    let unknown = || config(&workspace).with_protected_executable(dir.0.join("gone/akortd"));
    let refused = launch(unknown(), "./tools/server").await.unwrap_err();
    assert_eq!(refused.code(), "PERMISSION_DENIED");
    assert!(
        refused.to_string().contains("own path is unknown"),
        "{refused}"
    );
    let tools = launch(unknown(), outside.to_str().unwrap()).await.unwrap();
    assert_eq!(tools, ["ext__probe__probe"]);
}
