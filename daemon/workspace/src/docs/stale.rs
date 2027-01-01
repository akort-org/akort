//! Doc staleness: matches what changed since each `last_verified_commit` with the paths a doc owns. It never runs git.

use std::collections::HashMap;
use std::path::PathBuf;

use rusqlite::{Connection, params};

use super::valid_commit;
use crate::error::{Rejection, issue};
use crate::storage::Tx;

const MAX_STALE_FILES: usize = 64;

/// The sorted paths that differ between two commits, or why git could not tell.
pub type Changed = Result<Vec<String>, String>;

/// What `head` changed in `root` since each commit that a doc of `project` was verified at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocChanges {
    pub project: String,
    pub root: PathBuf,
    pub head: String,
    pub by_commit: HashMap<String, Changed>,
}

fn sql_failed(error: rusqlite::Error) -> Rejection {
    tracing::warn!(%error, "docs staleness sql failed");
    issue(akort_proto::v1::IssueCode::Unsupported)
}

/// The distinct commits that docs of the project were last verified at.
pub fn verified_commits(
    sql: &Connection,
    project_id: &str,
) -> Result<Vec<String>, rusqlite::Error> {
    sql.prepare_cached(
        "SELECT DISTINCT last_verified_commit FROM project_docs
         WHERE project_id = ?1 AND last_verified_commit IS NOT NULL",
    )?
    .query_map(params![project_id], |row| row.get::<_, String>(0))?
    .collect()
}

/// The answer where git is not needed or must not be asked; `None` when it takes a diff.
pub fn changed_without_git(commit: &str, head: &str) -> Option<Changed> {
    if !valid_commit(commit) || !valid_commit(head) {
        return Some(Err("not a hex commit id".to_owned()));
    }
    (commit == head).then(|| Ok(Vec::new()))
}

/// The sorted paths in the output of `git diff --name-only -z`.
pub fn changed_paths(stdout: &[u8]) -> Vec<String> {
    let mut files: Vec<String> = stdout
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    files.sort();
    files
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

/// Recomputes the staleness of every doc whose commit is in `changes`; a commit git could not diff marks its docs stale.
pub(crate) fn refresh_stale(
    sql: &Connection,
    changes: &DocChanges,
) -> Result<u64, rusqlite::Error> {
    let docs = sql
        .prepare_cached(
            "SELECT doc_id, last_verified_commit FROM project_docs
             WHERE project_id = ?1 AND last_verified_commit IS NOT NULL",
        )?
        .query_map(params![changes.project], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut prefixes =
        sql.prepare_cached("SELECT path_prefix FROM project_doc_paths WHERE doc_id = ?1")?;
    let mut update = sql.prepare_cached(
        "UPDATE project_docs SET stale = ?2, stale_files_json = ?3 WHERE doc_id = ?1",
    )?;
    let mut stale_count = 0u64;
    for (doc_id, commit) in docs {
        let (stale, files) = match changes.by_commit.get(&commit) {
            None => {
                tracing::info!(
                    code = "doc_verified_during_check",
                    %doc_id,
                    %commit,
                    head = %changes.head,
                    "a doc was verified while the check ran; its row stays until the next check"
                );
                continue;
            }
            Some(Err(_)) => (true, Vec::new()),
            Some(Ok(changed)) => {
                let mut hits: Vec<&String> = Vec::new();
                for prefix in prefixes.query_map(params![doc_id], |row| row.get::<_, String>(0))? {
                    hits.extend(files_under(changed, &prefix?));
                }
                hits.sort();
                hits.dedup();
                hits.truncate(MAX_STALE_FILES);
                (!hits.is_empty(), hits)
            }
        };
        stale_count += u64::from(stale);
        update.execute(params![
            doc_id,
            i64::from(stale),
            serde_json::to_string(&files).expect("a list of strings always serializes")
        ])?;
    }
    Ok(stale_count)
}

/// Called by verify settlement under the writer, with changes that were read for the attempt being settled.
pub fn on_head_advanced(tx: &Tx, changes: &DocChanges) -> Result<(), Rejection> {
    refresh_stale(tx.sql, changes).map_err(sql_failed)?;
    Ok(())
}
