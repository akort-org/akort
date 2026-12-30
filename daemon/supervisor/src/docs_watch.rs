use std::path::PathBuf;

use tonic::Status;

use akort_daemon_workspace::docs::{
    DocPath, disk, indexed_paths, invalid_docs, reindex_isolated, scan_project,
};

use crate::daemon::AkortDaemon;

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
