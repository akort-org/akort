// SPDX-License-Identifier: AGPL-3.0-only
//! Project projection reader.

use rusqlite::Connection;

use super::provider::extract_model_from_selection;
use super::schema::Schema;
use super::sqlite::sql_failed;
use crate::error::Rejection;
use crate::import::snapshots::{
    MAX_IMPORT_ITEMS, MAX_TITLE_BYTES, MigrationProject, UNTITLED_PROJECT_TITLE,
    canonical_or_trimmed_cwd, clip_clean, scrub_title,
};

pub(super) fn read_projects(
    sql: &Connection,
    schema: &Schema,
) -> Result<Vec<MigrationProject>, Rejection> {
    const TABLE: &str = "projection_projects";
    if !schema.has(TABLE, "project_id") {
        return Ok(Vec::new());
    }
    let mut filters = vec!["project_id IS NOT NULL".to_owned()];
    if schema.has(TABLE, "deleted_at") {
        filters.push("(deleted_at IS NULL OR trim(CAST(deleted_at AS TEXT)) = '')".into());
    }
    if schema.has(TABLE, "archived_at") {
        filters.push("(archived_at IS NULL OR trim(CAST(archived_at AS TEXT)) = '')".into());
    }
    let model_col = if schema.has(TABLE, "default_model_selection_json") {
        schema.text(TABLE, "default_model_selection_json")
    } else {
        schema.text(TABLE, "default_model")
    };
    let title_col = schema.text(TABLE, "title");
    let name_col = schema.text(TABLE, "name");
    let order = if schema.has(TABLE, "title") {
        "title ASC, project_id ASC"
    } else if schema.has(TABLE, "name") {
        "name ASC, project_id ASC"
    } else {
        "project_id ASC"
    };
    let query = format!(
        "SELECT CAST(project_id AS TEXT), {title_col}, {name_col}, {ws}, {model_col}, {updated}, {created}
             FROM \"{TABLE}\" WHERE {where_clause} ORDER BY {order} LIMIT {MAX_IMPORT_ITEMS}",
        ws = schema.text(TABLE, "workspace_root"),
        updated = schema.text(TABLE, "updated_at"),
        created = schema.text(TABLE, "created_at"),
        where_clause = filters.join(" AND "),
    );
    let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })
        .map_err(sql_failed)?;
    let mut out = Vec::new();
    for row in rows {
        let (project_id, title_raw, name_raw, ws, model_raw, updated_at, created_at) =
            row.map_err(sql_failed)?;
        let workspace_root = ws.as_deref().and_then(canonical_or_trimmed_cwd);
        let usable = |raw: Option<&str>| {
            let trimmed = raw?.trim();
            if trimmed.is_empty() {
                return None;
            }
            let clean = clip_clean(&scrub_title(trimmed), MAX_TITLE_BYTES);
            (!clean.is_empty()
                && !akort_host_fs::discovery::is_raw_project_key_title(&clean, Some(&project_id)))
            .then_some(clean)
        };
        let title = usable(title_raw.as_deref())
            .or_else(|| usable(name_raw.as_deref()))
            .or_else(|| {
                workspace_root
                    .as_deref()
                    .and_then(akort_host_fs::worktree::workspace_basename)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| UNTITLED_PROJECT_TITLE.to_owned());
        let folders = ws.filter(|_| workspace_root.is_some());
        let folders = folders.into_iter().collect();
        let (_, default_model) = extract_model_from_selection(model_raw.as_deref());
        out.push(MigrationProject {
            source_path: format!("project:{project_id}"),
            project_key: project_id,
            title,
            workspace_root,
            default_model,
            updated_at: updated_at.or(created_at),
            folders,
        });
    }
    Ok(out)
}
