use std::path::PathBuf;
use std::sync::Arc;

use akort_proto::v1;
use rusqlite::Connection;
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::docs::{
    DocPath, FOR_FILES_CAP, disk, docs_for_paths, indexed_paths, invalid_docs, project_for_agent,
    reindex_isolated, scan_project,
};
use crate::mcp::preamble::{DocHint, DocHintSource, DocKind};

/// Reconciles one project; every doc is isolated, so only infrastructure failures surface.
async fn reconcile_project(
    daemon: &AkortDaemon,
    project_id: String,
    root: PathBuf,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), Status> {
    if !disk::is_repo(&root).unwrap_or(false) {
        tracing::warn!(project_id, root = %root.display(), "docs reconcile skipped: repo root unavailable");
        return Ok(());
    }
    let lookup = project_id.clone();
    let (indexed, invalid) = daemon
        .query_ledger(move |sql| Ok((indexed_paths(sql, &lookup)?, invalid_docs(sql, &lookup)?)))
        .await?;
    let scan =
        tokio::task::spawn_blocking(move || scan_project(project_id, root, indexed, invalid, now))
            .await
            .map_err(|error| Status::internal(format!("docs reconcile scan failed: {error}")))?;
    if scan.dirty.is_empty() {
        return Ok(());
    }
    daemon
        .host(move |tx| {
            for rel in &scan.dirty {
                if let Ok(path) = DocPath::from_stored(rel) {
                    reindex_isolated(tx.sql, &scan.project_id, &scan.root, &path);
                }
            }
            Ok(())
        })
        .await?
        .map_err(crate::error::issue_status)
}

/// Boot/maintenance, disk wins: reindex mismatched files and drop old temp files; one project's failure never aborts the pass.
pub async fn reconcile(daemon: &AkortDaemon) -> Result<(), Status> {
    let bindings: Vec<(String, String)> = daemon
        .query_ledger(|sql| {
            let mut stmt =
                sql.prepare("SELECT project_id, repo_root FROM project_repo_bindings")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    let now = daemon.now();
    for (project_id, root) in bindings {
        let label = project_id.clone();
        if let Err(status) = reconcile_project(daemon, project_id, PathBuf::from(root), now).await {
            tracing::warn!(project_id = label, %status, "docs reconcile failed for project");
        }
    }
    Ok(())
}

/// Turn-1 doc hints from the docs index.
pub struct DocHints {
    daemon: Arc<AkortDaemon>,
    reader: parking_lot::Mutex<Option<Connection>>,
}

impl DocHints {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self {
            daemon,
            reader: parking_lot::Mutex::new(None),
        }
    }

    fn query(
        &self,
        project_id: &str,
        files: &[String],
    ) -> Result<Vec<DocHint>, crate::error::DaemonError> {
        let mut reader = self.reader.lock();
        if reader.is_none() {
            let conn = Connection::open_with_flags(
                self.daemon.database_path(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.busy_timeout(std::time::Duration::from_millis(250))?;
            *reader = Some(conn);
        }
        let Some(conn) = reader.as_ref() else {
            return Ok(Vec::new());
        };
        let (rows, _) = docs_for_paths(conn, project_id, files, FOR_FILES_CAP)?;
        Ok(rows
            .into_iter()
            .map(|meta| DocHint {
                kind: if meta.kind == Some(v1::DocKind::Invariant as i32) {
                    DocKind::Invariant
                } else {
                    DocKind::Background
                },
                id: meta.id,
                summary: meta.summary,
            })
            .collect())
    }
}

impl DocHintSource for DocHints {
    /// Metadata only: prefix matches on `files`, or the project's invariant docs when `files` is empty.
    fn matching_doc_ids(&self, agent_id: &str, files: &[String]) -> Vec<DocHint> {
        let Some(project) = self.daemon.read(|state| project_for_agent(state, agent_id)) else {
            return Vec::new();
        };
        self.query(&project, files).unwrap_or_else(|error| {
            tracing::warn!(%error, agent_id, "doc hints unavailable");
            Vec::new()
        })
    }
}
