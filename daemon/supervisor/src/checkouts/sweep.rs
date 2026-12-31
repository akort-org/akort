//! Finds finished worktrees that may go, and removes them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use akort_daemon_mission::mission::checkout;
use tonic::Status;

use super::ledger::{self, Job};
use super::{Trouble, remove, turn, write};
use crate::daemon::AkortDaemon;
use crate::plan_engine::pipelining::git::RepoGit;
use crate::plan_engine::pipelining::git::checkout::Inspection;
use crate::state::CheckoutState;

/// Worktrees looked at, and so at most removed, in one tick.
const PER_TICK: usize = 20;
/// Retained worktrees above which every tick says so.
const RETAINED_REPORT: usize = 50;

/// Everything whose change can turn a kept worktree into a removable one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct View {
    generation: u64,
    ended_at_ms: Option<i64>,
    tip: Option<String>,
    base: Option<String>,
    head: Option<String>,
}

#[derive(Debug, Default)]
struct Seen {
    /// `None` when the last look decided nothing.
    view: Option<View>,
    /// Number of the look; 0 is never.
    checked: u64,
}

/// Remembers between ticks what was looked at, and in which order.
#[derive(Default)]
pub(crate) struct Sweeper {
    seen: BTreeMap<String, Seen>,
    looks: u64,
}

impl Sweeper {
    pub(crate) async fn sweep(&mut self, daemon: &AkortDaemon) -> Result<(), Status> {
        let jobs = write(daemon, |tx| Ok(ledger::candidates(tx))).await?;
        let owners: BTreeSet<&str> = jobs.iter().map(|job| job.owner.as_str()).collect();
        self.seen.retain(|owner, _| owners.contains(owner.as_str()));
        let mut repositories: BTreeMap<PathBuf, Vec<Job>> = BTreeMap::new();
        for job in jobs {
            let root = PathBuf::from(&job.checkout.bound_root);
            repositories.entry(root).or_default().push(job);
        }
        let mut opened = BTreeMap::new();
        let mut moved = Vec::new();
        for (root, jobs) in repositories {
            let (git, tips) = match tips(&root).await {
                Ok(found) => found,
                Err(error) => {
                    tracing::warn!(code = "worktree_sweep_failed", repository = %root.display(), %error, "the finished worktrees of a repository were not checked; trying again on the next tick");
                    continue;
                }
            };
            for job in jobs {
                let view = view(daemon, &job, &tips);
                let seen = self.seen.get(&job.owner);
                if seen.and_then(|seen| seen.view.as_ref()) != Some(&view) {
                    moved.push((seen.map_or(0, |seen| seen.checked), job, view));
                }
            }
            opened.insert(root, git);
        }
        moved.sort_by(|(a, x, _), (b, y, _)| (a, &x.owner).cmp(&(b, &y.owner)));
        for (_, job, view) in moved.into_iter().take(PER_TICK) {
            let Some(git) = opened.get(Path::new(&job.checkout.bound_root)) else {
                continue;
            };
            let decided = check(daemon, git, &job).await.unwrap_or_else(|error| {
                tracing::warn!(code = "worktree_check_failed", owner = %job.owner, path = %job.checkout.path, %error, "a finished worktree was not checked; trying again on the next tick");
                false
            });
            self.looks += 1;
            let view = decided.then(|| View {
                generation: generation(daemon, &job),
                ..view
            });
            let seen = Seen {
                view,
                checked: self.looks,
            };
            self.seen.insert(job.owner, seen);
        }
        report_retained(daemon);
        Ok(())
    }
}

async fn tips(root: &Path) -> Result<(RepoGit, BTreeMap<String, String>), Trouble> {
    let _turn = turn(root).await;
    let git = RepoGit::open(root).await?;
    let tips = git.branch_tips().await?;
    Ok((git, tips))
}

fn view(daemon: &AkortDaemon, job: &Job, tips: &BTreeMap<String, String>) -> View {
    let branch = |name: &str| tips.get(&format!("refs/heads/{name}")).cloned();
    let ended_at_ms = daemon.read(|state| {
        let meta = state.internal.agents.get(&job.owner)?;
        meta.ended_at_ms
    });
    View {
        generation: job.checkout.generation,
        ended_at_ms,
        tip: branch(&job.checkout.branch),
        base: job.checkout.base_branch.as_deref().and_then(branch),
        head: tips.get("HEAD").cloned(),
    }
}

/// A refused removal returns to `Ready` under a new generation, which must not look like news on the next tick.
fn generation(daemon: &AkortDaemon, job: &Job) -> u64 {
    daemon
        .read(|state| {
            let meta = state.internal.agents.get(&job.owner)?;
            meta.checkout.as_ref().map(|checkout| checkout.generation)
        })
        .unwrap_or(job.checkout.generation)
}

/// Looks at one candidate and removes it if it may go; `false` when only a refused reservation kept it.
async fn check(daemon: &AkortDaemon, git: &RepoGit, job: &Job) -> Result<bool, Trouble> {
    let _turn = turn(Path::new(&job.checkout.bound_root)).await;
    if let Inspection::Keep { reason } = remove::inspect(git, job).await? {
        remove::keep(daemon, job, reason).await?;
        return Ok(true);
    }
    let Some(reserved) = reserve(daemon, job).await? else {
        tracing::debug!(owner = %job.owner, "a finished worktree is still in use");
        return Ok(false);
    };
    remove::run(daemon, &reserved).await;
    Ok(true)
}

/// The job as it is once `Removing` is committed; `None` when it may not go.
pub(super) async fn reserve(daemon: &AkortDaemon, job: &Job) -> Result<Option<Job>, Trouble> {
    let (owner, generation) = (job.owner.clone(), job.checkout.generation);
    let reserved = write(daemon, move |tx| ledger::reserve(tx, &owner, generation)).await?;
    let Some(generation) = reserved else {
        return Ok(None);
    };
    let checkout = daemon.read(|state| {
        let meta = state.internal.agents.get(&job.owner)?;
        meta.checkout.clone()
    });
    Ok(checkout
        .filter(|checkout| checkout.generation == generation)
        .map(|checkout| Job {
            checkout,
            ..job.clone()
        }))
}

fn report_retained(daemon: &AkortDaemon) {
    let (count, oldest_ms) = daemon.read(|state| {
        let retained = state.internal.agents.iter().filter(|(owner, meta)| {
            let ours = meta.checkout.as_ref().is_some_and(|checkout| {
                checkout.state == CheckoutState::Ready && !checkout.adopted
            });
            ours && !checkout::wanted(state, owner)
        });
        retained.fold((0_usize, None::<i64>), |(count, oldest), (_, meta)| {
            let ended = [oldest, meta.ended_at_ms].into_iter().flatten().min();
            (count + 1, ended)
        })
    });
    if count > RETAINED_REPORT {
        let oldest_hours =
            oldest_ms.map(|ended| (daemon.now().timestamp_millis() - ended) / 3_600_000);
        tracing::warn!(
            code = "worktrees_retained",
            count,
            oldest_hours,
            "many worktrees of finished agents are still on disk"
        );
    }
}
