pub mod favicon;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use akort_proto::{
    MAX_TRACKED_FOLDER_NAME_BYTES, MAX_TRACKED_FOLDER_PATH_BYTES, MAX_TRACKED_FOLDERS, v1,
};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use crate::clock::ts;
use crate::daemon::{Actor, AkortDaemon};
use crate::docs::{REPO_BINDING_KIND, bound_root};
use crate::error::{Rejection, invalid, not_found, unsupported};
use crate::harness::workspace::{DIR_BINDING_KIND, WorkspaceResolver};
use crate::import::{Uncontained, contained_path, contained_repo, strip_windows_verbatim};
use crate::mission::{bump, expect_revision, required, revision, target};
use crate::state::DaemonState;
use crate::storage::{Accepted, Decision, Tx};

pub const MAX_PROJECT_NAME_BYTES: usize = 256;
pub const MAX_PROJECT_ID_BYTES: usize = 256;
pub const WORKSPACE_REF_KIND: &str = "workspaces";

pub struct AdmittedProjectFolders(pub Result<Option<Vec<v1::TrackedFolder>>, Rejection>);

pub fn next_project_id(tx: &mut Tx) -> String {
    let limit = tx.rows::<v1::Project>().len().saturating_add(1);
    for _ in 0..limit {
        let id = tx.next_id("project");
        if tx.get::<v1::Project>(&id).is_none() {
            return id;
        }
    }
    unreachable!("strictly increasing sequence must find a free project id within rows.len() + 1")
}

pub(crate) fn verify_admitted_dir(path: &Path, state_dir: &Path) -> Result<PathBuf, Uncontained> {
    let canonical = contained_path(path, state_dir)?;
    if !std::fs::symlink_metadata(&canonical).is_ok_and(|meta| meta.is_dir()) {
        return Err(Uncontained::Invalid);
    }
    Ok(canonical)
}

fn sql_failed(error: rusqlite::Error) -> Rejection {
    tracing::warn!(%error, "project_settings sqlite write failed");
    unsupported()
}

fn validate_bounded_text(raw: &str, max: usize, trim: bool) -> Result<String, Rejection> {
    let val = if trim { raw.trim() } else { raw };
    if val.is_empty()
        || (!trim && val != raw.trim())
        || val.len() > max
        || val.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    Ok(val.to_owned())
}

fn validate_workspace_ref(ws: &v1::Ref, existing: Option<&v1::Ref>) -> Result<(), Rejection> {
    if ws.id.trim().is_empty() {
        return Err(invalid());
    }
    if matches!(ws.kind.as_str(), REPO_BINDING_KIND | DIR_BINDING_KIND) && existing != Some(ws) {
        return Err(invalid());
    }
    Ok(())
}

fn normalize_and_validate_settings(settings: &mut v1::ProjectSettings) -> Result<(), Rejection> {
    akort_proto::validate_project_settings(settings).map_err(|_| invalid())?;
    for folder in &mut settings.tracked_folders {
        let name = akort_proto::normalize_tracked_folder_name(&folder.path, &folder.name);
        folder.name = validate_bounded_text(&name, MAX_TRACKED_FOLDER_NAME_BYTES, false)?;
    }
    Ok(())
}

fn icon_columns(icon: Option<&v1::ProjectIcon>) -> (Option<&str>, Option<&str>, Option<&str>) {
    match icon.and_then(|i| i.kind.as_ref()) {
        Some(v1::project_icon::Kind::Lucide(l)) => (
            Some("lucide"),
            Some(l.name.as_str()),
            Some(l.color.as_str()),
        ),
        Some(v1::project_icon::Kind::Emoji(e)) => (
            Some("emoji"),
            Some(e.emoji.as_str()),
            Some(e.color.as_str()),
        ),
        Some(v1::project_icon::Kind::Monogram(m)) => (
            Some("monogram"),
            Some(m.text.as_str()),
            Some(m.color.as_str()),
        ),
        None => (None, None, None),
    }
}

fn icon_from_columns(
    kind: Option<String>,
    value: Option<String>,
    color: Option<String>,
) -> Option<v1::ProjectIcon> {
    let (Some(kind), Some(value), Some(color)) = (kind, value, color) else {
        return None;
    };
    let variant = match kind.as_str() {
        "lucide" => v1::project_icon::Kind::Lucide(v1::ProjectIconLucide { name: value, color }),
        "emoji" => v1::project_icon::Kind::Emoji(v1::ProjectIconEmoji {
            emoji: value,
            color,
        }),
        "monogram" => {
            v1::project_icon::Kind::Monogram(v1::ProjectIconMonogram { text: value, color })
        }
        _ => return None,
    };
    Some(v1::ProjectIcon {
        kind: Some(variant),
    })
}

pub fn write_project_settings(
    sql: &Connection,
    project_id: &str,
    settings: &v1::ProjectSettings,
    now: DateTime<Utc>,
) -> Result<(), rusqlite::Error> {
    let (icon_kind, icon_value, icon_color) = icon_columns(settings.icon.as_ref());
    sql.execute(
        "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, favicon_path, archived, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (project_id) DO UPDATE SET
           icon_kind = excluded.icon_kind, icon_value = excluded.icon_value, icon_color = excluded.icon_color,
           favicon_path = excluded.favicon_path, archived = excluded.archived, updated_at = excluded.updated_at",
        params![
            project_id,
            icon_kind,
            icon_value,
            icon_color,
            settings.favicon_path,
            i64::from(settings.archived),
            now.to_rfc3339(),
        ],
    )?;
    sql.execute(
        "DELETE FROM project_tracked_folders WHERE project_id = ?1",
        params![project_id],
    )?;
    for (ordinal, folder) in settings.tracked_folders.iter().enumerate() {
        let name = akort_proto::normalize_tracked_folder_name(&folder.path, &folder.name);
        sql.execute(
            "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES (?1, ?2, ?3, ?4)",
            params![project_id, ordinal as i64, folder.path, name],
        )?;
    }
    Ok(())
}

type ProjectSettingsRow = (Option<String>, Option<String>, Option<String>, String, i64);

pub fn read_project_settings(
    sql: &Connection,
    project_id: &str,
) -> Result<Option<v1::ProjectSettings>, rusqlite::Error> {
    let row: Option<ProjectSettingsRow> = sql
        .query_row(
            "SELECT icon_kind, icon_value, icon_color, favicon_path, archived FROM project_settings WHERE project_id = ?1",
            params![project_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let mut stmt = sql.prepare(
        "SELECT folder_path, folder_name FROM project_tracked_folders WHERE project_id = ?1 ORDER BY ordinal ASC",
    )?;
    let tracked_folders = stmt
        .query_map(params![project_id], |r| {
            Ok(v1::TrackedFolder {
                path: r.get(0)?,
                name: r.get(1)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    match row {
        None if tracked_folders.is_empty() => Ok(None),
        None => Ok(Some(v1::ProjectSettings {
            tracked_folders,
            ..Default::default()
        })),
        Some((kind, value, color, favicon_path, archived)) => Ok(Some(v1::ProjectSettings {
            icon: icon_from_columns(kind, value, color),
            favicon_path,
            archived: archived != 0,
            tracked_folders,
        })),
    }
}

pub fn delete_project_settings(sql: &Connection, project_id: &str) -> Result<(), rusqlite::Error> {
    sql.execute(
        "DELETE FROM project_tracked_folders WHERE project_id = ?1",
        params![project_id],
    )?;
    sql.execute(
        "DELETE FROM project_settings WHERE project_id = ?1",
        params![project_id],
    )?;
    Ok(())
}

pub fn admit_tracked_folders(
    state_dir: &Path,
    folders: &[v1::TrackedFolder],
) -> Result<Vec<v1::TrackedFolder>, String> {
    akort_proto::validate_tracked_folders(folders).map_err(|e| e.to_string())?;
    if folders.len() > MAX_TRACKED_FOLDERS {
        return Err(format!("tracked_folders exceeds {MAX_TRACKED_FOLDERS}"));
    }
    let mut admitted = Vec::with_capacity(folders.len());
    let mut seen = HashSet::with_capacity(folders.len());
    for folder in folders {
        if folder.path.contains('\0') {
            return Err("tracked folder path contains NUL".into());
        }
        let norm = akort_proto::normalize_folder_path(&folder.path);
        let canonical = match contained_path(Path::new(&norm), state_dir) {
            Ok(path) => path,
            Err(Uncontained::Missing) => return Err(format!("missing folder: {}", folder.path)),
            Err(Uncontained::Invalid) => return Err(format!("uncontained path: {}", folder.path)),
        };
        if !std::fs::symlink_metadata(&canonical).is_ok_and(|meta| meta.is_dir()) {
            return Err(format!("not a directory: {}", canonical.display()));
        }
        let path_str = canonical
            .to_str()
            .ok_or_else(|| "tracked folder path is not valid UTF-8".to_owned())?
            .to_owned();
        if path_str.len() > MAX_TRACKED_FOLDER_PATH_BYTES || path_str.contains('\0') {
            return Err("canonical tracked folder path exceeds limits".into());
        }
        if !seen.insert(path_str.clone()) {
            return Err(format!("duplicate tracked folder: {path_str}"));
        }
        let name = akort_proto::normalize_tracked_folder_name(&path_str, &folder.name);
        if name.is_empty()
            || name.len() > MAX_TRACKED_FOLDER_NAME_BYTES
            || name.chars().any(char::is_control)
        {
            return Err(format!("invalid tracked folder name for {path_str}"));
        }
        admitted.push(v1::TrackedFolder {
            path: path_str,
            name,
        });
    }
    Ok(admitted)
}

async fn admit_folders_off_writer(
    daemon: &AkortDaemon,
    folders: Vec<v1::TrackedFolder>,
) -> AdmittedProjectFolders {
    let state_dir = daemon.state_dir().to_path_buf();
    match tokio::task::spawn_blocking(move || admit_tracked_folders(&state_dir, &folders)).await {
        Ok(Ok(admitted)) => AdmittedProjectFolders(Ok(Some(admitted))),
        Ok(Err(_)) => AdmittedProjectFolders(Err(invalid())),
        Err(_) => AdmittedProjectFolders(Err(unsupported())),
    }
}

pub async fn admit_upsert_project(
    daemon: &AkortDaemon,
    _actor: &Actor,
    req: &v1::UpsertProjectRequest,
) -> AdmittedProjectFolders {
    match req.settings.as_ref() {
        Some(settings) => admit_folders_off_writer(daemon, settings.tracked_folders.clone()).await,
        None => AdmittedProjectFolders(Ok(None)),
    }
}

pub async fn admit_update_project(
    daemon: &AkortDaemon,
    _actor: &Actor,
    req: &v1::UpdateProjectRequest,
) -> AdmittedProjectFolders {
    if !req.set_tracked_folders {
        return AdmittedProjectFolders(Ok(None));
    }
    admit_folders_off_writer(daemon, req.tracked_folders.clone()).await
}

pub fn upsert_project_admitted(
    tx: &mut Tx,
    req: &v1::UpsertProjectRequest,
    admitted: AdmittedProjectFolders,
) -> Decision {
    upsert_project(tx, req, admitted.0?)
}

pub fn update_project_admitted(
    tx: &mut Tx,
    req: &v1::UpdateProjectRequest,
    admitted: AdmittedProjectFolders,
) -> Decision {
    update_project(tx, req, admitted.0?)
}

fn persist_project(
    tx: &mut Tx,
    project_id: &str,
    mut project: v1::Project,
    mut settings: v1::ProjectSettings,
    rev: u64,
) -> Decision {
    normalize_and_validate_settings(&mut settings)?;
    project.settings = Some(settings.clone());
    let result = project.r#ref.clone();
    tx.put(project);
    write_project_settings(tx.sql(), project_id, &settings, tx.now).map_err(sql_failed)?;
    Ok(Accepted::completed(rev, result))
}

pub fn upsert_project(
    tx: &mut Tx,
    req: &v1::UpsertProjectRequest,
    admitted_folders: Option<Vec<v1::TrackedFolder>>,
) -> Decision {
    let name = validate_bounded_text(&req.name, MAX_PROJECT_NAME_BYTES, true)?;
    let requested_id = match target(&req.meta)?.project_id.as_deref() {
        Some(id) if !id.is_empty() => Some(validate_bounded_text(id, MAX_PROJECT_ID_BYTES, false)?),
        _ => None,
    };

    if let Some(ref project_id) = requested_id
        && let Some(mut project) = tx.get::<v1::Project>(project_id).cloned()
    {
        expect_revision(&req.meta, revision(&project.r#ref))?;
        if let Some(ws) = req.workspace_ref.as_ref() {
            validate_workspace_ref(ws, project.workspace_ref.as_ref())?;
            project.workspace_ref = Some(ws.clone());
        }
        project.name = name;
        let mut settings = req
            .settings
            .clone()
            .or_else(|| project.settings.clone())
            .or_else(|| read_project_settings(tx.sql(), project_id).ok().flatten())
            .unwrap_or_default();
        if let Some(folders) = admitted_folders {
            settings.tracked_folders = folders;
        }
        let rev = bump(&mut project.r#ref);
        return persist_project(tx, project_id, project, settings, rev);
    }

    expect_revision(&req.meta, 0)?;
    if let Some(ws) = req.workspace_ref.as_ref() {
        validate_workspace_ref(ws, None)?;
    }
    let project_id = requested_id.unwrap_or_else(|| next_project_id(tx));
    if tx.get::<v1::Project>(&project_id).is_some() {
        return Err(invalid());
    }
    let mut settings = req.settings.clone().unwrap_or_default();
    if let Some(folders) = admitted_folders {
        settings.tracked_folders = folders;
    }
    let project = v1::Project {
        r#ref: Some(tx.make_ref("projects", &project_id, 1)),
        name,
        workspace_ref: req.workspace_ref.clone(),
        created_at: Some(ts(tx.now)),
        settings: None,
    };
    persist_project(tx, &project_id, project, settings, 1)
}

pub fn update_project(
    tx: &mut Tx,
    req: &v1::UpdateProjectRequest,
    admitted_folders: Option<Vec<v1::TrackedFolder>>,
) -> Decision {
    let project_id = required(target(&req.meta)?.project_id.as_ref())?;
    let mut project = tx
        .get::<v1::Project>(&project_id)
        .cloned()
        .ok_or_else(not_found)?;
    expect_revision(&req.meta, revision(&project.r#ref))?;

    if !req.set_icon && req.icon.is_some() {
        return Err(invalid());
    }
    if !req.set_tracked_folders && !req.tracked_folders.is_empty() {
        return Err(invalid());
    }
    if let Some(raw_name) = req.name.as_deref() {
        project.name = validate_bounded_text(raw_name, MAX_PROJECT_NAME_BYTES, true)?;
    }
    let mut settings = project
        .settings
        .clone()
        .or_else(|| read_project_settings(tx.sql(), &project_id).ok().flatten())
        .unwrap_or_default();
    if let Some(archived) = req.archived {
        settings.archived = archived;
    }
    if req.set_icon {
        settings.icon = req.icon.clone();
    }
    if let Some(favicon_path) = req.favicon_path.as_ref() {
        settings.favicon_path = favicon_path.clone();
    }
    if req.set_tracked_folders {
        settings.tracked_folders = admitted_folders.unwrap_or_else(|| req.tracked_folders.clone());
    }
    let rev = bump(&mut project.r#ref);
    persist_project(tx, &project_id, project, settings, rev)
}

pub fn filter_projects_by_archive(
    projects: Vec<v1::Project>,
    filter: Option<v1::ProjectArchiveFilter>,
) -> Vec<v1::Project> {
    match filter.unwrap_or(v1::ProjectArchiveFilter::All) {
        v1::ProjectArchiveFilter::All => projects,
        v1::ProjectArchiveFilter::ActiveOnly => projects
            .into_iter()
            .filter(|p| !p.settings.as_ref().is_some_and(|s| s.archived))
            .collect(),
        v1::ProjectArchiveFilter::ArchivedOnly => projects
            .into_iter()
            .filter(|p| p.settings.as_ref().is_some_and(|s| s.archived))
            .collect(),
    }
}

pub fn eligible_project_folders(
    sql: &Connection,
    workspaces: Option<&WorkspaceResolver>,
    project: &v1::Project,
) -> Vec<String> {
    let mut folders = Vec::new();
    let mut seen = HashSet::new();
    let mut push_path = |raw: &str| {
        let norm = akort_proto::normalize_folder_path(raw);
        if !norm.is_empty() && seen.insert(norm.clone()) {
            folders.push(norm);
        }
    };
    let project_id = project.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or("");
    if !project_id.is_empty()
        && let Ok(Some(root)) = bound_root(sql, project_id)
    {
        let clean = strip_windows_verbatim(&root);
        if let Some(root_str) = clean.to_str() {
            push_path(root_str);
        }
    }
    if let Some(ws) = project
        .workspace_ref
        .as_ref()
        .filter(|w| w.kind == WORKSPACE_REF_KIND && !w.id.trim().is_empty())
        && let Some(resolver) = workspaces
        && let Ok(path) = resolver.resolve_configured_workspace(&ws.id)
    {
        let clean = strip_windows_verbatim(&path);
        if let Some(ws_str) = clean.to_str() {
            push_path(ws_str);
        }
    }
    if !project_id.is_empty()
        && let Ok(Some(settings)) = read_project_settings(sql, project_id)
    {
        for folder in settings.tracked_folders {
            push_path(&folder.path);
        }
    }
    folders
}

pub fn resolve_project_root(
    state: &DaemonState,
    ledger: Option<&Connection>,
    state_dir: &Path,
    project_id: &str,
) -> Option<PathBuf> {
    resolve_project_root_with_workspaces(state, ledger, None, state_dir, project_id)
}

pub fn resolve_project_root_with_workspaces(
    state: &DaemonState,
    ledger: Option<&Connection>,
    workspaces: Option<&WorkspaceResolver>,
    state_dir: &Path,
    project_id: &str,
) -> Option<PathBuf> {
    let project = state.get::<v1::Project>(project_id)?;
    let is_repo_binding = project
        .workspace_ref
        .as_ref()
        .is_some_and(|ws| ws.kind == REPO_BINDING_KIND);

    if let Some(sql) = ledger
        && let Ok(Some(root)) = bound_root(sql, project_id)
    {
        let verified = if is_repo_binding {
            contained_repo(&root, state_dir)
        } else {
            verify_admitted_dir(&root, state_dir)
        };
        if let Ok(canonical) = verified {
            return Some(canonical);
        }
    }

    if let Some(ws) = project
        .workspace_ref
        .as_ref()
        .filter(|w| w.kind == WORKSPACE_REF_KIND && !w.id.trim().is_empty())
        && let Some(resolver) = workspaces
        && let Ok(path) = resolver.resolve_configured_workspace(&ws.id)
    {
        return Some(path);
    }

    if let Some(sql) = ledger
        && let Ok(Some(settings)) = read_project_settings(sql, project_id)
        && let Some(first) = settings.tracked_folders.first()
    {
        let norm = akort_proto::normalize_folder_path(&first.path);
        if let Ok(canonical) = verify_admitted_dir(Path::new(&norm), state_dir) {
            return Some(canonical);
        }
    }

    None
}

pub fn project_tracked_folder_paths(project: &v1::Project) -> Vec<String> {
    project
        .settings
        .as_ref()
        .map(|s| s.tracked_folders.iter().map(|f| f.path.clone()).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::harness::session_store::test_support::TempDir;

    fn open_mem_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!(
            "../../migrations/0017_project_settings_and_multirepo.sql"
        ))
        .unwrap();
        conn
    }

    fn meta(project_id: Option<&str>, expected_revision: u64) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: "req-1".into(),
            target: Some(v1::Target {
                project_id: project_id.map(str::to_owned),
                ..Default::default()
            }),
            expected_revision,
            device_id: "desktop-local".into(),
        })
    }

    #[test]
    fn settings_sqlite_round_trip_checks_and_delete() {
        let conn = open_mem_db();
        let settings = v1::ProjectSettings {
            icon: Some(v1::ProjectIcon {
                kind: Some(v1::project_icon::Kind::Lucide(v1::ProjectIconLucide {
                    name: "rocket".into(),
                    color: "indigo".into(),
                })),
            }),
            favicon_path: "brand/app-icon.svg".into(),
            archived: true,
            tracked_folders: vec![
                v1::TrackedFolder {
                    path: "/repos/frontend".into(),
                    name: String::new(),
                },
                v1::TrackedFolder {
                    path: "/repos/backend".into(),
                    name: "API".into(),
                },
            ],
        };
        write_project_settings(&conn, "proj-1", &settings, Utc::now()).unwrap();
        let loaded = read_project_settings(&conn, "proj-1").unwrap().unwrap();
        assert!(loaded.archived && loaded.favicon_path == "brand/app-icon.svg");
        assert_eq!(loaded.icon, settings.icon);
        assert_eq!(loaded.tracked_folders[0].name, "frontend");
        assert_eq!(loaded.tracked_folders[1].name, "API");

        // Partial icon columns and out-of-range ordinals must be rejected by SQLite CHECKs.
        assert!(
            conn.execute(
                "INSERT INTO project_settings (project_id, icon_kind, updated_at) VALUES ('bad', 'lucide', 'now')",
                [],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES ('p', 128, '/a', 'a')",
                [],
            )
            .is_err()
        );
        delete_project_settings(&conn, "proj-1").unwrap();
        assert!(read_project_settings(&conn, "proj-1").unwrap().is_none());
    }

    #[test]
    fn admit_tracked_folders_enforces_containment_and_dedup() {
        let state_dir = TempDir::new("proj-state");
        let work_dir = TempDir::new("proj-work");
        let work = strip_windows_verbatim(&std::fs::canonicalize(&work_dir.0).unwrap());
        let (repo_a, repo_b) = (work.join("repo-a"), work.join("repo-b"));
        std::fs::create_dir(&repo_a).unwrap();
        std::fs::create_dir(&repo_b).unwrap();
        std::fs::write(work.join("file.txt"), b"x").unwrap();

        let admitted = admit_tracked_folders(
            &state_dir.0,
            &[
                v1::TrackedFolder {
                    path: format!("{}/", repo_a.display()),
                    name: String::new(),
                },
                v1::TrackedFolder {
                    path: repo_b.to_string_lossy().into_owned(),
                    name: "Backend".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(admitted[0].name, "repo-a");
        assert_eq!(admitted[1].name, "Backend");
        assert!(
            admit_tracked_folders(
                &state_dir.0,
                &[v1::TrackedFolder {
                    path: work.join("file.txt").to_string_lossy().into_owned(),
                    name: String::new(),
                }]
            )
            .is_err()
        );
        let inside =
            strip_windows_verbatim(&std::fs::canonicalize(&state_dir.0).unwrap()).join("in");
        std::fs::create_dir(&inside).unwrap();
        assert!(
            admit_tracked_folders(
                &state_dir.0,
                &[v1::TrackedFolder {
                    path: inside.to_string_lossy().into_owned(),
                    name: String::new(),
                }]
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn upsert_update_archive_and_root_resolution() {
        let state_dir = TempDir::new("proj-cmd");
        let alpha_dir = TempDir::new("proj-alpha-dir");
        let alpha = strip_windows_verbatim(&std::fs::canonicalize(&alpha_dir.0).unwrap());
        let alpha_str = alpha.to_string_lossy().into_owned();
        let state_root = state_dir.0.clone();
        let daemon = AkortDaemon::open(DaemonConfig::new(&state_dir.0)).unwrap();
        daemon
            .host(move |tx| {
                let created = upsert_project(
                    tx,
                    &v1::UpsertProjectRequest {
                        meta: meta(Some("proj-alpha"), 0),
                        name: "Alpha".into(),
                        workspace_ref: None,
                        settings: Some(v1::ProjectSettings {
                            tracked_folders: vec![v1::TrackedFolder {
                                path: alpha_str.clone(),
                                name: String::new(),
                            }],
                            ..Default::default()
                        }),
                    },
                    None,
                )?;
                assert_eq!(created.revision, 1);
                tx.put(v1::Mission {
                    r#ref: Some(tx.make_ref("missions", "m-1", 1)),
                    project_id: "proj-alpha".into(),
                    title: "Keep me".into(),
                    ..Default::default()
                });
                let updated = update_project(
                    tx,
                    &v1::UpdateProjectRequest {
                        meta: meta(Some("proj-alpha"), 1),
                        archived: Some(true),
                        favicon_path: Some("favicon.svg".into()),
                        ..Default::default()
                    },
                    None,
                )?;
                assert_eq!(updated.revision, 2);
                assert!(tx.get::<v1::Mission>("m-1").is_some());
                let proj = tx.get::<v1::Project>("proj-alpha").unwrap();
                assert_eq!(project_tracked_folder_paths(proj), vec![alpha_str.clone()]);
                assert_eq!(
                    resolve_project_root(tx.state(), Some(tx.sql()), &state_root, "proj-alpha"),
                    Some(alpha.clone())
                );
                assert!(
                    update_project(
                        tx,
                        &v1::UpdateProjectRequest {
                            meta: meta(Some("proj-alpha"), 1),
                            archived: Some(false),
                            ..Default::default()
                        },
                        None,
                    )
                    .is_err()
                );
                assert!(
                    update_project(
                        tx,
                        &v1::UpdateProjectRequest {
                            meta: meta(Some("missing"), 0),
                            archived: Some(true),
                            ..Default::default()
                        },
                        None,
                    )
                    .is_err()
                );
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn strip_windows_verbatim_handles_drive_unc_and_posix() {
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\C:\work\repo")),
            PathBuf::from(r"C:\work\repo")
        );
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\UNC\server\share")),
            PathBuf::from(r"\\?\UNC\server\share")
        );
        assert_eq!(
            strip_windows_verbatim(Path::new(r"C:\work\repo")),
            PathBuf::from(r"C:\work\repo")
        );
        assert_eq!(
            strip_windows_verbatim(Path::new("/work/repo")),
            PathBuf::from("/work/repo")
        );
    }

    #[test]
    fn filter_projects_by_archive_works() {
        let mk = |id: &str, archived: Option<bool>| v1::Project {
            name: id.into(),
            settings: archived.map(|a| v1::ProjectSettings {
                archived: a,
                ..Default::default()
            }),
            ..Default::default()
        };
        let all = vec![mk("a", None), mk("b", Some(false)), mk("c", Some(true))];
        assert_eq!(filter_projects_by_archive(all.clone(), None).len(), 3);
        assert_eq!(
            filter_projects_by_archive(all.clone(), Some(v1::ProjectArchiveFilter::ActiveOnly))
                .len(),
            2
        );
        let archived =
            filter_projects_by_archive(all, Some(v1::ProjectArchiveFilter::ArchivedOnly));
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].name, "c");
    }
}
