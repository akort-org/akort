//! The one code path that moves a lane's worktree: claim, plan, journal, fast-forward, settle.

pub(crate) mod claim;
mod moves;
mod plan;
mod settle;

use std::sync::Arc;
use std::time::Duration;

use tonic::Status;

use super::git::RepoGit;
pub(crate) use crate::bound::reconcile_wait::SETTLED;
pub use crate::bound::reconcile_wait::intent_note;
#[cfg(test)]
use crate::bound::reconcile_wait::wait_intent;
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue_status};
pub(crate) use crate::plan_engine::pipelining::wake::{WAKE, wake};
use crate::storage::Tx;
use claim::Claim;
use plan::Next;

/// Held from claim to settle, so two runs never touch refs together and a claimed row seen under it is stranded.
static ENGINE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Fallback tick: the wake permit is process-wide.
const IDLE_TICK: Duration = Duration::from_secs(5);

/// Where `run_one` stops; the later variants simulate a crash at that durability boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAt {
    Settled,
    /// The move is journaled; git has not run.
    Journaled,
    /// Git has run; the settle transaction never happened.
    RefMoved,
}

/// One writer transaction; a rejection writes nothing and becomes an error status.
async fn write<R: Send + 'static>(
    daemon: &AkortDaemon,
    body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
) -> Result<R, Status> {
    daemon.host(body).await?.map_err(issue_status)
}

/// Runs the oldest pending intent once and returns its key; an overtaken run leaves the row pending again.
pub async fn run_one(daemon: &AkortDaemon, stop: StopAt) -> Result<Option<String>, Status> {
    let _engine = ENGINE.lock().await;
    let claim = write(daemon, claim::next).await?.map(Arc::new);
    // The claim may have retired rows that someone waits for.
    SETTLED.notify_waiters();
    let Some(claim) = claim else {
        return Ok(None);
    };
    let node_id = claim.node_id();
    if let Some(open) = daemon.read(|s| s.internal.pipelining.moves.get(node_id).cloned()) {
        moves::resolve_open(daemon, node_id, open).await?;
        release(daemon, &claim, "an interrupted move had to be resolved").await?;
    } else {
        let draft = plan::draft(daemon, &claim.seen.facts).await?;
        carry_out(daemon, &claim, draft, stop).await?;
    }
    SETTLED.notify_waiters();
    Ok(Some(claim.intent.key.clone()))
}

async fn carry_out(
    daemon: &AkortDaemon,
    claim: &Arc<Claim>,
    draft: plan::Draft,
    stop: StopAt,
) -> Result<(), Status> {
    match draft.confirm(daemon, claim).await {
        Next::Replan(why) => release(daemon, claim, &why).await,
        Next::Settle(settlement, note) => settle_unmoved(daemon, claim, settlement, note).await,
        Next::Move { git, record } => moves::run(daemon, claim, &git, record, stop).await,
    }
}

async fn release(daemon: &AkortDaemon, claim: &Arc<Claim>, why: &str) -> Result<(), Status> {
    let (claim, why) = (claim.clone(), why.to_owned());
    write(daemon, move |tx| claim::release(tx, &claim, &why)).await
}

/// Settles a plan that moves nothing, unless what it was based on changed.
async fn settle_unmoved(
    daemon: &AkortDaemon,
    claim: &Arc<Claim>,
    settlement: settle::Settlement,
    note: Option<String>,
) -> Result<(), Status> {
    let claim = claim.clone();
    write(daemon, move |tx| {
        if let Some(why) = claim::overtaken(tx, &claim)? {
            return claim::release(tx, &claim, why);
        }
        settle::apply(tx, &claim.seen.facts, settlement)?;
        if let Some(note) = note {
            claim::leave_note(tx, &claim, note)?;
        }
        claim::finish(tx, &claim)
    })
    .await
}

/// Boot and maintenance: resolves every journaled move, then returns stranded claims to pending.
pub async fn recover(daemon: &AkortDaemon) -> Result<(), Status> {
    let _engine = ENGINE.lock().await;
    let open = daemon.read(|s| s.internal.pipelining.moves.clone());
    for (node_id, record) in open {
        // One lane that cannot be settled must not keep the daemon from booting.
        if let Err(status) = moves::resolve_open(daemon, &node_id, record).await {
            tracing::error!(%node_id, %status, "journaled move not resolved; the lane stays blocked until the next maintenance tick");
        }
    }
    let stranded = write(daemon, claim::requeue_stranded).await?;
    SETTLED.notify_waiters();
    if stranded > 0 {
        tracing::warn!(
            stranded,
            "reconcile runs were interrupted; running them again"
        );
        wake();
    }
    Ok(())
}

/// Drains reconcile intents until daemon shutdown, one at a time.
pub fn spawn_reconcile_worker(daemon: Arc<AkortDaemon>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run(daemon))
}

async fn run(daemon: Arc<AkortDaemon>) {
    let mut shutdown = daemon.shutdown_receiver();
    let mut git_checked = false;
    while !*shutdown.borrow() {
        let woken = WAKE.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        if !git_checked && !daemon.read(|s| s.internal.pipelining.is_empty()) {
            git_checked = true;
            report_unusable_git().await;
        }
        match run_one(&daemon, StopAt::Settled).await {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(_) if *shutdown.borrow() => break,
            Err(status) => {
                tracing::warn!(%status, "reconcile run failed; its claim is left for recovery");
            }
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => {}
            () = &mut woken => {}
            () = tokio::time::sleep(IDLE_TICK) => {}
        }
    }
}

async fn report_unusable_git() {
    if let Err(error) = RepoGit::open(&std::env::temp_dir()).await {
        tracing::error!(op = error.op, detail = %error.stderr, "git cannot reconcile speculative lanes");
    }
}

#[cfg(test)]
mod tests;
