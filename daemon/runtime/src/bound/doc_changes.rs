//! The `git diff`s behind doc staleness. They run before a check settles, so no transaction waits for git.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::Command;

use crate::daemon::AkortDaemon;
use crate::docs::stale::{
    Changed, DocChanges, changed_paths, changed_without_git, verified_commits,
};
use crate::error::DaemonError;
use crate::plan_engine::verify::git::{TempHome, pinned_git};
use crate::plan_engine::verify::read_attempt_row;
use crate::state::DaemonState;

/// Wall clock of one `git diff`.
const DIFF_LIMIT: Duration = Duration::from_secs(10);
const DIFF: [&str; 7] = [
    "diff",
    "--name-only",
    "-z",
    "--no-ext-diff",
    "--no-textconv",
    "--no-renames",
    "--end-of-options",
];

/// What the attempt's head changed since each commit a doc was verified at; `None` without a repo, or for an attempt that is not open, which `settle` refuses.
pub async fn doc_changes(
    daemon: &AkortDaemon,
    lane_id: &str,
    attempt_id: &str,
) -> Result<Option<DocChanges>, DaemonError> {
    let (lane, attempt) = (lane_id.to_owned(), attempt_id.to_owned());
    let row_id = attempt.clone();
    let read = daemon
        .read_snapshot(
            move |state, _| open_head(state, &lane, &attempt),
            move |head, sql| {
                let Some(head) = head else {
                    return Ok(None);
                };
                let Some(row) = read_attempt_row(sql, &row_id)? else {
                    return Ok(None);
                };
                let Some(root) = row.binding.repo_root else {
                    return Ok(None);
                };
                let project = row.binding.project_id;
                let commits = verified_commits(sql, &project)?;
                Ok(Some((project, PathBuf::from(root), head, commits)))
            },
        )
        .await?;
    let Some((project, root, head, commits)) = read else {
        return Ok(None);
    };
    let mut by_commit = HashMap::with_capacity(commits.len());
    for commit in commits {
        let changed = match changed_without_git(&commit, &head) {
            Some(known) => known,
            None => diff(&root, &commit, &head).await,
        };
        if let Err(reason) = &changed {
            tracing::warn!(
                code = "doc_diff_failed",
                %project,
                root = %root.display(),
                %commit,
                %head,
                %reason,
                "no diff since a doc's verified commit; settling the check marks its docs stale"
            );
        }
        by_commit.insert(commit, changed);
    }
    Ok(Some(DocChanges {
        project,
        root,
        head,
        by_commit,
    }))
}

/// The head of the lane's attempt while it is unsettled.
fn open_head(state: &DaemonState, lane_id: &str, attempt_id: &str) -> Option<String> {
    let attestation = state.internal.nodes.get(lane_id)?.attestation.as_ref()?;
    (attestation.attempt_id == attempt_id && attestation.passed.is_none())
        .then(|| attestation.head_sha.clone())
}

async fn diff(root: &Path, from: &str, to: &str) -> Changed {
    let home = TempHome::new().map_err(|error| format!("no home folder for git: {error}"))?;
    let mut command = Command::from(pinned_git(root, home.path()));
    command
        .args(DIFF)
        .args([from, to, "--"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .kill_on_drop(true);
    match tokio::time::timeout(DIFF_LIMIT, command.output()).await {
        Err(_) => Err(format!("git did not finish within {DIFF_LIMIT:?}")),
        Ok(Err(error)) => Err(format!("git could not run: {error}")),
        Ok(Ok(output)) if output.status.success() => Ok(changed_paths(&output.stdout)),
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!("git failed, {}: {}", output.status, stderr.trim()))
        }
    }
}
