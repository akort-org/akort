use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use akort_daemon_kernel::fsutil::{
    Uncontained, contained_dir, contained_repo, strip_windows_verbatim,
};
use akort_daemon_workspace::docs::{REPO_BINDING_KIND, RepoRoot, canonical_repo_root};
use akort_daemon_workspace::harness::workspace::DIR_BINDING_KIND;
use akort_daemon_workspace::projects::open_folder::{
    AdmittedFolder, OldPath, OtherPath, other_bound_paths,
};
use akort_daemon_workspace::projects::{AdmittedProjectFolders, admit_tracked_folders};
use akort_host_fs::discovery::normalize_workspace_key;
use akort_host_fs::folder_key::folder_key;
use akort_host_fs::worktree::{
    FolderAt, GitCheckoutKind, folder_at, inspect_git_checkout, is_agent_scratch_workspace,
};
use akort_proto::v1;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::{Rejection, invalid, not_found, unsupported};

const SCRATCH: &str = "An agent's scratch folder cannot be opened as a project.";
const UNCHECKABLE: &str =
    "A folder with control characters in its path cannot be opened as a project.";
const NO_HOME: &str = "This host has no home folder that ~ could stand for.";
const NOT_OPENABLE: &str =
    "This is not a folder, or it holds or lies in the folder where Akort keeps its own data.";
const NO_MAIN_REPOSITORY: &str =
    "The main repository of this git worktree cannot be found or opened.";

async fn off_writer<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, Rejection> + Send + 'static,
) -> Result<T, Rejection> {
    tokio::task::spawn_blocking(read)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(reason = "folder_admission_failed", %error, "reading a folder did not finish");
            Err(unsupported())
        })
}

async fn admit_folders_off_writer(
    daemon: &AkortDaemon,
    folders: Vec<v1::TrackedFolder>,
) -> Result<Option<Vec<v1::TrackedFolder>>, Rejection> {
    let state_dir = daemon.state_dir().to_path_buf();
    off_writer(move || {
        admit_tracked_folders(&state_dir, &folders)
            .map(Some)
            .map_err(|_| invalid())
    })
    .await
}

pub async fn admit_upsert_project(
    daemon: &AkortDaemon,
    _actor: &Actor,
    req: &v1::UpsertProjectRequest,
) -> AdmittedProjectFolders {
    let folders = match req.settings.as_ref() {
        Some(settings) => admit_folders_off_writer(daemon, settings.tracked_folders.clone()).await,
        None => Ok(None),
    };
    AdmittedProjectFolders {
        folders,
        resources: daemon.resources().cloned(),
    }
}

pub async fn admit_update_project(
    daemon: &AkortDaemon,
    _actor: &Actor,
    req: &v1::UpdateProjectRequest,
) -> AdmittedProjectFolders {
    let folders = if req.set_tracked_folders {
        admit_folders_off_writer(daemon, req.tracked_folders.clone()).await
    } else {
        Ok(None)
    };
    AdmittedProjectFolders {
        folders,
        resources: daemon.resources().cloned(),
    }
}

pub async fn admit_open_folder(
    daemon: &AkortDaemon,
    _actor: &Actor,
    req: &v1::OpenFolderRequest,
) -> Result<AdmittedFolder, Rejection> {
    let given = expand_home(&req.path, daemon.user_home())?;
    let state_dir = daemon.state_dir().to_path_buf();
    let mut folder = off_writer(move || read_folder(&given, &state_dir)).await?;
    let root = folder.root.clone();
    let paths = daemon
        .query_ledger(move |sql| Ok(other_bound_paths(sql, &root)?))
        .await
        .map_err(|error| {
            tracing::warn!(reason = "bound_folders_unread", %error, "refusing to open a folder");
            unsupported()
        })?;
    if !paths.is_empty() {
        let root = PathBuf::from(&folder.root.root);
        let look = move || paths.into_iter().map(|path| look_at(path, &root)).collect();
        folder.other_paths = off_writer(look).await?;
    }
    Ok(folder)
}

pub async fn admit_set_project_repo(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    req: &v1::SetProjectRepoRequest,
) -> Result<RepoRoot, Rejection> {
    let given = req.repo_root.clone();
    off_writer(move || read_repo_root(&given)).await
}

/// What `SetProjectRepo` decides from: the canonical git root that `given` names, and its key.
pub fn read_repo_root(given: &str) -> Result<RepoRoot, Rejection> {
    keyed(&canonical_repo_root(given)?)
}

/// `~` and `~/...` under `home`; every other path unchanged.
fn expand_home(path: &str, home: Option<&Path>) -> Result<PathBuf, Rejection> {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(std::path::is_separator) => {
            let home = home.ok_or_else(|| invalid().with_reason(NO_HOME))?;
            Ok(home.join(rest.trim_start_matches(std::path::is_separator)))
        }
        _ => Ok(PathBuf::from(path)),
    }
}

/// Looks at the folder itself and its git metadata, never at what else it contains.
fn read_folder(given: &Path, state_dir: &Path) -> Result<AdmittedFolder, Rejection> {
    if !given.is_absolute() {
        return Err(invalid());
    }
    // As typed, only for a link that lies in scratch; where the folder really is decides below.
    refuse_known_scratch(given)?;
    // The containment check refuses links, so the owner's spelling is resolved before it.
    let canonical = std::fs::canonicalize(given).map_err(|error| match error.kind() {
        ErrorKind::NotFound => not_found(),
        _ => invalid(),
    })?;
    let canonical = strip_windows_verbatim(&canonical);
    refuse_scratch(&canonical)?;
    let folder = contained_dir(&canonical, state_dir).map_err(refused)?;
    let (root, binding_kind) = match main_repository(&folder)? {
        Some(main) => {
            let main = contained_repo(&main, state_dir).map_err(refused)?;
            refuse_scratch(&main)?;
            (main, REPO_BINDING_KIND)
        }
        None if contained_repo(&folder, state_dir).is_ok() => (folder, REPO_BINDING_KIND),
        None => (folder, DIR_BINDING_KIND),
    };
    Ok(AdmittedFolder {
        root: keyed(&root)?,
        binding_kind,
        other_paths: Vec::new(),
    })
}

/// Compares the folders themselves, because two mounted copies of one disk have the same keys.
fn look_at(path: String, root: &Path) -> Result<OtherPath, Rejection> {
    let found = folder_at(Path::new(&path), root).map_err(|error| {
        tracing::warn!(root = %root.display(), ?error, "refusing a folder that cannot be opened any more");
        invalid()
    })?;
    let state = match found {
        FolderAt::Same => OldPath::HoldsFolder,
        FolderAt::Another | FolderAt::Gone => OldPath::LeftByFolder,
        FolderAt::Unreadable(error) => {
            tracing::warn!(
                reason = "old_folder_unread",
                path,
                ?error,
                "a project's folder could not be read"
            );
            OldPath::Unreadable
        }
    };
    Ok(OtherPath { path, state })
}

/// Takes a resolved path. One that the scratch check cannot read is refused, because that check then answers "not scratch".
fn refuse_scratch(path: &Path) -> Result<(), Rejection> {
    if path.to_str().and_then(normalize_workspace_key).is_none() {
        return Err(invalid().with_reason(UNCHECKABLE));
    }
    refuse_known_scratch(path)
}

fn refuse_known_scratch(path: &Path) -> Result<(), Rejection> {
    let path = path.to_str().ok_or_else(invalid)?;
    if is_agent_scratch_workspace(path) {
        return Err(invalid().with_reason(SCRATCH));
    }
    Ok(())
}

fn refused(reason: Uncontained) -> Rejection {
    match reason {
        Uncontained::Invalid => invalid().with_reason(NOT_OPENABLE),
        Uncontained::Missing => not_found(),
    }
}

/// The main repository of the linked worktree that holds `folder`, if one does.
fn main_repository(folder: &Path) -> Result<Option<PathBuf>, Rejection> {
    match inspect_git_checkout(folder) {
        Ok(GitCheckoutKind::None | GitCheckoutKind::Standalone) => Ok(None),
        Ok(GitCheckoutKind::LinkedWorktree {
            main_repo_root: Some(main),
        }) => Ok(Some(strip_windows_verbatim(Path::new(&main)))),
        other => {
            tracing::warn!(folder = %folder.display(), found = ?other, "refusing a folder without a readable main repository");
            Err(invalid().with_reason(NO_MAIN_REPOSITORY))
        }
    }
}

fn keyed(root: &Path) -> Result<RepoRoot, Rejection> {
    let folder_key = folder_key(root).map_err(|error| {
        tracing::warn!(root = %root.display(), %error, "refusing a folder that cannot be identified");
        invalid()
    })?;
    if folder_key.is_none() {
        tracing::warn!(
            reason = "folder_key_unavailable",
            root = %root.display(),
            "this file system gives a folder no identity; the project is found by its path only"
        );
    }
    Ok(RepoRoot {
        root: root.to_str().ok_or_else(invalid)?.to_owned(),
        folder_key,
    })
}
