//! Where the worktree of a job lies, and in which repository.

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

use akort_daemon_workspace::docs;
use akort_daemon_workspace::harness::workspace::resolve_mission_or_project_workspace;
use akort_proto::v1;

use super::Trouble;
use super::ledger::Job;
use crate::daemon::AkortDaemon;
use crate::plan_engine::pipelining::git::RepoGit;
use crate::state::{CheckoutState, DaemonState};

pub(super) struct Place {
    pub(super) bound_root: PathBuf,
    /// Root of the worktree.
    pub(super) path: PathBuf,
    /// The folder in it that matches the project's folder.
    pub(super) cwd: PathBuf,
    /// The project's folder; `None` when the place was already stored and needs no source.
    pub(super) launch: Option<PathBuf>,
}

/// A checkout that has existed keeps its place, because its branch lives in that repository.
pub(super) async fn of(daemon: &AkortDaemon, job: &Job) -> Result<Place, Trouble> {
    let checkout = &job.checkout;
    if checkout.state == CheckoutState::Removing || checkout.was_ready {
        return Ok(Place {
            bound_root: PathBuf::from(&checkout.bound_root),
            path: PathBuf::from(&checkout.path),
            cwd: PathBuf::from(&checkout.cwd),
            launch: None,
        });
    }
    for id in [&job.project_id, &job.mission_id, &job.owner] {
        if !is_plain(id) {
            return Err(Trouble::Git(format!("the id {id:?} cannot name a folder")));
        }
    }
    let launch = launch_folder(daemon, job).await?;
    let bound_root = bound_root(daemon, &job.project_id, &launch).await?;
    let inside = launch.strip_prefix(&bound_root).map_err(|_| {
        Trouble::Git(format!(
            "the project folder {} is not inside its repository {}",
            launch.display(),
            bound_root.display()
        ))
    })?;
    let path = if checkout.adopted {
        PathBuf::from(&checkout.path)
    } else {
        own_path(daemon.state_dir(), &job.project_id, &job.owner).await?
    };
    // Joining an empty path would leave a trailing slash.
    let cwd = if inside.as_os_str().is_empty() {
        path.clone()
    } else {
        path.join(inside)
    };
    Ok(Place {
        bound_root,
        path,
        cwd,
        launch: Some(launch),
    })
}

/// The folder launch uses for the mission. The rows are copied, so no lock is held while the disk is read.
async fn launch_folder(daemon: &AkortDaemon, job: &Job) -> Result<PathBuf, Trouble> {
    let (project_id, mission_id) = (job.project_id.clone(), job.mission_id.clone());
    let rows = daemon.read(|state| {
        let mut rows = DaemonState::default();
        if let Some(project) = state.get::<v1::Project>(&project_id) {
            let projects = &mut rows.tables.projects;
            projects.insert(project_id.clone(), project.clone());
        }
        if let Some(mission) = state.get::<v1::Mission>(&mission_id) {
            let missions = &mut rows.tables.missions;
            missions.insert(mission_id.clone(), mission.clone());
        }
        if let Some(meta) = state.internal.missions.get(&mission_id) {
            let missions = &mut rows.internal.missions;
            missions.insert(mission_id.clone(), meta.clone());
        }
        rows
    });
    let workspaces = daemon.workspaces().cloned();
    let state_dir = daemon.state_dir().to_owned();
    let resolved = tokio::task::spawn_blocking(move || {
        resolve_mission_or_project_workspace(
            &rows,
            None,
            workspaces.as_deref(),
            Some(&state_dir),
            &project_id,
            Some(&mission_id),
        )
    })
    .await
    .map_err(|error| Trouble::Git(format!("the project folder could not be read: {error}")))?;
    let folder = resolved
        .map_err(|error| Trouble::Git(format!("the project has no usable folder: {error}")))?;
    canonical(&folder.cwd).await
}

/// The stored binding, or the git top level around the project's folder when there is none or it names a subfolder.
async fn bound_root(
    daemon: &AkortDaemon,
    project_id: &str,
    launch: &Path,
) -> Result<PathBuf, Trouble> {
    let project_id = project_id.to_owned();
    let stored = daemon
        .query_ledger(move |sql| Ok(docs::bound_root(sql, &project_id)?))
        .await?;
    if let Some(stored) = stored {
        let root = canonical(&stored).await?;
        if is_repository(&root).await? {
            return Ok(root);
        }
    }
    let root = canonical(&RepoGit::top_level(launch).await?).await?;
    if is_repository(&root).await? {
        return Ok(root);
    }
    Err(Trouble::Git(format!(
        "{} is not a git repository",
        root.display()
    )))
}

/// `false` without a `.git`; an error when it is there but not a real directory, as in a linked worktree.
async fn is_repository(root: &Path) -> Result<bool, Trouble> {
    let git = root.join(".git");
    match tokio::fs::symlink_metadata(&git).await {
        Ok(found) if found.is_dir() => Ok(true),
        Ok(_) => Err(Trouble::Git(format!(
            "{} is not a directory; a linked worktree or submodule cannot host worktrees for agents, use a shared mission",
            git.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Trouble::Git(format!("{}: {error}", git.display()))),
    }
}

/// `<state_dir>-worktrees/<project_id>/<agent_id>`; both ids are plain names.
async fn own_path(state_dir: &Path, project_id: &str, owner: &str) -> Result<PathBuf, Trouble> {
    let mut root: OsString = canonical(state_dir).await?.into_os_string();
    root.push("-worktrees");
    Ok(PathBuf::from(root).join(project_id).join(owner))
}

/// Whether `id` is exactly one ordinary path component.
pub(super) fn is_plain(id: &str) -> bool {
    let mut parts = Path::new(id).components();
    let first = parts.next();
    matches!(first, Some(Component::Normal(name)) if name == id) && parts.next().is_none()
}

pub(super) async fn canonical(path: &Path) -> Result<PathBuf, Trouble> {
    tokio::fs::canonicalize(path)
        .await
        .map_err(|error| Trouble::Git(format!("{}: {error}", path.display())))
}
