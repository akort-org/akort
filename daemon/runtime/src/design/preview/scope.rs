// SPDX-License-Identifier: AGPL-3.0-only
use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_authz::authz::{ActorKind, ReadScope};
use akort_daemon_mission::harness::workspace::{
    WorkspaceError, WorkspaceResolver, resolve_mission_or_project_workspace,
};
use akort_proto::v1;
use tonic::Status;

use crate::DaemonState;
use crate::daemon::{Actor, AkortDaemon};

/// What a preview belongs to; a bound agent always gets its own mission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PreviewScope {
    pub(super) mission_id: Option<String>,
    pub(super) project_id: Option<String>,
}

pub(super) async fn authorize_preview_scope(
    daemon: &AkortDaemon,
    actor: &Actor,
    req: &v1::RenderDesignPreviewRequest,
) -> Result<PreviewScope, Status> {
    if req.target.as_ref().is_some_and(|t| {
        !t.environment_id.is_empty() && t.environment_id != daemon.environment_id()
    }) {
        return Err(Status::not_found("environment is not served by this host"));
    }
    if matches!(actor.kind, ActorKind::Bridge { .. }) {
        return Err(Status::permission_denied("bridge actor denied"));
    }
    let target_mid = req
        .target
        .as_ref()
        .and_then(|t| t.mission_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let target_pid = req
        .target
        .as_ref()
        .and_then(|t| t.project_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let req_pid = Some(req.project_id.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let agent_mid = match &actor.kind {
        ActorKind::Agent { mission_id, .. } => Some(mission_id.clone()),
        _ => None,
    };
    let read_scope = ReadScope::Artifacts {
        artifact_id: None,
        mission_id: target_mid.clone(),
    };
    daemon
        .read_authorized(actor, read_scope, move |state| {
            let effective_mid = agent_mid.clone().or(target_mid);
            if let Some(mid) = effective_mid {
                let Some(mission) = state.get::<v1::Mission>(&mid) else {
                    return if agent_mid.is_some() {
                        Err(Status::permission_denied("authenticated mission not found"))
                    } else {
                        Err(Status::not_found("mission not found"))
                    };
                };
                let mpid = mission.project_id.trim();
                if target_pid.as_deref().is_some_and(|p| p != mpid) {
                    return Err(Status::permission_denied(
                        "target.project_id does not match mission project",
                    ));
                }
                if req_pid.as_deref().is_some_and(|p| p != mpid) {
                    return Err(Status::permission_denied(
                        "project_id does not match mission project",
                    ));
                }
                let effective_pid = (!mpid.is_empty()).then(|| mpid.to_owned());
                return Ok(PreviewScope {
                    mission_id: Some(mid),
                    project_id: effective_pid,
                });
            }
            if let (Some(tp), Some(rp)) = (&target_pid, &req_pid)
                && tp != rp
            {
                return Err(Status::invalid_argument(
                    "target.project_id disagrees with project_id",
                ));
            }
            Ok(PreviewScope {
                mission_id: None,
                project_id: target_pid.or(req_pid),
            })
        })
        .await?
}

/// What decides the folder a project or mission works in, copied so that no lock is held on a slow disk.
pub(crate) struct WorkspaceSelectors {
    /// Only the rows of this project and mission.
    state: DaemonState,
    workspaces: Option<Arc<WorkspaceResolver>>,
    state_dir: PathBuf,
    project_id: String,
    mission_id: Option<String>,
}

impl WorkspaceSelectors {
    /// Reads memory only.
    pub(crate) fn collect(
        state: &DaemonState,
        workspaces: Option<Arc<WorkspaceResolver>>,
        state_dir: PathBuf,
        project_id: String,
        mission_id: Option<String>,
    ) -> Self {
        let mut rows = DaemonState::default();
        if let Some(project) = state.get::<v1::Project>(&project_id) {
            rows.tables
                .projects
                .insert(project_id.clone(), project.clone());
        }
        if let Some(id) = &mission_id {
            if let Some(mission) = state.get::<v1::Mission>(id) {
                rows.tables.missions.insert(id.clone(), mission.clone());
            }
            if let Some(meta) = state.internal.missions.get(id) {
                rows.internal.missions.insert(id.clone(), meta.clone());
            }
        }
        Self {
            state: rows,
            workspaces,
            state_dir,
            project_id,
            mission_id,
        }
    }

    /// Reads the disk and the ledger, through a connection of its own; worktree and multi-repo selection included.
    pub(crate) fn resolve(&self) -> Result<PathBuf, WorkspaceError> {
        resolve_mission_or_project_workspace(
            &self.state,
            None,
            self.workspaces.as_deref(),
            Some(&self.state_dir),
            &self.project_id,
            self.mission_id.as_deref(),
        )
        .map(|resolved| resolved.cwd)
    }
}

pub(super) async fn select_workspace(
    daemon: &AkortDaemon,
    actor: &Actor,
    scope: &PreviewScope,
) -> Result<WorkspaceSelectors, Status> {
    let project_id = match scope
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(project_id) => project_id.to_owned(),
        None if matches!(actor.kind, ActorKind::Agent { .. }) => {
            return Err(Status::permission_denied("mission has no bound project"));
        }
        None => return Err(Status::invalid_argument("project_id is required")),
    };
    let mission_id = scope.mission_id.clone();
    let workspaces = daemon.workspaces().cloned();
    let state_dir = daemon.state_dir().to_path_buf();
    let read_scope = ReadScope::Artifacts {
        artifact_id: None,
        mission_id: mission_id.clone(),
    };
    daemon
        .read_authorized(actor, read_scope, move |state| {
            WorkspaceSelectors::collect(state, workspaces, state_dir, project_id, mission_id)
        })
        .await
}
