use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::mesh::credential_row::ACCOUNT_HOLD;

use crate::bound::accounts::{daemon_pool, daemon_reader, read};
use crate::error::DaemonError;
use crate::routing::accounts::{
    AccountError, AccountPool, MoveFence, MoveOutcome, PendingRow, RecoverError,
    enabled_cliproxy_targets, load, pending_moves, proxy_targets, record_cliproxy_snapshot_in_tx,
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
            let settled = pool.settle_recovered(tx.sql, &row, &reads, now_ms);
            // Also when it stays pending: the pass may have turned the held account off itself.
            tx.wake(ACCOUNT_HOLD);
            Ok(settled.map_err(|error| error.to_string()))
        })
        .await
        .map_err(|status| RecoverError::Fatal(status.to_string()))?
        .map_err(|rejection| RecoverError::Fatal(format!("{:?}", rejection.issue())))?
        .map_err(RecoverError::Move)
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

const MAX_TARGETS_PER_ROUND: usize = 8;

type TargetKey = (String, String);
type RefreshTarget = (String, String, String);

/// Tracks the rotating cursor and first-failure warning state across CLIProxy refresh rounds.
#[derive(Debug, Default)]
pub(crate) struct RefreshCursor {
    last_read: Option<TargetKey>,
    failing: HashSet<TargetKey>,
}

impl RefreshCursor {
    /// Picks at most 8 targets in fixed `(base_url, secret_ref)` order, starting after the last one read and wrapping around.
    pub(crate) fn select_round(&mut self, mut targets: Vec<RefreshTarget>) -> Vec<RefreshTarget> {
        targets.sort_by(|a, b| (&a.1, &a.2).cmp(&(&b.1, &b.2)));
        let live: HashSet<(&str, &str)> = targets
            .iter()
            .map(|(_, url, sec)| (url.as_str(), sec.as_str()))
            .collect();
        self.failing
            .retain(|(url, sec)| live.contains(&(url.as_str(), sec.as_str())));
        if targets.is_empty() {
            return Vec::new();
        }
        let start = match &self.last_read {
            Some((last_url, last_sec)) => targets
                .iter()
                .position(|(_, url, sec)| {
                    (url.as_str(), sec.as_str()) > (last_url.as_str(), last_sec.as_str())
                })
                .unwrap_or(0),
            None => 0,
        };
        let count = targets.len().min(MAX_TARGETS_PER_ROUND);
        targets.rotate_left(start);
        targets.truncate(count);
        if let Some((_, url, sec)) = targets.last() {
            self.last_read = Some((url.clone(), sec.clone()));
        }
        targets
    }

    /// Records a target outcome and returns `true` only on its first failure so warnings do not repeat every round.
    pub(crate) fn record_outcome(
        &mut self,
        base_url: &str,
        secret_ref: &str,
        succeeded: bool,
    ) -> bool {
        let key = (base_url.to_owned(), secret_ref.to_owned());
        if succeeded {
            self.failing.remove(&key);
            false
        } else {
            self.failing.insert(key)
        }
    }
}

/// Reads at most 8 enabled CLIProxy endpoints in rotating fixed order and records each snapshot; returns how many were applied.
pub(crate) async fn refresh_cliproxy_round(
    daemon: &crate::daemon::AkortDaemon,
    reader: Option<Arc<dyn ProxyReader>>,
    cursor: &mut RefreshCursor,
) -> Result<usize, AccountError> {
    let targets = read(daemon, enabled_cliproxy_targets).await?;
    let batch = cursor.select_round(targets);
    if batch.is_empty() {
        return Ok(0);
    }
    let reader = reader.unwrap_or_else(|| daemon_reader(daemon));
    let pool = daemon_pool(daemon, reader, false)?;
    let mut batch_reads = Vec::with_capacity(batch.len());
    let mut applied = 0usize;
    for (account_id, base_url, secret_ref) in batch {
        let now_ms = crate::internal::clock(daemon).now().timestamp_millis();
        match pool
            .read_targets(
                vec![(account_id.clone(), base_url.clone(), secret_ref.clone())],
                now_ms,
            )
            .await
        {
            Ok(reads) if reads.snapshots().next().is_some() => {
                cursor.record_outcome(&base_url, &secret_ref, true);
                applied += reads.snapshots().count();
                batch_reads.push(reads);
            }
            Ok(_) => {
                if cursor.record_outcome(&base_url, &secret_ref, false) {
                    tracing::warn!(
                        code = "cliproxy_refresh_target_failed",
                        account_id = %account_id,
                        base_url = %base_url,
                        "CLIProxy telemetry refresh target failed"
                    );
                } else {
                    tracing::debug!(
                        code = "cliproxy_refresh_target_failed",
                        account_id = %account_id,
                        base_url = %base_url,
                        "CLIProxy telemetry refresh target still failing"
                    );
                }
            }
            Err(error) => {
                if cursor.record_outcome(&base_url, &secret_ref, false) {
                    tracing::warn!(
                        code = "cliproxy_refresh_target_failed",
                        account_id = %account_id,
                        base_url = %base_url,
                        %error,
                        "CLIProxy telemetry refresh target failed"
                    );
                } else {
                    tracing::debug!(
                        code = "cliproxy_refresh_target_failed",
                        account_id = %account_id,
                        base_url = %base_url,
                        %error,
                        "CLIProxy telemetry refresh target still failing"
                    );
                }
            }
        }
    }
    if applied == 0 {
        return Ok(0);
    }
    let state_dir = daemon.state_dir().to_path_buf();
    let failed = |reason: String| AccountError::Daemon(DaemonError::Invalid(reason));
    daemon
        .host(move |tx| {
            for reads in &batch_reads {
                for snapshot in reads.snapshots() {
                    record_cliproxy_snapshot_in_tx(tx, &state_dir, snapshot);
                }
            }
            Ok(())
        })
        .await
        .map_err(|status| failed(status.to_string()))?
        .map_err(|rejection| failed(format!("{:?}", rejection.issue())))?;
    Ok(applied)
}

/// Reads enabled CLIProxy endpoints for one round (at most 8) and records each snapshot; returns how many were applied.
pub async fn refresh_cliproxy_telemetry(
    daemon: &crate::daemon::AkortDaemon,
    reader: Option<Arc<dyn ProxyReader>>,
) -> Result<usize, AccountError> {
    let mut cursor = RefreshCursor::default();
    refresh_cliproxy_round(daemon, reader, &mut cursor).await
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
        let mut cursor = RefreshCursor::default();
        loop {
            ticker.tick().await;
            if let Err(error) = refresh_cliproxy_round(&daemon, reader.clone(), &mut cursor).await {
                tracing::debug!(%error, "CLIProxy telemetry refresh failed");
            }
        }
    })
}

#[cfg(test)]
mod tests;
