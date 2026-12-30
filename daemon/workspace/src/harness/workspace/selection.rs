//! Which folder a mission or project works in, chosen from state and ledger without a look at the disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_daemon_kernel::fsutil::strip_windows_verbatim;
use akort_proto::v1;
use rusqlite::Connection;

use super::{DIR_BINDING_KIND, WorkspaceError, invalid, mission_target_folders, open_ledger_ro};
use crate::docs::REPO_BINDING_KIND;
use crate::projects::WORKSPACE_REF_KIND;
use crate::state::DaemonState;

/// The configured workspaces by id; `None` is a folder whose path cannot be stored as text.
pub type ConfiguredFolders = BTreeMap<String, Option<PathBuf>>;

pub(super) enum SelectedFolder<'s> {
    /// Never empty, and the project still lists every folder; the first one is the working folder.
    MissionTargets {
        folders: &'s [String],
        tracked: Vec<v1::TrackedFolder>,
        /// A folder that only this configured workspace allows, so the workspace must still resolve.
        through_workspace: Option<(&'s str, &'s str)>,
    },
    Configured(&'s str, Option<PathBuf>),
    /// The stored binding names the same folder.
    RepoBinding(&'s str),
    DirBinding(&'s str),
    BoundRoot(PathBuf),
    Unbound(&'s v1::Ref),
    /// Never empty; the first one is the working folder.
    Tracked(Vec<v1::TrackedFolder>),
}

pub(super) enum SelectionError {
    Refused(WorkspaceError),
    /// The ledger could not be read; `refused` is what launch reports.
    Ledger {
        refused: WorkspaceError,
        cause: Box<rusqlite::Error>,
    },
}

impl From<WorkspaceError> for SelectionError {
    fn from(error: WorkspaceError) -> Self {
        Self::Refused(error)
    }
}

impl From<SelectionError> for WorkspaceError {
    fn from(error: SelectionError) -> Self {
        match error {
            SelectionError::Refused(refused) | SelectionError::Ledger { refused, .. } => refused,
        }
    }
}

fn unreadable(id: &str, path: &Path, what: &str, cause: rusqlite::Error) -> SelectionError {
    SelectionError::Ledger {
        refused: invalid(id, path, &format!("{what} unreadable: {cause}")),
        cause: Box::new(cause),
    }
}

/// The one selection rule of launch, preview, MCP pools and the design gate.
pub(super) fn select_folder<'s>(
    state: &'s DaemonState,
    sql: Option<&Connection>,
    configured: impl Fn(&str) -> Option<Option<PathBuf>>,
    state_dir: Option<&Path>,
    project_id: &str,
    mission_id: Option<&str>,
) -> Result<SelectedFolder<'s>, SelectionError> {
    let project = state
        .get::<v1::Project>(project_id)
        .ok_or_else(|| WorkspaceError::NoWorkspace(project_id.to_owned()))?;

    if let Some(mid) = mission_id.map(str::trim).filter(|s| !s.is_empty()) {
        let mission = state
            .get::<v1::Mission>(mid)
            .ok_or_else(|| invalid(mid, Path::new(mid), "mission not found in canonical state"))?;
        if mission.project_id.trim() != project_id {
            return Err(invalid(mid, Path::new(mid), "mission does not belong to project").into());
        }
        let target_folders = mission_target_folders(state, mid);
        if !target_folders.is_empty() {
            return select_targets(
                project,
                sql,
                configured,
                state_dir,
                project_id,
                target_folders,
            );
        }
    }

    if let Some(ws) = project
        .workspace_ref
        .as_ref()
        .filter(|ws| !ws.id.trim().is_empty())
    {
        if let Some(folder) = configured(&ws.id) {
            return Ok(SelectedFolder::Configured(&ws.id, folder));
        }
        return match ws.kind.as_str() {
            REPO_BINDING_KIND => {
                check_stored_binding(project_id, &ws.id, sql, state_dir, "repo")?;
                Ok(SelectedFolder::RepoBinding(&ws.id))
            }
            DIR_BINDING_KIND => {
                check_stored_binding(project_id, &ws.id, sql, state_dir, "dir")?;
                Ok(SelectedFolder::DirBinding(&ws.id))
            }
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
    let tracked = read_tracked(ledger.conn(), project_id, project_id, state_dir)?;
    if tracked.is_empty() {
        return Err(no_workspace().into());
    }
    Ok(SelectedFolder::Tracked(tracked))
}

fn select_targets<'s>(
    project: &'s v1::Project,
    sql: Option<&Connection>,
    configured: impl Fn(&str) -> Option<Option<PathBuf>>,
    state_dir: Option<&Path>,
    project_id: &str,
    folders: &'s [String],
) -> Result<SelectedFolder<'s>, SelectionError> {
    let primary = &folders[0];
    let primary_path = Path::new(primary);
    let state_dir = state_dir.ok_or_else(|| {
        invalid(
            primary,
            primary_path,
            "no daemon state dir to fence multirepo target folders",
        )
    })?;
    let ledger = open_ledger_ro(sql, state_dir, primary, primary_path, "multirepo ledger")?;
    let tracked = read_tracked(ledger.conn(), project_id, primary, primary_path)?;
    let (bound, bound_error) = match crate::docs::bound_root(ledger.conn(), project_id) {
        Ok(bound) => (bound, None),
        Err(error) => (None, Some(error)),
    };
    let workspace_id = target_workspace_id(project);
    let configured = workspace_id.and_then(configured).flatten();
    let outside = |allowed: Vec<String>| {
        folders
            .iter()
            .find(|raw| !allowed.contains(&akort_proto::normalize_folder_path(raw)))
    };
    let refused = outside(target_candidates(
        bound.as_deref(),
        configured.as_deref(),
        &tracked,
    ));
    match (refused, bound_error) {
        (None, _) => {
            let through_workspace = outside(target_candidates(bound.as_deref(), None, &tracked))
                .map(String::as_str)
                .zip(workspace_id);
            Ok(SelectedFolder::MissionTargets {
                folders,
                tracked,
                through_workspace,
            })
        }
        // The unread binding could have been the one that allows this folder.
        (Some(raw), Some(error)) => Err(unreadable(raw, Path::new(raw), "bound root", error)),
        (Some(raw), None) => Err(ineligible_target(raw).into()),
    }
}

pub(super) fn ineligible_target(folder: &str) -> WorkspaceError {
    invalid(
        folder,
        Path::new(folder),
        "target folder is not in the project's persisted tracked folders, configured workspace, or bound root",
    )
}

/// The workspace whose configured folder a mission of `project` may target.
pub(crate) fn target_workspace_id(project: &v1::Project) -> Option<&str> {
    project
        .workspace_ref
        .as_ref()
        .filter(|ws| ws.kind == WORKSPACE_REF_KIND && !ws.id.trim().is_empty())
        .map(|ws| ws.id.as_str())
}

/// Every folder a mission may target, normalized and without repeats: bound root, configured folder, tracked folders.
pub(crate) fn target_candidates(
    bound: Option<&Path>,
    configured: Option<&Path>,
    tracked: &[v1::TrackedFolder],
) -> Vec<String> {
    let roots = [bound, configured].into_iter().flatten();
    let roots = roots.filter_map(|root| strip_windows_verbatim(root).to_str().map(str::to_owned));
    let mut candidates = Vec::new();
    for folder in roots.chain(tracked.iter().map(|folder| folder.path.clone())) {
        let folder = akort_proto::normalize_folder_path(&folder);
        if !folder.is_empty() && !candidates.contains(&folder) {
            candidates.push(folder);
        }
    }
    candidates
}

fn check_stored_binding(
    project_id: &str,
    root: &str,
    sql: Option<&Connection>,
    state_dir: Option<&Path>,
    label: &str,
) -> Result<(), SelectionError> {
    let path = Path::new(root);
    let state_dir = state_dir.ok_or_else(|| {
        invalid(
            root,
            path,
            &format!("no daemon state dir to fence a {label} binding"),
        )
    })?;
    let what = format!("{label} binding");
    let ledger = open_ledger_ro(sql, state_dir, root, path, &what)?;
    let stored = crate::docs::bound_root(ledger.conn(), project_id)
        .map_err(|error| unreadable(root, path, &what, error))?;
    if stored.as_deref() != Some(path) {
        let reason = format!("not the project's stored {what}");
        return Err(invalid(root, path, &reason).into());
    }
    Ok(())
}

fn read_tracked(
    ledger: &Connection,
    project_id: &str,
    id: &str,
    path: &Path,
) -> Result<Vec<v1::TrackedFolder>, SelectionError> {
    crate::projects::read_project_settings(ledger, project_id)
        .map_err(|error| unreadable(id, path, "project_tracked_folders", error))
        .map(|settings| settings.map(|s| s.tracked_folders).unwrap_or_default())
}

fn bound_root(
    project_id: &str,
    sql: Option<&Connection>,
    state_dir: Option<&Path>,
) -> Result<Option<PathBuf>, SelectionError> {
    let Some(state_dir) = state_dir else {
        return Ok(None);
    };
    let ledger = open_ledger_ro(sql, state_dir, project_id, state_dir, "bound root ledger")?;
    crate::docs::bound_root(ledger.conn(), project_id)
        .map_err(|error| unreadable(project_id, state_dir, "bound root", error))
}

/// The folder launch would use for `mission_id`, not checked on disk; `None` when launch would refuse for certain.
pub fn launch_folder(
    state: &DaemonState,
    sql: &Connection,
    configured: &ConfiguredFolders,
    project_id: &str,
    mission_id: &str,
) -> Result<Option<PathBuf>, rusqlite::Error> {
    // An open connection means the state folder is never read here; it only has to be present.
    let state_dir = Some(Path::new(""));
    let selected = select_folder(
        state,
        Some(sql),
        |id| configured.get(id).cloned(),
        state_dir,
        project_id,
        Some(mission_id),
    );
    let normalized = |path: &str| PathBuf::from(akort_proto::normalize_folder_path(path));
    let folder = match selected {
        Ok(SelectedFolder::MissionTargets { folders, .. }) => Some(normalized(&folders[0])),
        Ok(SelectedFolder::Configured(_, folder)) => folder,
        Ok(SelectedFolder::RepoBinding(root) | SelectedFolder::DirBinding(root)) => {
            Some(root.into())
        }
        Ok(SelectedFolder::BoundRoot(root)) => Some(root),
        Ok(SelectedFolder::Tracked(folders)) => Some(normalized(&folders[0].path)),
        Ok(SelectedFolder::Unbound(_)) => None,
        Err(SelectionError::Ledger { cause, .. }) => return Err(*cause),
        Err(SelectionError::Refused(error)) => {
            tracing::warn!(
                code = "launch_folder_refused",
                mission_id,
                %error,
                "launch has no folder for this mission"
            );
            None
        }
    };
    Ok(folder.map(|folder| strip_windows_verbatim(&folder)))
}
