use std::io;
use std::path::{Path, PathBuf};

use akort_daemon_mission::mission::AdmittedMission;
use akort_daemon_mission::mission::rotation::apply_rotation_in_tx;
use akort_daemon_plan_engine::plan_engine::pipelining::git::RepoGit;
use akort_daemon_workspace::docs;
use akort_daemon_workspace::harness::workspace::resolve_mission_or_project_workspace;
use akort_proto::v1::{self, IssueCode};
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue, issue_status};
use crate::state::DaemonState;

#[cfg(test)]
mod tests;

pub(crate) async fn admit_create_mission(
    daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    request: &v1::CreateMissionRequest,
) -> AdmittedMission {
    let workspaces = daemon.workspaces().cloned();
    if request.worktree_policy != Some(v1::WorktreePolicy::IsolatedPerLane as i32) {
        return AdmittedMission {
            workspaces,
            refusal: None,
        };
    }
    if request.target_folders.len() > 1 {
        let shown = request.target_folders.join(", ");
        return AdmittedMission {
            workspaces,
            refusal: Some(refuse_isolated(format!(
                "isolated worktrees require a single target folder, got {} ({shown}); use a shared mission instead",
                request.target_folders.len()
            ))),
        };
    }
    let project_id = request
        .meta
        .as_ref()
        .and_then(|meta| meta.target.as_ref())
        .and_then(|target| target.project_id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let Some(folder) =
        resolve_admit_folder(daemon, project_id.as_deref(), &request.target_folders).await
    else {
        return AdmittedMission {
            workspaces,
            refusal: None,
        };
    };
    let refusal = check_isolated_folder(daemon, project_id.as_deref(), &folder)
        .await
        .err();
    AdmittedMission {
        workspaces,
        refusal,
    }
}

async fn resolve_admit_folder(
    daemon: &AkortDaemon,
    project_id: Option<&str>,
    target_folders: &[String],
) -> Option<PathBuf> {
    if let Some(raw) = target_folders.first() {
        let normalized = akort_proto::normalize_folder_path(raw);
        return match tokio::fs::canonicalize(&normalized).await {
            Ok(path) => Some(path),
            Err(error) => {
                tracing::warn!(
                    code = "mission_admit_folder_unresolved",
                    project_id = project_id.unwrap_or(""),
                    folder = %normalized,
                    %error,
                    "isolated mission target folder could not be resolved at creation"
                );
                None
            }
        };
    }
    let Some(project_id) = project_id else {
        tracing::warn!(
            code = "mission_admit_folder_unresolved",
            "isolated mission has no project_id to resolve a folder at creation"
        );
        return None;
    };
    let rows = daemon.read(|state| {
        let mut rows = DaemonState::default();
        if let Some(project) = state.get::<v1::Project>(project_id) {
            rows.tables
                .projects
                .insert(project_id.to_owned(), project.clone());
        }
        rows
    });
    let workspaces = daemon.workspaces().cloned();
    let state_dir = daemon.state_dir().to_owned();
    let pid = project_id.to_owned();
    let resolved = tokio::task::spawn_blocking(move || {
        resolve_mission_or_project_workspace(
            &rows,
            None,
            workspaces.as_deref(),
            Some(&state_dir),
            &pid,
            None,
        )
    })
    .await;
    let cwd = match resolved {
        Ok(Ok(folder)) => folder.cwd,
        Ok(Err(error)) => {
            tracing::warn!(
                code = "mission_admit_folder_unresolved",
                %project_id,
                %error,
                "isolated mission project folder could not be resolved at creation"
            );
            return None;
        }
        Err(error) => {
            tracing::warn!(
                code = "mission_admit_folder_unresolved",
                %project_id,
                %error,
                "isolated mission project folder lookup failed at creation"
            );
            return None;
        }
    };
    match tokio::fs::canonicalize(&cwd).await {
        Ok(path) => Some(path),
        Err(error) => {
            tracing::warn!(
                code = "mission_admit_folder_unresolved",
                %project_id,
                folder = %cwd.display(),
                %error,
                "isolated mission project folder could not be canonicalized at creation"
            );
            None
        }
    }
}

async fn check_isolated_folder(
    daemon: &AkortDaemon,
    project_id: Option<&str>,
    folder: &Path,
) -> Result<(), Rejection> {
    let stored = match project_id {
        Some(project_id) => {
            let pid = project_id.to_owned();
            match daemon
                .query_ledger(move |sql| Ok(docs::bound_root(sql, &pid)?))
                .await
            {
                Ok(stored) => stored,
                Err(error) => {
                    tracing::warn!(
                        code = "mission_admit_bound_root_unreadable",
                        %project_id,
                        %error,
                        "could not read project repo binding at mission creation"
                    );
                    None
                }
            }
        }
        None => None,
    };
    let mut bound_root = None;
    if let Some(stored) = stored {
        let root = tokio::fs::canonicalize(&stored).await.map_err(|error| {
            refuse_isolated(format!(
                "the project repository {} for {} cannot be opened ({error}); use a shared mission instead",
                stored.display(),
                folder.display()
            ))
        })?;
        if is_repository(&root, folder).await? {
            bound_root = Some(root);
        }
    }
    let bound_root = match bound_root {
        Some(root) => root,
        None => {
            let top = RepoGit::top_level(folder).await.map_err(|_| {
                refuse_isolated(format!(
                    "{} is not in a git repository; isolated worktrees require a git repository, use a shared mission instead",
                    folder.display()
                ))
            })?;
            let root = tokio::fs::canonicalize(&top).await.map_err(|error| {
                refuse_isolated(format!(
                    "{} could not be resolved ({error}); use a shared mission instead",
                    folder.display()
                ))
            })?;
            if !is_repository(&root, folder).await? {
                return Err(refuse_isolated(format!(
                    "{} is not in a git repository; isolated worktrees require a git repository, use a shared mission instead",
                    folder.display()
                )));
            }
            root
        }
    };
    if folder.strip_prefix(&bound_root).is_err() {
        return Err(refuse_isolated(format!(
            "{} lies outside the project's bound repository {}; isolated worktrees require a folder inside the bound repository, use a shared mission instead",
            folder.display(),
            bound_root.display()
        )));
    }
    let git = RepoGit::open(&bound_root).await.map_err(|error| {
        refuse_isolated(format!(
            "git cannot open repository {} for {} ({}); use a shared mission instead",
            bound_root.display(),
            folder.display(),
            error.stderr
        ))
    })?;
    git.resolve_base(folder).await.map_err(|error| {
        refuse_isolated(format!(
            "{} cannot host isolated worktrees ({}); commit at least once or use a shared mission instead",
            folder.display(),
            error.stderr
        ))
    })?;
    Ok(())
}

async fn is_repository(root: &Path, folder: &Path) -> Result<bool, Rejection> {
    let git = root.join(".git");
    match tokio::fs::symlink_metadata(&git).await {
        Ok(found) if found.is_dir() => Ok(true),
        Ok(_) => Err(refuse_isolated(format!(
            "{} has {} which is not a real .git directory (linked worktree or submodule); isolated worktrees cannot run here, use a shared mission instead",
            folder.display(),
            git.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(refuse_isolated(format!(
            "cannot inspect {} for {} ({error}); use a shared mission instead",
            git.display(),
            folder.display()
        ))),
    }
}

fn refuse_isolated(reason: String) -> Rejection {
    issue(IssueCode::GateBlocked).with_reason(&reason)
}

impl AkortDaemon {
    /// Applies a Pending rotation intent once the turn settled (harness hook H3).
    pub async fn apply_rotation(&self, agent_id: &str, rotation_gen: u64) -> Result<(), Status> {
        let agent = agent_id.to_owned();
        self.host(move |tx| apply_rotation_in_tx(tx, &agent, rotation_gen))
            .await?
            .map(|_| ())
            .map_err(issue_status)
    }
}
