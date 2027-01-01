//! Opens a folder as a project, or finds the project it already is. Decides only from what the admission read.

use super::*;
use crate::docs::{RepoRoot, bind_repo, record_folder_key};
use crate::error::{gate_blocked, revision_conflict};

const PROJECTS: &str = "projects";
const CHANGED: &str = "The folder changed while it was being opened, try again.";
const OLD_PATH_UNREAD: &str =
    "A project may already have this folder at another path, but that path could not be read.";

/// A folder that may be a project, as its admission read it from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedFolder {
    pub root: RepoRoot,
    /// `REPO_BINDING_KIND` or `DIR_BINDING_KIND`.
    pub binding_kind: &'static str,
    /// Every other path that a project had for this folder's key when the admission looked.
    pub other_paths: Vec<OtherPath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherPath {
    pub path: String,
    pub state: OldPath,
}

/// What the admission saw at a project's path while it held the opened folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldPath {
    /// The opened folder itself, as with a second mount.
    HoldsFolder,
    /// Nothing or another folder. Known limit: a second mounted copy of a disk cannot be opened while the first is known.
    LeftByFolder,
    Unreadable,
}

/// The paths other than its own that projects have for `folder`.
pub fn other_bound_paths(sql: &Connection, folder: &RepoRoot) -> rusqlite::Result<Vec<String>> {
    sql.prepare(
        "SELECT DISTINCT repo_root FROM project_repo_bindings WHERE folder_key = ?1 AND repo_root <> ?2",
    )?
    .query_map(params![folder.folder_key, folder.root], |row| row.get(0))?
    .collect()
}

/// `ProjectService.OpenFolder` (OwnerOnly): two spellings of one folder meet here, in the writer, and get one project.
pub fn open_folder(
    tx: &mut Tx,
    _request: &v1::OpenFolderRequest,
    admitted: Result<AdmittedFolder, Rejection>,
) -> Decision {
    let folder = admitted?;
    match project_of(tx, &folder)? {
        Some((id, project)) => reopen(tx, &id, project),
        None => create(tx, &folder),
    }
}

/// The project bound to this path, else to this folder by another path that still holds it. Every doubt refuses.
fn project_of(
    tx: &Tx,
    folder: &AdmittedFolder,
) -> Result<Option<(String, v1::Project)>, Rejection> {
    let RepoRoot { root, folder_key } = &folder.root;
    let bound = || -> rusqlite::Result<Vec<(String, String)>> {
        tx.sql()
            .prepare(
                "SELECT project_id, repo_root FROM project_repo_bindings WHERE repo_root = ?1 OR folder_key = ?2
                 ORDER BY repo_root <> ?1, project_id",
            )?
            .query_map(params![root, folder_key], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect()
    };
    let (mut held, mut unread, mut left) = (None, None, None);
    for (id, path) in bound().map_err(sql_failed)? {
        let Some(project) = tx.get::<v1::Project>(&id).cloned() else {
            tracing::warn!(
                reason = "binding_without_project",
                project = %id,
                "a folder is bound to a project that does not exist; the binding is passed over"
            );
            continue;
        };
        if path == *root {
            record_folder_key(tx, &folder.root)?;
            return Ok(Some((id, project)));
        }
        let seen = folder.other_paths.iter().find(|other| other.path == path);
        match seen.map(|other| other.state) {
            None => {
                return Err(revision_conflict(revision(&project.r#ref)).with_reason(CHANGED));
            }
            Some(OldPath::HoldsFolder) => {
                held.get_or_insert((id, project));
            }
            Some(OldPath::Unreadable) => {
                unread.get_or_insert_with(|| blocked_by(&project).with_reason(OLD_PATH_UNREAD));
            }
            Some(OldPath::LeftByFolder) => {
                left.get_or_insert_with(|| moved(project, path));
            }
        }
    }
    match (held, unread.or(left)) {
        (None, Some(refusal)) => Err(refusal),
        (held, _) => Ok(held),
    }
}

fn blocked_by(project: &v1::Project) -> Rejection {
    gate_blocked(project.r#ref.clone().unwrap_or_default(), 1)
}

fn moved(project: v1::Project, old_path: String) -> Rejection {
    blocked_by(&project).with_moved_folder(v1::MovedFolder {
        project: project.r#ref,
        project_name: project.name,
        old_path,
    })
}

fn reopen(tx: &mut Tx, project_id: &str, mut project: v1::Project) -> Decision {
    let stored = match project.settings.clone() {
        Some(settings) => Some(settings),
        None => read_project_settings(tx.sql(), project_id).map_err(sql_failed)?,
    };
    match stored {
        Some(mut settings) if settings.archived => {
            settings.archived = false;
            let rev = bump(&mut project.r#ref);
            persist_project(tx, project_id, project, settings, rev)
        }
        _ => Ok(Accepted::completed(revision(&project.r#ref), project.r#ref)),
    }
}

fn create(tx: &mut Tx, folder: &AdmittedFolder) -> Decision {
    let RepoRoot { root, folder_key } = &folder.root;
    let base = Path::new(root).file_name().and_then(|name| name.to_str());
    let name = validate_bounded_text(base.unwrap_or(root), MAX_PROJECT_NAME_BYTES, true)
        .map_err(|refused| refused.with_reason("The folder's name cannot name a project."))?;
    let id = next_project_id(tx);
    bind_repo(tx, &id, folder.binding_kind, root, folder_key.as_deref())?;
    let project_ref = tx.make_ref(PROJECTS, &id, 1);
    let project = v1::Project {
        r#ref: Some(project_ref.clone()),
        name,
        workspace_ref: Some(tx.make_ref(folder.binding_kind, root, 0)),
        created_at: Some(ts(tx.now)),
        settings: None,
    };
    tx.put(project);
    Ok(Accepted::completed(1, Some(project_ref)))
}
