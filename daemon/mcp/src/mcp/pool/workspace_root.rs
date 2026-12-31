use std::collections::HashMap;
use std::path::{Path, PathBuf};

use akort_daemon_mission::harness::workspace::{
    WorkspaceError, WorkspaceOrigin, WorkspaceResolver, resolve_mission_or_project_workspace,
};
use akort_proto::v1;

pub(super) fn resolve_workspace_root(
    scope: &str,
    workspaces: &WorkspaceResolver,
    bound_roots: &HashMap<String, PathBuf>,
) -> Result<PathBuf, WorkspaceError> {
    match workspaces.resolve(scope) {
        Ok(path) => Ok(path),
        Err(WorkspaceError::Unknown(_)) => {
            let Some(recorded) = bound_roots.get(scope) else {
                return Err(WorkspaceError::Unknown(scope.to_owned()));
            };
            match std::fs::canonicalize(recorded) {
                Ok(now) if now == *recorded && now.is_dir() => Ok(now),
                Ok(now) if now != *recorded => Err(WorkspaceError::Invalid {
                    id: scope.to_owned(),
                    path: recorded.clone(),
                    reason: format!("now resolves to {}", now.display()),
                }),
                Ok(_) => Err(WorkspaceError::Invalid {
                    id: scope.to_owned(),
                    path: recorded.clone(),
                    reason: "not a directory".into(),
                }),
                Err(error) => Err(WorkspaceError::Invalid {
                    id: scope.to_owned(),
                    path: recorded.clone(),
                    reason: error.to_string(),
                }),
            }
        }
        Err(error) => Err(error),
    }
}

fn scoped_workspace_key(project_id: &str, root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    format!("project:{project_id}:{}", hex::encode(&digest[..12]))
}

pub(super) fn resolve_agent_store_workspace(
    sql: &rusqlite::Connection,
    state: &crate::state::DaemonState,
    agent_id: &str,
    workspaces: &WorkspaceResolver,
    state_dir: &Path,
) -> Option<(String, Option<PathBuf>)> {
    let mission_id = state
        .internal
        .agents
        .get(agent_id)
        .map(|a| a.mission_id.as_str())
        .filter(|id| !id.is_empty())?;
    let project_id = state
        .get::<v1::Mission>(mission_id)
        .map(|m| m.project_id.as_str())
        .filter(|id| !id.is_empty())?;
    let effective_state_dir = (!state_dir.as_os_str().is_empty()).then_some(state_dir);
    match resolve_mission_or_project_workspace(
        state,
        Some(sql),
        Some(workspaces),
        effective_state_dir,
        project_id,
        Some(mission_id),
    ) {
        Ok(resolved) => match resolved.origin {
            WorkspaceOrigin::Configured(workspace_id) => Some((workspace_id, None)),
            WorkspaceOrigin::MissionTarget
            | WorkspaceOrigin::LegacyBinding
            | WorkspaceOrigin::TrackedDefault => {
                let scope = scoped_workspace_key(project_id, &resolved.cwd);
                Some((scope, Some(resolved.cwd)))
            }
        },
        Err(
            WorkspaceError::Unknown(workspace_id)
            | WorkspaceError::ContainsStateDir(workspace_id)
            | WorkspaceError::NotBound(workspace_id),
        ) => Some((workspace_id, None)),
        Err(WorkspaceError::NoWorkspace(_)) => None,
        Err(WorkspaceError::Invalid { reason, .. }) => {
            tracing::warn!(
                agent_id,
                mission_id,
                project_id,
                %reason,
                "agent workspace failed validation; withholding external MCP scope"
            );
            None
        }
    }
}
