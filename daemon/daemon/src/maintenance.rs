//! Periodic and boot-time housekeeping: staged GC, verify orphans, lane reconcile recovery, docs reconcile, watcher runs, event log retention.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tonic::Status;

use crate::daemon::AkortDaemon;
pub use crate::daemon::config::DEFAULT_MAINTENANCE_INTERVAL;
use crate::plan_engine::verify::VerifyConfig;
use crate::retention::Retention;
use crate::staging::sweep_staged;

/// Floor for the tick period; `tokio::time::interval` panics on zero.
pub const MIN_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);

/// One maintenance tick at `now`; tests call it directly.
pub async fn run_maintenance(
    daemon: &AkortDaemon,
    verify: &VerifyConfig,
    now: DateTime<Utc>,
) -> Result<(), Status> {
    crate::staging::gc_staged(daemon, now).await?;
    crate::plan_engine::verify::sweep_orphans(daemon, verify, now).await?;
    crate::plan_engine::pipelining::recover(daemon).await?;
    crate::docs::reconcile(daemon).await?;
    crate::mission::watchers::recover_stranded(daemon, now).await?;
    crate::mission::waves::rearm_released_wakes(daemon, now).await?;
    crate::mission::rotation::recover_pending(daemon).await?;
    crate::mission::watchers::run_due(daemon, now).await
}

/// Runs once after open, before serving: crash recovery for verify, lane reconciles, docs and watchers.
pub async fn boot_pass(daemon: &AkortDaemon, verify: &VerifyConfig) -> Result<(), Status> {
    let now = daemon.now();
    crate::plan_engine::verify::sweep_orphans(daemon, verify, now).await?;
    crate::plan_engine::pipelining::recover(daemon).await?;
    crate::docs::reconcile(daemon).await?;
    crate::mission::watchers::recover_stranded(daemon, now).await
}

/// Ticks `run_maintenance` and an event log pass every `interval` (raised to `MIN_MAINTENANCE_INTERVAL`) until daemon shutdown.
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
    mut retention: Retention,
) -> tokio::task::JoinHandle<()> {
    let interval = interval.max(MIN_MAINTENANCE_INTERVAL);
    let mut shutdown = crate::internal::shutdown_tx(&daemon).subscribe();
    tokio::spawn(async move {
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
            if ticked && let Err(status) = run_maintenance(&daemon, &verify, daemon.now()).await {
                tracing::warn!(%status, "maintenance tick failed; retrying next tick");
            }
            let pruned = retention.pass(&daemon).await;
            next_pass = retention.next_pass(&pruned);
        }
    })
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
