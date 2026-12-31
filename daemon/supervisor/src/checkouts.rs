//! The one worker that creates and removes the worktrees of agents, driven by the states in the ledger.

mod create;
mod ledger;
mod place;
mod remove;
mod sweep;

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_mission::mission::checkout::WAKE;
use parking_lot::Mutex;
use tokio::sync::{OwnedMutexGuard, Semaphore, SemaphorePermit};
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue_status};
use crate::plan_engine::pipelining::git::GitError;
use crate::state::CheckoutState;
use crate::storage::Tx;
use ledger::Job;
use place::Place;
pub(crate) use sweep::Sweeper;

/// Repositories worked on at the same time.
const PARALLEL: usize = 4;

static OPERATIONS: Semaphore = Semaphore::const_new(PARALLEL);
static REPOSITORIES: Mutex<BTreeMap<PathBuf, Arc<tokio::sync::Mutex<()>>>> =
    Mutex::new(BTreeMap::new());

/// Why a step stopped.
#[derive(Debug)]
enum Trouble {
    /// Git, the disk or the source; the text is for a person.
    Git(String),
    /// The ledger did not answer; the state is unchanged.
    Ledger(Status),
}

impl From<GitError> for Trouble {
    fn from(error: GitError) -> Self {
        Self::Git(format!("git {}: {}", error.op, error.stderr))
    }
}

impl From<Status> for Trouble {
    fn from(status: Status) -> Self {
        Self::Ledger(status)
    }
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Git(reason) => f.write_str(reason),
            Self::Ledger(status) => write!(f, "ledger: {status}"),
        }
    }
}

/// The right to run git in one repository; the sweep and the passes over `due` share it.
struct Turn {
    _repository: OwnedMutexGuard<()>,
    _operation: SemaphorePermit<'static>,
}

async fn turn(bound_root: &Path) -> Turn {
    let repository = {
        let mut repositories = REPOSITORIES.lock();
        repositories
            .entry(bound_root.to_owned())
            .or_default()
            .clone()
    };
    // The repository comes first, so a queue at one of them leaves the other places free.
    let _repository = repository.lock_owned().await;
    let _operation = OPERATIONS
        .acquire()
        .await
        .expect("the semaphore is never closed");
    Turn {
        _repository,
        _operation,
    }
}

/// One writer transaction; a rejection writes nothing and becomes an error status.
async fn write<R: Send + 'static>(
    daemon: &AkortDaemon,
    body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
) -> Result<R, Status> {
    daemon.host(body).await?.map_err(issue_status)
}

/// `job` as it is stored now; `None` when something else has changed its state since it was read.
fn current(daemon: &AkortDaemon, job: &Job) -> Option<Job> {
    let checkout = daemon.read(|state| {
        let meta = state.internal.agents.get(&job.owner)?;
        meta.checkout.clone()
    })?;
    let same =
        checkout.generation == job.checkout.generation && checkout.state == job.checkout.state;
    same.then(|| Job {
        checkout,
        ..job.clone()
    })
}

/// Handles due checkouts at boot, on every wake and on every maintenance tick, until daemon shutdown.
pub(crate) async fn run(daemon: Arc<AkortDaemon>) {
    let mut shutdown = daemon.shutdown_receiver();
    let work = async {
        loop {
            let woken = WAKE.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if let Err(status) = run_due(&daemon).await {
                tracing::warn!(code = "checkout_pass_failed", %status, "due worktrees could not be read; trying again on the next wake");
            }
            woken.await;
        }
    };
    // Dropping the pass kills its git child; the next boot goes on from the stored state.
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|stopped| *stopped) => {}
        () = work => {}
    }
}

/// One pass over `ledger::due`. A job that fails is logged and the others go on.
pub(crate) async fn run_due(daemon: &AkortDaemon) -> Result<(), Status> {
    let mut repositories: BTreeMap<PathBuf, Vec<(Job, Place)>> = BTreeMap::new();
    for job in write(daemon, ledger::due).await? {
        match place::of(daemon, &job).await {
            Ok(place) => repositories
                .entry(place.bound_root.clone())
                .or_default()
                .push((job, place)),
            Err(trouble) => create::give_up(daemon, &job, trouble).await,
        }
    }
    let queue = Mutex::new(VecDeque::from_iter(repositories.into_values()));
    // As many as `PARALLEL`.
    tokio::join!(
        work_off(daemon, &queue),
        work_off(daemon, &queue),
        work_off(daemon, &queue),
        work_off(daemon, &queue),
    );
    Ok(())
}

/// Each entry is all the work of one repository.
async fn work_off(daemon: &AkortDaemon, queue: &Mutex<VecDeque<Vec<(Job, Place)>>>) {
    loop {
        let next = queue.lock().pop_front();
        let Some(jobs) = next else {
            return;
        };
        for (job, place) in jobs {
            handle(daemon, &job, &place).await;
        }
    }
}

async fn handle(daemon: &AkortDaemon, job: &Job, place: &Place) {
    let _turn = turn(&place.bound_root).await;
    let Some(job) = current(daemon, job) else {
        tracing::debug!(owner = %job.owner, "a worktree changed before its turn came");
        return;
    };
    match job.checkout.state {
        CheckoutState::Provisioning => create::run(daemon, &job, place).await,
        CheckoutState::Removing => remove::run(daemon, &job).await,
        state => {
            tracing::error!(code = "checkout_not_due", owner = %job.owner, ?state, "a worktree without work was listed as due");
        }
    }
}

#[cfg(test)]
mod tests;
