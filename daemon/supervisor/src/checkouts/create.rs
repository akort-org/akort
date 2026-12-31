//! `Provisioning` to `Ready` or `Failed`.

use std::path::{Path, PathBuf};
use std::time::Instant;

use super::ledger::{self, Created, Job, Plan, Source};
use super::place::{Place, canonical};
use super::{Trouble, WAKE, current, write};
use crate::daemon::AkortDaemon;
use crate::plan_engine::pipelining::git::RepoGit;
use crate::plan_engine::pipelining::git::checkout::{Base, CheckoutSpec};

/// Where a worktree starts, and how many uncommitted files of the source it leaves behind.
struct Start {
    base: Base,
    uncommitted: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Ready,
    /// The source's own worktree is not finished; whatever finishes it wakes the worker.
    Waiting,
    /// The checkout changed meanwhile, so this result was dropped.
    Stale,
}

pub(super) async fn run(daemon: &AkortDaemon, job: &Job, place: &Place) {
    let started = Instant::now();
    match create(daemon, job, place).await {
        Ok(Outcome::Ready) => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            tracing::info!(
                code = "worktree_created",
                owner = %job.owner,
                path = %place.path.display(),
                adopted = job.checkout.adopted,
                elapsed_ms,
                "a worktree is ready"
            );
            WAKE.notify_one();
        }
        Ok(Outcome::Waiting) => {
            tracing::debug!(owner = %job.owner, "a worktree waits for the folder it starts from");
        }
        Ok(Outcome::Stale) => {
            tracing::info!(code = "worktree_result_stale", owner = %job.owner, "a worktree changed while it was created; the result was dropped");
        }
        Err(trouble) => give_up(daemon, job, trouble).await,
    }
}

/// Stores why a worktree cannot be created. Without the ledger it stays `Provisioning` for the next pass.
pub(super) async fn give_up(daemon: &AkortDaemon, job: &Job, trouble: Trouble) {
    let reason = match trouble {
        Trouble::Git(reason) => reason,
        Trouble::Ledger(status) => {
            tracing::warn!(code = "checkout_job_failed", owner = %job.owner, %status, "a worktree was not created; trying again on the next pass");
            return;
        }
    };
    tracing::warn!(code = "worktree_failed", owner = %job.owner, %reason, "a worktree cannot be created");
    let (owner, generation) = (job.owner.clone(), job.checkout.generation);
    let stored = write(daemon, move |tx| {
        ledger::failed(tx, &owner, generation, &reason)
    })
    .await;
    match stored {
        // Children that wait for this folder have to hear of it.
        Ok(true) => WAKE.notify_one(),
        Ok(false) => {
            tracing::info!(code = "worktree_result_stale", owner = %job.owner, "a worktree changed before its failure was stored");
        }
        Err(status) => {
            tracing::warn!(code = "checkout_job_failed", owner = %job.owner, %status, "the failure of a worktree was not stored; trying again on the next pass");
        }
    }
}

async fn create(daemon: &AkortDaemon, job: &Job, place: &Place) -> Result<Outcome, Trouble> {
    let git = RepoGit::open(&place.bound_root).await?;
    let Some((job, uncommitted)) = prepare(daemon, &git, job, place).await? else {
        return Ok(match current(daemon, job) {
            Some(_) => Outcome::Waiting,
            None => Outcome::Stale,
        });
    };
    make(&git, &job).await?;
    finish(daemon, &git, &job, uncommitted).await
}

/// Resolves and stores where the worktree starts; `None` while the source is not ready or when the job is stale.
pub(super) async fn prepare(
    daemon: &AkortDaemon,
    git: &RepoGit,
    job: &Job,
    place: &Place,
) -> Result<Option<(Job, usize)>, Trouble> {
    let checkout = &job.checkout;
    if checkout.was_ready {
        return Ok(Some((job.clone(), 0)));
    }
    let start = if checkout.adopted {
        adopted_start(git, job, &place.path).await.map(Some)
    } else {
        start(daemon, git, job, place).await
    };
    let start = match (start, &checkout.base_sha) {
        (Ok(Some(start)), _) => start,
        // The base is fixed since an earlier try, so the source only told how much it leaves behind.
        (Ok(None) | Err(Trouble::Git(_)), Some(sha)) if !checkout.adopted => {
            tracing::warn!(code = "checkout_uncommitted_unknown", owner = %job.owner, "the source of a worktree cannot be read any more, so its uncommitted files are not counted");
            Start {
                base: Base {
                    sha: sha.clone(),
                    branch: checkout.base_branch.clone(),
                },
                uncommitted: 0,
            }
        }
        (Ok(None), _) => return Ok(None),
        (Err(trouble), _) => return Err(trouble),
    };
    let branch = match (&start.base.branch, checkout.adopted) {
        (Some(branch), true) => branch.clone(),
        _ => format!("akort/{}/{}", job.mission_id, job.owner),
    };
    let plan = Plan {
        path: place.path.clone(),
        cwd: place.cwd.clone(),
        bound_root: place.bound_root.clone(),
        branch,
        base_sha: start.base.sha,
        base_branch: start.base.branch,
    };
    let (owner, generation) = (job.owner.clone(), checkout.generation);
    let stored = write(daemon, move |tx| {
        ledger::store_plan(tx, &owner, generation, plan)
    })
    .await?;
    if !stored {
        return Ok(None);
    }
    // An earlier plan keeps its base and branch, so what is stored counts and not what was just found.
    Ok(current(daemon, job).map(|job| (job, start.uncommitted)))
}

async fn adopted_start(git: &RepoGit, job: &Job, path: &Path) -> Result<Start, Trouble> {
    let found = git.adopted_branch(path).await?;
    let stored = &job.checkout.branch;
    let branch = if stored.is_empty() {
        found
    } else {
        stored.clone()
    };
    git.verify_checkout(path, &branch).await?;
    let sha = git.resolve_base(path).await?.sha;
    Ok(Start {
        base: Base {
            sha,
            branch: Some(branch),
        },
        uncommitted: 0,
    })
}

/// `None` while the folder it starts from is being created or removed.
async fn start(
    daemon: &AkortDaemon,
    git: &RepoGit,
    job: &Job,
    place: &Place,
) -> Result<Option<Start>, Trouble> {
    let asked = job.clone();
    let source = write(daemon, move |tx| Ok(ledger::source(tx, &asked))).await?;
    let folder = match source {
        Source::ProjectHead => place.launch.clone().ok_or_else(|| {
            Trouble::Git("the project folder of this worktree is unknown".to_owned())
        })?,
        Source::Folder { path } => path,
        Source::Commit { sha, branch } => {
            return Ok(Some(Start {
                base: Base {
                    sha,
                    branch: Some(branch),
                },
                uncommitted: 0,
            }));
        }
        Source::Wait => return Ok(None),
        Source::Refused { reason } => return Err(Trouble::Git(reason)),
    };
    let base = git.resolve_base(&folder).await?;
    let uncommitted = git.uncommitted(&folder).await.unwrap_or_else(|error| {
        tracing::warn!(code = "checkout_uncommitted_unknown", owner = %job.owner, folder = %folder.display(), error = %Trouble::from(error), "the uncommitted files of the source folder are not counted");
        0
    });
    Ok(Some(Start { base, uncommitted }))
}

/// Runs git for the stored plan. Safe to repeat; an adopted worktree is only looked at.
pub(super) async fn make(git: &RepoGit, job: &Job) -> Result<(), Trouble> {
    let checkout = &job.checkout;
    let path = Path::new(&checkout.path);
    if !checkout.adopted {
        let base_sha = checkout.base_sha.as_deref().ok_or_else(|| {
            Trouble::Git(format!("no base commit is stored for {}", checkout.branch))
        })?;
        git.create_checkout(&CheckoutSpec {
            path,
            branch: &checkout.branch,
            base_sha,
            tip_sha: checkout.tip_sha.as_deref(),
            was_ready: checkout.was_ready,
        })
        .await?;
    }
    git.verify_checkout(path, &checkout.branch).await?;
    let cwd = PathBuf::from(&checkout.cwd);
    let found = canonical(&cwd).await?;
    let is_dir = tokio::fs::metadata(&found).await.is_ok_and(|m| m.is_dir());
    if found != cwd || !is_dir {
        return Err(Trouble::Git(format!(
            "the project folder {} is not an ordinary folder at this commit",
            cwd.display()
        )));
    }
    Ok(())
}

async fn finish(
    daemon: &AkortDaemon,
    git: &RepoGit,
    job: &Job,
    uncommitted: usize,
) -> Result<Outcome, Trouble> {
    let path = Path::new(&job.checkout.path);
    let mut created = Created {
        uncommitted,
        ..Default::default()
    };
    match git.resolve_base(path).await {
        Ok(base) => created.head = Some(base.sha),
        Err(error) => {
            tracing::warn!(code = "checkout_head_unknown", owner = %job.owner, folder = %path.display(), error = %Trouble::from(error), "the commit of a new worktree cannot be named to its agent");
        }
    }
    match git.checkout_notes(path).await {
        Ok(notes) => {
            created.submodules = notes.submodules;
            created.filters = notes.filters;
        }
        Err(error) => {
            tracing::warn!(code = "checkout_notes_unknown", owner = %job.owner, folder = %path.display(), error = %Trouble::from(error), "the agent is not told whether submodules or content filters are missing");
        }
    }
    let (owner, generation) = (job.owner.clone(), job.checkout.generation);
    let ready = write(daemon, move |tx| {
        ledger::ready(tx, &owner, generation, created)
    })
    .await?;
    Ok(if ready {
        Outcome::Ready
    } else {
        Outcome::Stale
    })
}
