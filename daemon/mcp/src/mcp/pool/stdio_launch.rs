use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::{Child, Command};

use super::config::ExternalPoolConfig;
use super::protected;
use crate::containment::{
    ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir, launch_contained,
};
use crate::mcp::McpError;
use crate::mcp_config::PoolKey;

#[derive(Debug, Clone)]
pub struct ContainedStdioLaunch {
    pub spec: WorkerSandboxSpec,
    pub program: PathBuf,
}

pub fn prepare_contained_stdio_launch(
    key: &PoolKey,
    command: &str,
    env: &BTreeMap<String, String>,
    workspace_path: &Path,
    state_dir: &Path,
    policy: &ContainmentPolicy,
) -> Result<ContainedStdioLaunch, McpError> {
    let program = resolve_contained(command, env, workspace_path)?;
    contain_program(key, program, env, workspace_path, state_dir, policy)
}

fn resolve_contained(
    command: &str,
    env: &BTreeMap<String, String>,
    workspace_path: &Path,
) -> Result<PathBuf, McpError> {
    let env_path = env.get("PATH").map(String::as_str);
    crate::containment::resolve_contained_executable(command, workspace_path, env_path)
        .map_err(|err| McpError::PermissionDenied(err.to_string()))
}

/// `canonical_exe` is launched as it is, without another look at the command.
fn contain_program(
    key: &PoolKey,
    canonical_exe: PathBuf,
    env: &BTreeMap<String, String>,
    workspace_path: &Path,
    state_dir: &Path,
    policy: &ContainmentPolicy,
) -> Result<ContainedStdioLaunch, McpError> {
    let worker_id = format!(
        "ext-{}-{}",
        key.server_key,
        &key.credential_scope_digest[..key.credential_scope_digest.len().min(12)]
    );
    let sock_dir = ensure_agent_socket_dir(state_dir, &worker_id)
        .map_err(|err| McpError::PermissionDenied(err.to_string()))?;
    let workspace_canon = std::fs::canonicalize(workspace_path)
        .map_err(|err| McpError::PermissionDenied(format!("workspace_path invalid: {err}")))?;
    let state_dir_canon = std::fs::canonicalize(state_dir)
        .map_err(|err| McpError::PermissionDenied(format!("state_dir invalid: {err}")))?;
    if canonical_exe.starts_with(&state_dir_canon) || state_dir_canon.starts_with(&canonical_exe) {
        return Err(McpError::PermissionDenied(format!(
            "contained stdio MCP executable {} overlaps daemon state dir {}",
            canonical_exe.display(),
            state_dir_canon.display()
        )));
    }
    let mut spec = WorkerSandboxSpec::new(worker_id, workspace_path, sock_dir)
        .with_allow_uncontained_local_workers(policy.allow_uncontained_local_workers);
    if !crate::containment::is_os_ro_mounted(&canonical_exe, &state_dir_canon)
        && !canonical_exe.starts_with(&workspace_canon)
    {
        spec = spec.with_allowed_ro_path(&canonical_exe);
    }
    for (k, v) in env {
        spec = spec.with_extra_env(k.clone(), v.clone());
    }
    Ok(ContainedStdioLaunch {
        spec,
        program: canonical_exe,
    })
}

pub(super) fn spawn_stdio_child(
    key: &PoolKey,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    workspace_path: Option<&Path>,
    config: &ExternalPoolConfig,
) -> Result<Child, McpError> {
    if let Some(policy) = &config.containment {
        let Some(workspace_path) = workspace_path else {
            tracing::error!(server_key = %key.server_key, workspace_scope = %key.workspace_scope, "contained stdio MCP worker refused: workspace path not resolvable from canonical state");
            return Err(McpError::Unsupported(
                "workspace path not resolvable from canonical state".into(),
            ));
        };
        if let Some(state_dir) = &config.state_dir {
            let program = resolve_contained(command, env, workspace_path);
            if let Some(protected) = &config.protected_executable {
                protected.guard(command, program.as_deref().ok(), workspace_path)?;
            }
            let launch = contain_program(key, program?, env, workspace_path, state_dir, policy)?;
            let io = SpawnIo {
                stdin: Stdio::piped(),
                stdout: Stdio::piped(),
                stderr: Stdio::piped(),
            };
            let contained = launch_contained(policy, &launch.spec, &launch.program, args, io)
                .map_err(|err| McpError::PermissionDenied(err.to_string()))?;
            return Ok(contained.child);
        } else if !policy.allow_uncontained_local_workers {
            return Err(McpError::PermissionDenied(format!(
                "external stdio worker {:?} requires containment with a state directory",
                key.server_key
            )));
        }
    }

    let mut cmd = Command::new(command);
    cmd.env_clear();
    let path_env = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    if let (Some(protected), Some(workspace)) = (&config.protected_executable, workspace_path) {
        let path = env.get("PATH").unwrap_or(&path_env);
        let program = protected::find_uncontained(command, path, workspace);
        protected.guard(command, program.as_deref(), workspace)?;
    }
    cmd.env("PATH", path_env);
    cmd.envs(env);
    if let Some(workspace_path) = workspace_path {
        cmd.current_dir(workspace_path);
    }
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.spawn().map_err(|err| {
        McpError::Internal(format!(
            "spawn stdio external MCP server {:?}: {}",
            key.server_key,
            err.kind()
        ))
    })
}
