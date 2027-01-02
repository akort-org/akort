//! Periodic and boot-time housekeeping: ended lease holders, missed completions, worktrees, staged GC, verify orphans, lane reconcile recovery, docs reconcile, watcher runs, event log retention.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tonic::Status;

use akort_daemon_containment::process::holders::sweep_holders;
use akort_daemon_kernel::staging::sweep_staged;
use akort_daemon_mission::mission::{checkout, completion};

use crate::checkouts::{self, Sweeper};
use crate::daemon::AkortDaemon;
pub use crate::daemon::config::DEFAULT_MAINTENANCE_INTERVAL;
use crate::error::{Rejection, issue_status};
use crate::plan_engine::verify::VerifyConfig;
use crate::retention::Retention;
use crate::storage::Tx;

/// Floor for the tick period; `tokio::time::interval` panics on zero.
pub const MIN_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);

/// One maintenance tick at `now`; tests call it directly.
pub async fn run_maintenance(
    daemon: &AkortDaemon,
    verify: &VerifyConfig,
    now: DateTime<Utc>,
) -> Result<(), Status> {
    end_holders(daemon).await;
    logged(daemon, "completion_backstop_failed", |tx| {
        completion::backstop(tx).map(drop)
    })
    .await;
    gc_staged(daemon, now).await?;
    crate::plan_engine::verify::sweep_orphans(daemon, verify, now).await?;
    crate::plan_engine::pipelining::recover(daemon).await?;
    crate::docs_watch::reconcile(daemon).await?;
    crate::watchers::recover_stranded(daemon, now).await?;
    crate::watchers::rearm_released_wakes(daemon, now).await?;
    crate::rotation_sink::recover_pending(daemon).await?;
    crate::watchers::run_due(daemon, now).await
}

/// Ends leases and waiters whose holder has ended.
async fn end_holders(daemon: &AkortDaemon) {
    logged(daemon, "lease_sweep_failed", sweep_holders).await;
}

/// One transaction whose failure is logged and stops nothing else.
async fn logged(
    daemon: &AkortDaemon,
    code: &'static str,
    step: impl FnOnce(&mut Tx) -> Result<(), Rejection> + Send + 'static,
) {
    let done = daemon.host(step).await;
    if let Err(status) = done.and_then(|done| done.map_err(issue_status)) {
        tracing::error!(code, %status, "a maintenance step failed; trying again on the next tick");
    }
}

/// Runs once after open, before serving: ended lease holders, crash recovery for verify, lane reconciles, docs and watchers.
pub async fn boot_pass(daemon: &AkortDaemon, verify: &VerifyConfig) -> Result<(), Status> {
    let now = daemon.now();
    end_holders(daemon).await;
    crate::plan_engine::verify::sweep_orphans(daemon, verify, now).await?;
    crate::plan_engine::pipelining::recover(daemon).await?;
    crate::docs_watch::reconcile(daemon).await?;
    crate::watchers::recover_stranded(daemon, now).await
}

/// Runs the worktree worker, and ticks `run_maintenance`, the worktree sweep and an event log pass every `interval` (raised to `MIN_MAINTENANCE_INTERVAL`) until daemon shutdown.
pub fn spawn_maintenance(
    daemon: Arc<AkortDaemon>,
    verify: VerifyConfig,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    let retention = Retention::new(&daemon);
    spawn_with_retention(daemon, verify, interval, retention)
}

/// [`spawn_maintenance`], passing over the event log again between ticks while it has more to delete.
pub(crate) fn spawn_with_retention(
    daemon: Arc<AkortDaemon>,
    verify: VerifyConfig,
    interval: Duration,
    retention: Retention,
) -> tokio::task::JoinHandle<()> {
    let interval = interval.max(MIN_MAINTENANCE_INTERVAL);
    tokio::spawn(async move {
        let ticks = tick(&daemon, &verify, interval, retention);
        tokio::join!(ticks, checkouts::run(daemon.clone()));
    })
}

async fn tick(
    daemon: &AkortDaemon,
    verify: &VerifyConfig,
    interval: Duration,
    mut retention: Retention,
) {
    let mut shutdown = daemon.shutdown_receiver();
    let mut sweeper = Sweeper::default();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick fires immediately; boot_pass already covered startup.
    ticker.tick().await;
    let mut next_pass = None;
    loop {
        let pass_again = tokio::time::sleep(next_pass.unwrap_or_default());
        let ticked = tokio::select! {
            _ = shutdown.wait_for(|stopped| *stopped) => return,
            _ = ticker.tick() => true,
            () = pass_again, if next_pass.is_some() => false,
        };
        if ticked {
            let passed = run_maintenance(daemon, verify, daemon.now()).await;
            if *shutdown.borrow() {
                return;
            }
            if let Err(status) = passed {
                tracing::warn!(%status, "maintenance tick failed; retrying next tick");
            }
            // The retry of a git step that failed and left its row as it was.
            daemon.wakes().now(checkout::CHECKOUT);
            let swept = tokio::select! {
                biased;
                _ = shutdown.wait_for(|stopped| *stopped) => return,
                swept = sweeper.sweep(daemon) => swept,
            };
            if let Err(status) = swept {
                tracing::warn!(code = "worktree_sweep_failed", %status, "finished worktrees were not checked; trying again on the next tick");
            }
        }
        let pruned = retention.pass(daemon).await;
        next_pass = retention.next_pass(&pruned);
    }
}

/// Maintenance GC of idle unsealed chunks and aged sealed/consumed batches, skipping live references; returns rows removed.
pub async fn gc_staged(
    daemon: &crate::daemon::AkortDaemon,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<u64, tonic::Status> {
    daemon
        .host(move |tx| sweep_staged(tx, now.timestamp_millis()))
        .await?
        .map_err(|rejection| tonic::Status::internal(format!("staged gc rejected: {rejection:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::at;

    #[tokio::test]
    async fn maintenance_loop_exits_on_shutdown() {
        let dir = std::env::temp_dir().join(format!("akort-maintenance-{}", uuid::Uuid::now_v7()));
        let clock = Arc::new(ManualClock::new(at(10, 0)));
        let daemon =
            AkortDaemon::open(DaemonConfig::new(&dir).with_clock(clock)).expect("open daemon");
        let handle = spawn_maintenance(
            daemon.clone(),
            VerifyConfig::default(),
            DEFAULT_MAINTENANCE_INTERVAL,
        );
        tokio::task::yield_now().await;
        assert!(!handle.is_finished());
        daemon.shutdown();
        handle.await.expect("maintenance task exits cleanly");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn zero_interval_is_clamped_and_the_loop_keeps_running() {
        let dir = std::env::temp_dir().join(format!("akort-maintenance-{}", uuid::Uuid::now_v7()));
        let clock = Arc::new(ManualClock::new(at(10, 0)));
        let daemon =
            AkortDaemon::open(DaemonConfig::new(&dir).with_clock(clock)).expect("open daemon");
        let handle = spawn_maintenance(daemon.clone(), VerifyConfig::default(), Duration::ZERO);
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            !handle.is_finished(),
            "a zero interval must not panic the task"
        );
        daemon.shutdown();
        handle.await.expect("maintenance task exits cleanly");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
