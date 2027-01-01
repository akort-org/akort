pub mod favicon;
pub mod open_folder;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_containment::resources::{ProjectLimit, Resources};
use akort_daemon_kernel::fsutil::{Uncontained, contained_path, contained_repo};
use akort_daemon_kernel::ledger::{bump, expect_revision, required, revision, target};
use akort_proto::{
    MAX_TRACKED_FOLDER_NAME_BYTES, MAX_TRACKED_FOLDER_PATH_BYTES, MAX_TRACKED_FOLDERS, v1,
};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use crate::clock::ts;
use crate::docs::{REPO_BINDING_KIND, bound_root};
use crate::error::{Rejection, invalid, not_found, unsupported};
use crate::harness::workspace::{
    DIR_BINDING_KIND, WorkspaceResolver, target_candidates, target_workspace_id,
};
use crate::state::DaemonState;
use crate::storage::{Accepted, Decision, Tx};

pub const MAX_PROJECT_NAME_BYTES: usize = 256;
pub const MAX_PROJECT_ID_BYTES: usize = 256;
pub const WORKSPACE_REF_KIND: &str = "workspaces";
pub const MIB: u64 = 1024 * 1024;
pub const RESOURCES_NOT_CONFIGURED_REASON: &str = "memory limits are not set up on this host";

pub fn project_limit_from_mib(max_mib: u32, high_mib: u32) -> ProjectLimit {
    ProjectLimit {
        max_bytes: (max_mib > 0).then(|| u64::from(max_mib) * MIB),
        high_bytes: (high_mib > 0).then(|| u64::from(high_mib) * MIB),
    }
}

pub struct AdmittedProjectFolders {
    pub folders: Result<Option<Vec<v1::TrackedFolder>>, Rejection>,
    pub resources: Option<Arc<Resources>>,
}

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
        "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, favicon_path, archived, memory_max_mib, memory_high_mib, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (project_id) DO UPDATE SET
           icon_kind = excluded.icon_kind, icon_value = excluded.icon_value, icon_color = excluded.icon_color,
           favicon_path = excluded.favicon_path, archived = excluded.archived,
           memory_max_mib = excluded.memory_max_mib, memory_high_mib = excluded.memory_high_mib,
           updated_at = excluded.updated_at",
        params![
            project_id,
            icon_kind,
            icon_value,
            icon_color,
            settings.favicon_path,
            i64::from(settings.archived),
            i64::from(settings.memory_max_mib),
            i64::from(settings.memory_high_mib),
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

type ProjectSettingsRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    i64,
    u32,
    u32,
);

pub fn read_project_settings(
    sql: &Connection,
    project_id: &str,
) -> Result<Option<v1::ProjectSettings>, rusqlite::Error> {
    let row: Option<ProjectSettingsRow> = sql
        .query_row(
            "SELECT icon_kind, icon_value, icon_color, favicon_path, archived, memory_max_mib, memory_high_mib
             FROM project_settings WHERE project_id = ?1",
            params![project_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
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
        Some((kind, value, color, favicon_path, archived, memory_max_mib, memory_high_mib)) => {
            Ok(Some(v1::ProjectSettings {
                icon: icon_from_columns(kind, value, color),
                favicon_path,
                archived: archived != 0,
                tracked_folders,
                memory_max_mib,
                memory_high_mib,
            }))
        }
    }
}

pub fn memory_wishes(sql: &Connection) -> rusqlite::Result<Vec<(String, u32, u32)>> {
    let mut stmt = sql.prepare(
        "SELECT project_id, memory_max_mib, memory_high_mib
         FROM project_settings
         WHERE memory_max_mib > 0
         ORDER BY project_id ASC",
    )?;
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect()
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

fn check_memory_wish(
    tx: &Tx,
    project_id: &str,
    settings: &v1::ProjectSettings,
    resources: Option<&Resources>,
) -> Result<(), Rejection> {
    if settings.memory_max_mib == 0 && settings.memory_high_mib == 0 {
        return Ok(());
    }
    if settings.memory_max_mib == 0 {
        return Err(invalid().with_reason("memory_high_mib requires memory_max_mib to be set"));
    }
    let Some(resources) = resources else {
        return Err(invalid().with_reason(RESOURCES_NOT_CONFIGURED_REASON));
    };
    let mut others = BTreeMap::new();
    for (id, max_mib, high_mib) in memory_wishes(tx.sql()).map_err(sql_failed)? {
        if id != project_id {
            others.insert(id, project_limit_from_mib(max_mib, high_mib));
        }
    }
    let wish = project_limit_from_mib(settings.memory_max_mib, settings.memory_high_mib);
    resources
        .check_wish(project_id, wish, &others)
        .map_err(|reason| invalid().with_reason(&reason))
}

pub fn upsert_project_admitted(
    tx: &mut Tx,
    req: &v1::UpsertProjectRequest,
    admitted: AdmittedProjectFolders,
) -> Decision {
    upsert_project_inner(
        tx,
        req,
        admitted.folders?,
        Some(admitted.resources.as_deref()),
    )
}

pub fn update_project_admitted(
    tx: &mut Tx,
    req: &v1::UpdateProjectRequest,
    admitted: AdmittedProjectFolders,
) -> Decision {
    update_project_inner(
        tx,
        req,
        admitted.folders?,
        Some(admitted.resources.as_deref()),
    )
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
    upsert_project_inner(tx, req, admitted_folders, None)
}

fn upsert_project_inner(
    tx: &mut Tx,
    req: &v1::UpsertProjectRequest,
    admitted_folders: Option<Vec<v1::TrackedFolder>>,
    check_resources: Option<Option<&Resources>>,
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
        let mut settings = match req.settings.clone().or_else(|| project.settings.clone()) {
            Some(existing) => existing,
            None => read_project_settings(tx.sql(), project_id)
                .map_err(sql_failed)?
                .unwrap_or_default(),
        };
        if let Some(folders) = admitted_folders {
            settings.tracked_folders = folders;
        }
        if let Some(resources) = check_resources
            && req.settings.is_some()
        {
            check_memory_wish(tx, project_id, &settings, resources)?;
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
    if let Some(resources) = check_resources
        && req.settings.is_some()
    {
        check_memory_wish(tx, &project_id, &settings, resources)?;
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
    update_project_inner(tx, req, admitted_folders, None)
}

fn update_project_inner(
    tx: &mut Tx,
    req: &v1::UpdateProjectRequest,
    admitted_folders: Option<Vec<v1::TrackedFolder>>,
    check_resources: Option<Option<&Resources>>,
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
    let mut settings = match project.settings.clone() {
        Some(existing) => existing,
        None => read_project_settings(tx.sql(), &project_id)
            .map_err(sql_failed)?
            .unwrap_or_default(),
    };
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
    let changing_memory = req.memory_max_mib.is_some() || req.memory_high_mib.is_some();
    akort_proto::apply_memory_limit_update(&mut settings, req.memory_max_mib, req.memory_high_mib);
    if let Some(resources) = check_resources
        && changing_memory
    {
        check_memory_wish(tx, &project_id, &settings, resources)?;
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
    let project_id = project.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or("");
    let is_known = !project_id.is_empty();
    let bound = is_known.then(|| bound_root(sql, project_id).ok()).flatten();
    let configured = target_workspace_id(project)
        .zip(workspaces)
        .and_then(|(id, resolver)| resolver.resolve(id).ok());
    let settings = is_known.then(|| read_project_settings(sql, project_id).ok());
    let tracked = settings
        .flatten()
        .flatten()
        .map(|settings| settings.tracked_folders)
        .unwrap_or_default();
    target_candidates(bound.flatten().as_deref(), configured.as_deref(), &tracked)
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
        && let Ok(path) = resolver.resolve(&ws.id)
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

#[cfg(test)]
mod tests {
    use akort_daemon_kernel::fsutil::strip_windows_verbatim;

    use super::*;
    use crate::test_support::TempDir;

    fn open_mem_db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::migrate_schema(&mut conn).unwrap();
        conn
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
            memory_max_mib: 4096,
            memory_high_mib: 3072,
        };
        write_project_settings(&conn, "proj-1", &settings, Utc::now()).unwrap();
        let loaded = read_project_settings(&conn, "proj-1").unwrap().unwrap();
        assert!(loaded.archived && loaded.favicon_path == "brand/app-icon.svg");
        assert_eq!(loaded.icon, settings.icon);
        assert_eq!(loaded.tracked_folders[0].name, "frontend");
        assert_eq!(loaded.tracked_folders[1].name, "API");
        assert_eq!(
            (loaded.memory_max_mib, loaded.memory_high_mib),
            (4096, 3072)
        );
        write_project_settings(&conn, "proj-0", &v1::ProjectSettings::default(), Utc::now())
            .unwrap();
        assert_eq!(
            memory_wishes(&conn).unwrap(),
            vec![("proj-1".to_owned(), 4096, 3072)]
        );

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

    #[test]
    fn update_project_memory_limits_round_trip_clear_and_refusals() {
        let mut state = DaemonState::default();
        let now = Utc::now();
        let req_meta = |rev: u64| {
            Some(v1::CommandMeta {
                client_request_id: "req-mem".into(),
                target: Some(v1::Target {
                    project_id: Some("proj-mem".into()),
                    ..Default::default()
                }),
                expected_revision: rev,
                device_id: "desktop-local".into(),
            })
        };
        crate::storage::run_detached(&mut state, "env", now, |tx| {
            upsert_project(
                tx,
                &v1::UpsertProjectRequest {
                    meta: req_meta(0),
                    name: "Mem".into(),
                    workspace_ref: None,
                    settings: Some(v1::ProjectSettings {
                        memory_max_mib: 4096,
                        memory_high_mib: 3072,
                        ..Default::default()
                    }),
                },
                None,
            )?;
            assert_eq!(
                memory_wishes(tx.sql()).unwrap(),
                vec![("proj-mem".to_owned(), 4096, 3072)]
            );
            assert!(
                update_project(
                    tx,
                    &v1::UpdateProjectRequest {
                        meta: req_meta(1),
                        memory_max_mib: Some(512),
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
                        meta: req_meta(1),
                        memory_high_mib: Some(5000),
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
                        meta: req_meta(1),
                        memory_max_mib: Some(0),
                        memory_high_mib: Some(1024),
                        ..Default::default()
                    },
                    None,
                )
                .is_err()
            );
            update_project(
                tx,
                &v1::UpdateProjectRequest {
                    meta: req_meta(1),
                    memory_max_mib: Some(0),
                    ..Default::default()
                },
                None,
            )?;
            let cleared = read_project_settings(tx.sql(), "proj-mem")
                .unwrap()
                .unwrap();
            assert_eq!((cleared.memory_max_mib, cleared.memory_high_mib), (0, 0));
            assert!(memory_wishes(tx.sql()).unwrap().is_empty());
            assert!(
                update_project(
                    tx,
                    &v1::UpdateProjectRequest {
                        meta: req_meta(2),
                        memory_high_mib: Some(1024),
                        ..Default::default()
                    },
                    None,
                )
                .is_err()
            );
            Ok(())
        })
        .unwrap()
        .unwrap();
    }
}
