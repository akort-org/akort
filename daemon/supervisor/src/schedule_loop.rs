use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use akort_daemon_mission::scheduled_tasks::{
    FireStep, MAX_LOOP_SLEEP_MS, RunDueReport, SCHEDULE, fire_task_at_ms, retry_backoff,
    task_sort_key,
};
use akort_proto::v1;
use chrono::{DateTime, Utc};
use tokio::sync::watch;

use crate::daemon::AkortDaemon;

pub fn earliest_next_run_ms(daemon: &AkortDaemon) -> Option<i64> {
    daemon.read(|state| {
        state
            .rows::<v1::ScheduledTask>()
            .values()
            .filter(|task| task.enabled)
            .filter_map(|task| task.next_run_at_ms)
            .min()
    })
}

#[derive(Clone)]
struct ClaimGate {
    draining: Arc<std::sync::atomic::AtomicBool>,
    shutdown: watch::Receiver<bool>,
    stop_rx: Option<watch::Receiver<bool>>,
}

impl ClaimGate {
    fn new(daemon: &AkortDaemon, stop_rx: Option<&watch::Receiver<bool>>) -> Self {
        Self {
            draining: daemon.draining_flag(),
            shutdown: daemon.shutdown_receiver(),
            stop_rx: stop_rx.cloned(),
        }
    }

    fn halted(&self) -> bool {
        self.draining.load(Ordering::Acquire)
            || *self.shutdown.borrow()
            || self.stop_rx.as_ref().is_some_and(|rx| *rx.borrow())
    }
}

async fn run_due_batch(
    daemon: &AkortDaemon,
    now: DateTime<Utc>,
    stop_rx: Option<&watch::Receiver<bool>>,
) -> RunDueReport {
    let gate = ClaimGate::new(daemon, stop_rx);
    if gate.halted() {
        return RunDueReport {
            fired: 0,
            tx_errors: 0,
            halted: true,
        };
    }
    let now_ms = now.timestamp_millis();
    let due_ids: Vec<String> = daemon.read(|state| {
        let mut due: Vec<&v1::ScheduledTask> = state
            .rows::<v1::ScheduledTask>()
            .values()
            .filter(|t| t.enabled && t.next_run_at_ms.is_some_and(|at| at <= now_ms))
            .collect();
        due.sort_by(|a, b| task_sort_key(a).cmp(&task_sort_key(b)));
        due.into_iter().map(|t| t.id.clone()).collect()
    });

    let mut report = RunDueReport {
        fired: 0,
        tx_errors: 0,
        halted: false,
    };
    for task_id in due_ids {
        if gate.halted() {
            report.halted = true;
            break;
        }
        let id = task_id.clone();
        let tx_gate = gate.clone();
        match daemon
            .host(move |tx| {
                // Serialize admission with the writer so drain/shutdown/stop_rx never races a claim.
                if tx_gate.halted() {
                    return Ok(FireStep::Halted);
                }
                match fire_task_at_ms(tx, &id, now_ms, false)? {
                    Some(_) => Ok(FireStep::Fired),
                    None => Ok(FireStep::Skipped),
                }
            })
            .await
        {
            Ok(Ok(FireStep::Fired)) => report.fired += 1,
            Ok(Ok(FireStep::Skipped)) => {}
            Ok(Ok(FireStep::Halted)) => {
                report.halted = true;
                break;
            }
            Ok(Err(rej)) => {
                report.tx_errors += 1;
                tracing::warn!(%task_id, code = ?rej.code(), "scheduled task fire rejected");
            }
            Err(status) => {
                report.tx_errors += 1;
                tracing::warn!(%task_id, %status, "scheduled task host tx failed");
            }
        }
    }
    report
}

pub async fn run_due(daemon: &AkortDaemon, now: DateTime<Utc>) -> usize {
    run_due_batch(daemon, now, None).await.fired
}

pub async fn run_due_with_stop(
    daemon: &AkortDaemon,
    now: DateTime<Utc>,
    stop_rx: &watch::Receiver<bool>,
) -> usize {
    run_due_batch(daemon, now, Some(stop_rx)).await.fired
}

/// Fires due tasks at start, on every task change, at the end of a drain and when the next one is due, until `stop_rx` or daemon shutdown.
pub async fn run_scheduled_tasks_loop(
    daemon: Arc<AkortDaemon>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut shutdown = daemon.shutdown_receiver();
    let wake = daemon.wakes().on(&[SCHEDULE]);
    let mut consecutive_failures = 0u32;
    loop {
        if *stop_rx.borrow() || daemon.is_shutting_down() {
            break;
        }
        let sleep_dur = if daemon.is_draining_for_update() {
            consecutive_failures = 0;
            None
        } else {
            match earliest_next_run_ms(&daemon) {
                None => {
                    consecutive_failures = 0;
                    None
                }
                Some(next_ms) => {
                    let now = daemon.now();
                    let now_ms = now.timestamp_millis();
                    if next_ms <= now_ms {
                        if *stop_rx.borrow() || daemon.is_shutting_down() {
                            break;
                        }
                        let report = run_due_batch(&daemon, now, Some(&stop_rx)).await;
                        if *stop_rx.borrow() || daemon.is_shutting_down() {
                            break;
                        }
                        if report.halted {
                            consecutive_failures = 0;
                            continue;
                        }
                        if report.tx_errors > 0 {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            Some(retry_backoff(consecutive_failures))
                        } else {
                            consecutive_failures = 0;
                            continue;
                        }
                    } else {
                        consecutive_failures = 0;
                        Some(Duration::from_millis(
                            (next_ms - now_ms).min(MAX_LOOP_SLEEP_MS) as u64,
                        ))
                    }
                }
            }
        };

        let sleep_fut = async {
            match sleep_dur {
                Some(dur) => tokio::time::sleep(dur).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = shutdown.wait_for(|stopped| *stopped) => break,
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            () = wake.notified() => {}
            _ = sleep_fut => {}
        }
    }
}
