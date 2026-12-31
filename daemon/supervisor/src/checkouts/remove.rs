//! `Removing` to `Removed`, or back to `Ready`. Each step may be the last one before a crash.

use std::io;
use std::path::Path;

use super::ledger::{self, Job};
use super::{Trouble, WAKE, write};
use crate::daemon::AkortDaemon;
use crate::plan_engine::pipelining::git::RepoGit;
use crate::plan_engine::pipelining::git::checkout::{Inspection, Removal};

/// Goes on from whatever an earlier try left. After an error the state stays `Removing` for the next pass.
pub(super) async fn run(daemon: &AkortDaemon, job: &Job) {
    match remove(daemon, job).await {
        Ok(()) => WAKE.notify_one(),
        Err(trouble) => {
            tracing::error!(
                code = "worktree_removal_incomplete",
                owner = %job.owner,
                path = %job.checkout.path,
                error = %trouble,
                "a worktree was not removed completely; trying again on the next pass"
            );
        }
    }
}

async fn remove(daemon: &AkortDaemon, job: &Job) -> Result<(), Trouble> {
    let git = RepoGit::open(Path::new(&job.checkout.bound_root)).await?;
    let Some(tip) = store_tip(daemon, &git, job).await? else {
        return Ok(());
    };
    if !take_folder(daemon, &git, job).await? {
        return Ok(());
    }
    if !wanted(daemon, job).await? {
        drop_branch(&git, job, &tip).await?;
    }
    settle(daemon, job).await
}

/// Steps 1 and 2: the merged tip, stored before anything is deleted; `None` when the worktree stays.
pub(super) async fn store_tip(
    daemon: &AkortDaemon,
    git: &RepoGit,
    job: &Job,
) -> Result<Option<String>, Trouble> {
    let checkout = &job.checkout;
    // Only our own removal takes the folder away after the tip was stored.
    if let Some(tip) = &checkout.tip_sha
        && is_gone(Path::new(&checkout.path)).await?
    {
        return Ok(Some(tip.clone()));
    }
    let tip = match inspect(git, job).await? {
        Inspection::Removable { tip } => tip,
        Inspection::Keep { reason } => {
            keep(daemon, job, reason).await?;
            return Ok(None);
        }
    };
    let (owner, generation, stored) = (job.owner.clone(), checkout.generation, tip.clone());
    let current = write(daemon, move |tx| {
        ledger::store_tip(tx, &owner, generation, &stored)
    })
    .await?;
    Ok(current.then_some(tip))
}

pub(super) async fn inspect(git: &RepoGit, job: &Job) -> Result<Inspection, Trouble> {
    let checkout = &job.checkout;
    let base_sha = checkout
        .base_sha
        .as_deref()
        .ok_or_else(|| Trouble::Git(format!("no base commit is stored for {}", checkout.branch)))?;
    let base_branch = checkout.base_branch.as_deref();
    let path = Path::new(&checkout.path);
    let found = git.inspect_checkout(path, &checkout.branch, base_sha, base_branch);
    Ok(found.await?)
}

/// Step 3. `false` when git refused and the untouched worktree is `Ready` again.
pub(super) async fn take_folder(
    daemon: &AkortDaemon,
    git: &RepoGit,
    job: &Job,
) -> Result<bool, Trouble> {
    let path = Path::new(&job.checkout.path);
    let reason = match git.remove_checkout(path).await? {
        Removal::Removed => return Ok(true),
        Removal::Refused { reason } => reason,
    };
    // An agent must never come back to a folder that is not whole.
    if let Err(error) = git.verify_checkout(path, &job.checkout.branch).await {
        let detail = Trouble::from(error);
        return Err(Trouble::Git(format!(
            "git refused ({reason}) and the folder cannot be used: {detail}"
        )));
    }
    keep(daemon, job, reason).await?;
    Ok(false)
}

/// The one read of step 4 that decides whether the branch goes.
pub(super) async fn wanted(daemon: &AkortDaemon, job: &Job) -> Result<bool, Trouble> {
    let owner = job.owner.clone();
    Ok(write(daemon, move |tx| Ok(ledger::still_wanted(tx, &owner))).await?)
}

pub(super) async fn drop_branch(git: &RepoGit, job: &Job, tip: &str) -> Result<(), Trouble> {
    let branch = &job.checkout.branch;
    if !git.delete_checkout_branch(branch, tip).await? {
        tracing::warn!(code = "worktree_branch_kept", owner = %job.owner, %branch, "branch kept: it moved or is checked out elsewhere");
    }
    Ok(())
}

/// Step 5.
pub(super) async fn settle(daemon: &AkortDaemon, job: &Job) -> Result<(), Trouble> {
    let (owner, generation) = (job.owner.clone(), job.checkout.generation);
    if write(daemon, move |tx| ledger::removed(tx, &owner, generation)).await? {
        tracing::info!(code = "worktree_removed", owner = %job.owner, path = %job.checkout.path, "a worktree was removed");
    } else {
        tracing::warn!(code = "worktree_result_stale", owner = %job.owner, "a worktree changed while it was removed; the result was dropped");
    }
    Ok(())
}

pub(super) async fn keep(daemon: &AkortDaemon, job: &Job, reason: String) -> Result<(), Trouble> {
    let (owner, generation) = (job.owner.clone(), job.checkout.generation);
    write(daemon, move |tx| {
        ledger::keep(tx, &owner, generation, &reason)
    })
    .await?;
    Ok(())
}

async fn is_gone(path: &Path) -> Result<bool, Trouble> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(Trouble::Git(format!("{}: {error}", path.display()))),
    }
}
