use std::collections::BTreeSet;
use std::sync::Arc;

use akort_proto::v1::IssueCode;
use rusqlite::OptionalExtension;
use tokio::sync::broadcast::error::RecvError;
use tonic::Status;

use crate::bound::harness::committed_mcp_server;
use crate::daemon::AkortDaemon;
use crate::error::issue;
use crate::harness::{
    close_unreadable_mcp_drain_in_tx, is_readable_mcp_drain, mcp_server_key_changed,
};
use crate::mcp::ExternalMcpPool;
use crate::outbox::{McpServerDrainEvent, OUTBOX_KIND_MCP_SERVER_DRAIN};
use crate::storage::CommitBatch;

/// Drains any live worker for an unreadable `mcp_server_drain` row's `target_id` and then marks the row `done`.
/// Never closes a readable drain row.
pub async fn close_unreadable_mcp_drain(
    daemon: &Arc<AkortDaemon>,
    pool: &ExternalMcpPool,
    intent_key: &str,
) -> Result<bool, Status> {
    let key = intent_key.to_owned();
    let row: Option<(String, Option<Vec<u8>>)> = daemon
        .query_ledger(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT target_id, payload FROM outbox
                     WHERE intent_key = ?1 AND kind = ?2 AND state != 'done'",
                    rusqlite::params![key, OUTBOX_KIND_MCP_SERVER_DRAIN],
                    |row| Ok((row.get(0)?, crate::storage::blob_payload(row, 1)?)),
                )
                .optional()?)
        })
        .await
        .map_err(|err| Status::internal(err.to_string()))?;
    let Some((server_key, payload)) = row else {
        return Ok(false);
    };
    if is_readable_mcp_drain(payload.as_deref()) {
        return Ok(false);
    }
    let through = match committed_mcp_server(daemon, &server_key) {
        // Never drain or fence the live enabled generation; always drain any strictly older coexisting workers.
        Some((true, committed)) => (committed > 0).then(|| committed - 1),
        Some((false, committed)) => Some(
            pool.pooled_generation(&server_key)
                .map_or(committed, |pooled| committed.max(pooled)),
        ),
        None => pool.pooled_generation(&server_key),
    };
    if let Some(through) = through {
        pool.drain_and_terminate(&server_key, through).await;
    }
    let key = intent_key.to_owned();
    daemon
        .host(move |tx| close_unreadable_mcp_drain_in_tx(tx, &key))
        .await
        .map_err(|err| Status::internal(err.to_string()))?
        .map_err(|rej| Status::failed_precondition(format!("{rej:?}")))
}

async fn pending_mcp_drain_intents(daemon: &AkortDaemon) -> Vec<(String, McpServerDrainEvent)> {
    let rows = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT intent_key, payload FROM outbox
                 WHERE kind = ?1 AND state = 'pending' ORDER BY created_cursor, intent_key",
            )?;
            let rows = stmt
                .query_map(rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        crate::storage::blob_payload(row, 1)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await;
    let rows = rows.unwrap_or_else(|err| {
        tracing::warn!("mcp server drain intents could not be read: {err}");
        Vec::new()
    });
    rows.into_iter()
        .filter_map(|(intent_key, payload)| {
            match payload.map(|bytes| serde_json::from_slice::<McpServerDrainEvent>(&bytes)) {
                Some(Ok(event)) => Some((intent_key, event)),
                decoded => {
                    tracing::warn!(
                        "mcp drain intent {intent_key} has an unreadable payload: {:?}",
                        decoded.map(|err| err.err())
                    );
                    None
                }
            }
        })
        .collect()
}

/// Drains each pending intent's own generation, then settles exactly that intent; a crash in between leaves it pending.
async fn drain_pending_mcp_intents(
    daemon: &Arc<AkortDaemon>,
    pool: &ExternalMcpPool,
    settled: &tokio::sync::watch::Sender<u64>,
) {
    for (intent_key, event) in pending_mcp_drain_intents(daemon).await {
        pool.drain_and_terminate(&event.server_key, event.revision)
            .await;
        let key = intent_key.clone();
        let done = daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "UPDATE outbox SET state = 'done'
                         WHERE kind = ?1 AND intent_key = ?2 AND state = 'pending'",
                        rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN, key],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await;
        match done {
            Ok(Ok(_)) => settled.send_modify(|count| *count += 1),
            _ => tracing::warn!(
                "mcp drain intent {intent_key} could not be settled; it stays pending"
            ),
        }
    }
}

/// Replays pending intents, then drains pooled servers whose committed row is gone or not enabled.
pub(crate) async fn resync_mcp_drain(
    daemon: &Arc<AkortDaemon>,
    pool: &ExternalMcpPool,
    settled: &tokio::sync::watch::Sender<u64>,
) {
    drain_pending_mcp_intents(daemon, pool, settled).await;
    let pooled: BTreeSet<String> = pool
        .registered_pool_keys()
        .into_iter()
        .chain(pool.active_pool_keys())
        .map(|key| key.server_key)
        .collect();
    for server_key in pooled {
        let Some(pooled_generation) = pool.pooled_generation(&server_key) else {
            continue;
        };
        let through = match committed_mcp_server(daemon, &server_key) {
            Some((true, _)) => continue,
            Some((false, committed)) => committed.max(pooled_generation),
            None => pooled_generation,
        };
        pool.drain_and_terminate(&server_key, through).await;
    }
}

/// The running drain consumer; `stop` signals it and joins, and it also exits on daemon shutdown.
pub struct McpDrainConsumer {
    stop_tx: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
    settled: tokio::sync::watch::Receiver<u64>,
}

impl McpDrainConsumer {
    /// Counts drain intents this consumer has settled.
    pub fn settled_intents(&self) -> tokio::sync::watch::Receiver<u64> {
        self.settled.clone()
    }

    pub async fn stop(self) {
        let _ = self.stop_tx.send(());
        if let Err(err) = self.task.await
            && err.is_panic()
        {
            tracing::error!("mcp drain consumer panicked: {err}");
        }
    }
}

/// Drains each committed `SetMcpServer` disable/remove intent by its generation; lag only costs a resync.
pub fn spawn_mcp_drain_consumer(
    daemon: Arc<AkortDaemon>,
    pool: Arc<ExternalMcpPool>,
) -> McpDrainConsumer {
    let mut events = crate::internal::store(&daemon).events.subscribe();
    let mut shutdown = crate::internal::shutdown_tx(&daemon).subscribe();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (settled_tx, settled) = tokio::sync::watch::channel(0u64);
    let task = tokio::spawn(async move {
        resync_mcp_drain(&daemon, &pool, &settled_tx).await;
        loop {
            let received = tokio::select! {
                _ = &mut stop_rx => return,
                _ = async { let _ = shutdown.wait_for(|stopped| *stopped).await; } => return,
                received = events.recv() => received,
            };
            let batch: Arc<CommitBatch> = match received {
                Ok(batch) => batch,
                Err(RecvError::Lagged(_)) => {
                    resync_mcp_drain(&daemon, &pool, &settled_tx).await;
                    if let Err(err) = pool.reconcile_from_store(&daemon).await {
                        tracing::warn!("external MCP reconcile after lag failed: {err}");
                    }
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            let touches_mcp_servers = batch
                .events
                .iter()
                .filter_map(|(_, event, _)| event.change.as_ref())
                .any(|change| mcp_server_key_changed(change).is_some());
            if touches_mcp_servers {
                drain_pending_mcp_intents(&daemon, &pool, &settled_tx).await;
            }
            let affects_scopes = batch
                .events
                .iter()
                .filter_map(|(_, event, _)| event.change.as_ref())
                .any(|change| pool.change_affects_external_scopes(change));
            if affects_scopes && let Err(err) = pool.reconcile_from_store(&daemon).await {
                tracing::warn!("external MCP reconcile after commit failed: {err}");
            }
        }
    });
    McpDrainConsumer {
        stop_tx,
        task,
        settled,
    }
}

#[cfg(test)]
mod tests;
