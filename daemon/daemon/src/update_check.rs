use std::sync::Arc;
use std::time::Duration;

use akort_proto::v1;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::DaemonError;
use crate::updater::control::{AutoCheckMark, should_run_auto_check, wait_for_shutdown};

/// Submits one owner `CheckForUpdate` when [`should_run_auto_check`] says it is due; `None` when skipped.
pub async fn run_auto_check_once(
    daemon: &AkortDaemon,
    interval_secs: u64,
) -> Result<Option<v1::Receipt>, DaemonError> {
    let state_dir = daemon.state_dir().to_path_buf();
    let now_ms = daemon.now().timestamp_millis();
    let due = crate::internal::store(daemon)
        .read_sql(move |sql| should_run_auto_check(&state_dir, sql, interval_secs, now_ms))
        .await?;
    if !due {
        return Ok(None);
    }
    let owner = Actor::owner();
    let request_id = akort_proto::new_request_id();
    let _mark = AutoCheckMark::new(daemon.state_dir(), &request_id);
    let request = v1::CheckForUpdateRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: request_id.clone(),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().to_owned(),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: owner.device.clone(),
        }),
        manifest_url: None,
    };
    daemon
        .submit(&owner, request)
        .await
        .map(Some)
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))
}

/// Runs [`run_auto_check_once`] every `interval_secs` until the daemon shuts down; a zero interval spawns nothing.
pub fn spawn_auto_check(
    daemon: Arc<AkortDaemon>,
    interval_secs: u64,
) -> Option<tokio::task::JoinHandle<()>> {
    if interval_secs == 0 {
        return None;
    }
    let mut shutdown_rx = crate::internal::shutdown_tx(&daemon).subscribe();
    Some(tokio::spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_secs(interval_secs));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticks.tick() => {}
                _ = wait_for_shutdown(&mut shutdown_rx) => return,
            }
            if *shutdown_rx.borrow() {
                return;
            }
            let _ = run_auto_check_once(&daemon, interval_secs).await;
        }
    }))
}
