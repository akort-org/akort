//! Doc staleness: one `git diff --name-only` per distinct `last_verified_commit`.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use rusqlite::{Connection, params};

use super::{bound_root, valid_commit};
use crate::error::{Rejection, issue};
use crate::storage::Tx;

const MAX_STALE_FILES: usize = 64;

fn sql_failed(error: rusqlite::Error) -> Rejection {
    tracing::warn!(%error, "docs staleness sql failed");
    issue(akort_proto::v1::IssueCode::Unsupported)
}

/// Sorted paths changed between validated hex shas `from` and `to` (`--end-of-options`), or `None` when git cannot diff.
fn changed_files(root: &Path, from: &str, to: &str) -> Option<Vec<String>> {
    if !valid_commit(from) || !valid_commit(to) {
        return None;
    }
    if from == to {
        return Some(Vec::new());
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "diff",
            "--name-only",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--end-of-options",
            from,
            to,
            "--",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        tracing::warn!(
            from,
            to,
            stderr = %String::from_utf8_lossy(&output.stderr),
            "docs staleness diff failed"
        );
        return None;
    }
    let mut files: Vec<String> = output
        .stdout
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    files.sort();
    Some(files)
}

/// Files in sorted `files` equal to `prefix` or under `prefix/`.
fn files_under<'a>(files: &'a [String], prefix: &str) -> Vec<&'a String> {
    let dir = format!("{prefix}/");
    let start = files.partition_point(|f| f.as_str() < prefix);
    files[start..]
        .iter()
        .take_while(|f| f.as_str() < dir.as_str() || f.starts_with(&dir))
        .filter(|f| f.as_str() == prefix || f.starts_with(&dir))
        .collect()
}

/// Recomputes staleness against `head`, one git run per distinct verified commit; an undiffable commit marks its docs stale.
pub(crate) fn refresh_stale(
    sql: &Connection,
    project_id: &str,
    root: &Path,
    head: &str,
) -> Result<u64, rusqlite::Error> {
    if !valid_commit(head) {
        return Ok(0);
    }
    let mut docs: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt = sql.prepare_cached(
            "SELECT doc_id, last_verified_commit FROM project_docs
             WHERE project_id = ?1 AND last_verified_commit IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![project_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (doc_id, commit) = row?;
            docs.entry(commit).or_default().push(doc_id);
        }
    }
    let mut prefixes =
        sql.prepare_cached("SELECT path_prefix FROM project_doc_paths WHERE doc_id = ?1")?;
    let mut update = sql.prepare_cached(
        "UPDATE project_docs SET stale = ?2, stale_files_json = ?3 WHERE doc_id = ?1",
    )?;
    let mut stale_count = 0u64;
    for (commit, doc_ids) in docs {
        let changed = if valid_commit(&commit) {
            changed_files(root, &commit, head)
        } else {
            None
        };
        for doc_id in doc_ids {
            let (stale, files) = match &changed {
                None => (true, Vec::new()),
                Some(changed) => {
                    let mut hits: Vec<&String> = Vec::new();
                    for prefix in
                        prefixes.query_map(params![doc_id], |row| row.get::<_, String>(0))?
                    {
                        hits.extend(files_under(changed, &prefix?));
                    }
                    hits.sort();
                    hits.dedup();
                    hits.truncate(MAX_STALE_FILES);
                    (!hits.is_empty(), hits.into_iter().cloned().collect())
                }
            };
            stale_count += u64::from(stale);
            update.execute(params![
                doc_id,
                i64::from(stale),
                serde_json::to_string(&files).unwrap_or_else(|_| "[]".into())
            ])?;
        }
    }
    Ok(stale_count)
}

/// Called by verify settlement under the writer: one git spawn per distinct verified commit (K ≤ ~5, ~5–15 ms each).
pub fn on_head_advanced(tx: &mut Tx, lane_id: &str, head_sha: &str) -> Result<(), Rejection> {
    let state = tx.state();
    let project = state
        .internal
        .nodes
        .get(lane_id)
        .and_then(|node| state.get::<akort_proto::v1::Mission>(&node.mission_id))
        .map(|mission| mission.project_id.clone())
        .filter(|project| !project.is_empty());
    let Some(project) = project else {
        return Ok(());
    };
    let Some(root) = bound_root(tx.sql, &project).map_err(sql_failed)? else {
        return Ok(());
    };
    refresh_stale(tx.sql, &project, &root, &head_sha.to_ascii_lowercase()).map_err(sql_failed)?;
    Ok(())
}
