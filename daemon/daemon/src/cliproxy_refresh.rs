use std::sync::Arc;
use std::time::Duration;

use crate::bound::accounts::{daemon_pool, daemon_reader, read};
use crate::error::DaemonError;
use crate::harness::pool::QuotaWindowSample;
use crate::routing::accounts::{
    AccountError, AccountPool, MoveFence, MoveOutcome, PendingRow, RecoverError,
    enabled_cliproxy_targets, load, pending_moves, proxy_targets, record_cliproxy_snapshot_in_tx,
    record_quota_windows_in_tx,
};
use crate::routing::cliproxy::{AuthFileSnapshot, ProxyReader};

/// Boot, before Mode 2, outbox workers and live refreshes: probes CLIProxy upstream, then settles each pending move.
/// Returns how many now have exactly one validated owner; a move that failed stays pending and is only logged.
pub async fn recover_moves_async(daemon: &crate::daemon::AkortDaemon) -> Result<usize, String> {
    let settled = recover_moves_with_reader(daemon, daemon_reader(daemon)).await?;
    let failed: Vec<_> = settled
        .iter()
        .filter_map(|(attempt_id, outcome)| Some((attempt_id, outcome.as_ref().err()?)))
        .collect();
    if !failed.is_empty() {
        tracing::warn!(
            ?failed,
            "account source moves left pending after boot recovery"
        );
    }
    Ok(settled
        .iter()
        .filter(|(_, outcome)| {
            matches!(outcome, Ok(MoveOutcome::Switched | MoveOutcome::RolledBack))
        })
        .count())
}

/// `recover_moves_async` with an explicit CLIProxy reader: reads run outside the write transaction, each settlement inside `daemon.host`.
/// Only a daemon-wide store or pool failure is an outer `Err`; one move's failure is its entry's `Err`, and recovery moves on.
pub async fn recover_moves_with_reader(
    daemon: &crate::daemon::AkortDaemon,
    reader: Arc<dyn ProxyReader>,
) -> Result<Vec<(String, Result<MoveOutcome, String>)>, String> {
    let pending = read(daemon, pending_moves)
        .await
        .map_err(|error| error.to_string())?;
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let pool = Arc::new(
        daemon_pool(daemon, reader, true)
            .map_err(|error| format!("account pool unavailable: {error}"))?,
    );
    let mut settled = Vec::new();
    for row in pending {
        let attempt_id = row.attempt_id.clone();
        match recover_one(daemon, &pool, row).await {
            Ok(Some(outcome)) => settled.push((attempt_id, Ok(outcome))),
            Ok(None) => {}
            Err(RecoverError::Fatal(error)) => return Err(error),
            Err(RecoverError::Move(error)) => {
                tracing::warn!(%attempt_id, %error, "account source move recovery failed; it stays pending");
                settled.push((attempt_id, Err(error)));
            }
        }
    }
    Ok(settled)
}

async fn recover_one(
    daemon: &crate::daemon::AkortDaemon,
    pool: &Arc<AccountPool>,
    row: PendingRow,
) -> Result<Option<MoveOutcome>, RecoverError> {
    let per_move = |error: AccountError| RecoverError::Move(error.to_string());
    let from = row.from.clone();
    let moved = read(daemon, move |sql| load(sql, &from))
        .await
        .map_err(per_move)?;
    let _fence = match daemon.mesh().credentials() {
        Some(store) => Some(
            MoveFence::acquire(store.locks(), &moved.provider, &moved.provider_account_id).await,
        ),
        None => None,
    };
    let targets = read(daemon, move |sql| {
        proxy_targets(sql, &moved.provider, &moved.provider_account_id)
    })
    .await
    .map_err(per_move)?;
    let reads = pool
        .read_targets(
            targets,
            crate::internal::clock(daemon).now().timestamp_millis(),
        )
        .await
        .map_err(per_move)?;
    let pool = pool.clone();
    daemon
        .host(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            Ok(pool
                .settle_recovered(tx.sql, &row, &reads, now_ms)
                .map_err(|error| error.to_string()))
        })
        .await
        .map_err(|status| RecoverError::Fatal(status.to_string()))?
        .map_err(|rejection| RecoverError::Fatal(format!("{:?}", rejection.issue())))?
        .map_err(RecoverError::Move)
}

/// Records quota telemetry on the writer, so a later `daemon.host` call observes it committed.
pub async fn record_quota_windows(
    daemon: &crate::daemon::AkortDaemon,
    account_key: &str,
    windows: Vec<QuotaWindowSample>,
) {
    if windows.is_empty() {
        return;
    }
    let key = account_key.to_owned();
    if let Err(status) = daemon
        .host(move |tx| {
            record_quota_windows_in_tx(tx, &key, &windows);
            Ok(())
        })
        .await
    {
        tracing::debug!(%status, "quota window telemetry was not recorded");
    }
}

/// [`record_cliproxy_snapshot_in_tx`] for a snapshot fetched outside the writer.
pub async fn record_cliproxy_snapshot(
    daemon: &crate::daemon::AkortDaemon,
    snapshot: AuthFileSnapshot,
) {
    let state_dir = daemon.state_dir().to_path_buf();
    if let Err(status) = daemon
        .host(move |tx| {
            record_cliproxy_snapshot_in_tx(tx, &state_dir, &snapshot);
            Ok(())
        })
        .await
    {
        tracing::debug!(%status, "CLIProxy snapshot was not recorded");
    }
}

/// Reads every enabled CLIProxy endpoint once and records each snapshot; returns how many were applied.
pub async fn refresh_cliproxy_telemetry(
    daemon: &crate::daemon::AkortDaemon,
    reader: Option<Arc<dyn ProxyReader>>,
) -> Result<usize, AccountError> {
    let targets = read(daemon, enabled_cliproxy_targets).await?;
    if targets.is_empty() {
        return Ok(0);
    }
    let reader = reader.unwrap_or_else(|| daemon_reader(daemon));
    let pool = daemon_pool(daemon, reader, false)?;
    let reads = pool
        .read_targets(
            targets,
            crate::internal::clock(daemon).now().timestamp_millis(),
        )
        .await?;
    let snapshots: Vec<_> = reads.into_values().filter_map(Result::ok).collect();
    let applied = snapshots.len();
    let state_dir = daemon.state_dir().to_path_buf();
    let failed = |reason: String| AccountError::Daemon(DaemonError::Invalid(reason));
    daemon
        .host(move |tx| {
            for snapshot in &snapshots {
                record_cliproxy_snapshot_in_tx(tx, &state_dir, snapshot);
            }
            Ok(())
        })
        .await
        .map_err(|status| failed(status.to_string()))?
        .map_err(|rejection| failed(format!("{:?}", rejection.issue())))?;
    Ok(applied)
}

/// Periodically refreshes enabled CLIProxy origins into the cooldown cache and `QuotaWindow` rows.
pub fn spawn_cliproxy_refresh_loop(
    daemon: Arc<crate::daemon::AkortDaemon>,
    reader: Option<Arc<dyn ProxyReader>>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(error) = refresh_cliproxy_telemetry(&daemon, reader.clone()).await {
                tracing::debug!(%error, "CLIProxy telemetry refresh failed");
            }
        }
    })
}
