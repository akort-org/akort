//! Which folder a mission or project works in, chosen from state and ledger without a look at the disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_proto::v1;
use rusqlite::Connection;

use super::{
    DIR_BINDING_KIND, WorkspaceError, invalid, mission_target_folders, open_ledger_ro,
    read_persisted_tracked,
};
use crate::docs::REPO_BINDING_KIND;
use crate::import::strip_windows_verbatim;
use crate::state::DaemonState;

/// The configured workspaces by id; `None` is a folder whose path cannot be stored as text.
pub type ConfiguredFolders = BTreeMap<String, Option<PathBuf>>;

pub(super) enum SelectedFolder<'s> {
    /// Never empty; the first one is the working folder.
    MissionTargets(&'s v1::Project, &'s [String]),
    Configured(&'s str),
    RepoBinding(&'s str),
    DirBinding(&'s str),
    BoundRoot(PathBuf),
    Unbound(&'s v1::Ref),
    /// Never empty; the first one is the working folder.
    Tracked(Vec<v1::TrackedFolder>),
}

/// The one selection rule of launch, preview, MCP pools and the design gate.
pub(super) fn select_folder<'s>(
    state: &'s DaemonState,
    sql: Option<&Connection>,
    is_configured: impl Fn(&str) -> bool,
    state_dir: Option<&Path>,
    project_id: &str,
    mission_id: Option<&str>,
) -> Result<SelectedFolder<'s>, WorkspaceError> {
    let project = state
        .get::<v1::Project>(project_id)
        .ok_or_else(|| WorkspaceError::NoWorkspace(project_id.to_owned()))?;

    if let Some(mid) = mission_id.map(str::trim).filter(|s| !s.is_empty()) {
        let mission = state
            .get::<v1::Mission>(mid)
            .ok_or_else(|| invalid(mid, Path::new(mid), "mission not found in canonical state"))?;
        if mission.project_id.trim() != project_id {
            return Err(invalid(
                mid,
                Path::new(mid),
                "mission does not belong to project",
            ));
        }
        let target_folders = mission_target_folders(state, mid);
        if !target_folders.is_empty() {
            return Ok(SelectedFolder::MissionTargets(project, target_folders));
        }
    }

    if let Some(ws) = project
        .workspace_ref
        .as_ref()
        .filter(|ws| !ws.id.trim().is_empty())
    {
        if is_configured(&ws.id) {
            return Ok(SelectedFolder::Configured(&ws.id));
        }
        return match ws.kind.as_str() {
            REPO_BINDING_KIND => Ok(SelectedFolder::RepoBinding(&ws.id)),
            DIR_BINDING_KIND => Ok(SelectedFolder::DirBinding(&ws.id)),
            _ => Ok(bound_root(project_id, sql, state_dir)?
                .map_or(SelectedFolder::Unbound(ws), SelectedFolder::BoundRoot)),
        };
    }

    if let Some(root) = bound_root(project_id, sql, state_dir)? {
        return Ok(SelectedFolder::BoundRoot(root));
    }
    let no_workspace = || WorkspaceError::NoWorkspace(project_id.to_owned());
    let state_dir = state_dir.ok_or_else(no_workspace)?;
    let ledger = open_ledger_ro(sql, state_dir, project_id, state_dir, "multirepo ledger")?;
    let tracked = read_persisted_tracked(ledger.conn(), project_id, project_id, state_dir)?;
    if tracked.is_empty() {
        return Err(no_workspace());
    }
    Ok(SelectedFolder::Tracked(tracked))
}

fn bound_root(
    project_id: &str,
    sql: Option<&Connection>,
    state_dir: Option<&Path>,
) -> Result<Option<PathBuf>, WorkspaceError> {
    let Some(state_dir) = state_dir else {
        return Ok(None);
    };
    let ledger = open_ledger_ro(sql, state_dir, project_id, state_dir, "bound root ledger")?;
    crate::docs::bound_root(ledger.conn(), project_id).map_err(|error| {
        invalid(
            project_id,
            state_dir,
            &format!("bound root unreadable: {error}"),
        )
    })
}

/// The folder launch would use for `mission_id`, not checked on disk; `None` when it would refuse for certain.
pub fn launch_folder(
    state: &DaemonState,
    sql: &Connection,
    configured: &ConfiguredFolders,
    project_id: &str,
    mission_id: &str,
) -> Result<Option<PathBuf>, WorkspaceError> {
    // An open connection means the state folder is never read here; it only has to be present.
    let state_dir = Some(Path::new(""));
    let selected = select_folder(
        state,
        Some(sql),
        |id| configured.contains_key(id),
        state_dir,
        project_id,
        Some(mission_id),
    )?;
    let normalized = |path: &str| PathBuf::from(akort_proto::normalize_folder_path(path));
    let folder = match selected {
        SelectedFolder::MissionTargets(_, folders) => Some(normalized(&folders[0])),
        SelectedFolder::Configured(id) => configured.get(id).cloned().flatten(),
        SelectedFolder::RepoBinding(root) | SelectedFolder::DirBinding(root) => Some(root.into()),
        SelectedFolder::BoundRoot(root) => Some(root),
        SelectedFolder::Tracked(folders) => Some(normalized(&folders[0].path)),
        SelectedFolder::Unbound(_) => None,
    };
    Ok(folder.map(|folder| strip_windows_verbatim(&folder)))
}
