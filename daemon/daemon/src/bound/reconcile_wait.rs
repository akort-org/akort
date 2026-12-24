use std::collections::BTreeSet;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::plan_engine::pipelining::worker::claim;
use crate::plan_engine::pipelining::{ExplicitRequest, RECONCILE_KIND};
use crate::storage::blob_payload;

/// Tells `wait_intent` that some run ended.
pub(crate) static SETTLED: Notify = Notify::const_new();

/// Whether the intent was finished within `limit`; it runs no work, so a dropped caller strands nothing.
pub(crate) async fn wait_intent(
    daemon: &AkortDaemon,
    intent_key: &str,
    limit: Duration,
) -> Result<bool, Status> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let settled = SETTLED.notified();
        tokio::pin!(settled);
        settled.as_mut().enable();
        if is_finished(daemon, intent_key).await? {
            return Ok(true);
        }
        if tokio::time::timeout_at(deadline, settled).await.is_err() {
            return is_finished(daemon, intent_key).await;
        }
    }
}

/// What a finished explicit call has to be told besides the lane's state: that its tip was overtaken.
pub async fn intent_note(daemon: &AkortDaemon, intent_key: &str) -> Result<Option<String>, Status> {
    let key = intent_key.to_owned();
    let query = "SELECT payload FROM outbox WHERE intent_key = ?1 AND kind = ?2";
    let payload = daemon
        .query_ledger(move |sql| {
            Ok(sql
                .query_row(query, params![key, RECONCILE_KIND], |row| {
                    blob_payload(row, 0)
                })
                .optional()?)
        })
        .await?
        .ok_or_else(|| Status::not_found(format!("no reconcile intent {intent_key}")))?;
    Ok(claim::read_note(intent_key, payload.as_deref()))
}

/// The nodes with a reconcile intent that is queued or running.
pub(crate) fn unfinished(sql: &Connection) -> Result<BTreeSet<String>, DaemonError> {
    let mut rows = sql.prepare_cached(
        "SELECT target_id FROM outbox WHERE kind = ?1 AND state IN ('pending', 'claimed')",
    )?;
    let nodes = rows.query_map([RECONCILE_KIND], |row| row.get(0))?;
    Ok(nodes.collect::<Result<_, _>>()?)
}

async fn is_finished(daemon: &AkortDaemon, intent_key: &str) -> Result<bool, Status> {
    let key = intent_key.to_owned();
    let state = daemon
        .query_ledger(move |sql| {
            Ok(sql
                .query_row(
                    "SELECT state FROM outbox WHERE intent_key = ?1 AND kind = ?2",
                    params![key, RECONCILE_KIND],
                    |row| row.get::<_, String>(0),
                )
                .optional()?)
        })
        .await?
        .ok_or_else(|| Status::not_found(format!("no reconcile intent {intent_key}")))?;
    Ok(state == "done")
}

/// The answer of a finished explicit call, kept in its row beside the request.
#[derive(Serialize, Deserialize)]
pub(crate) struct Answered {
    pub(crate) explicit: Option<ExplicitRequest>,
    #[serde(default)]
    pub(crate) note: Option<String>,
}

pub(crate) fn read_note(key: &str, payload: Option<&[u8]>) -> Option<String> {
    let decoded = serde_json::from_slice::<Answered>(payload.unwrap_or_default());
    decoded.map_or_else(
        |error| {
            tracing::warn!(%key, %error, "undecodable reconcile intent; it has no note");
            None
        },
        |answered| answered.note,
    )
}
