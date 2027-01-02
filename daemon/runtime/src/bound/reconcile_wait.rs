use std::collections::BTreeSet;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::plan_engine::pipelining::{ExplicitRequest, RECONCILE_DONE, RECONCILE_KIND};
use crate::storage::blob_payload;

/// Whether the intent was finished within `limit`; it runs no work, so a dropped caller strands nothing.
#[doc(hidden)]
pub async fn wait_intent(
    daemon: &AkortDaemon,
    intent_key: &str,
    limit: Duration,
) -> Result<bool, Status> {
    let deadline = tokio::time::Instant::now() + limit;
    let done = daemon.wakes().on(&[RECONCILE_DONE]);
    let mut expired = false;
    loop {
        if is_finished(daemon, intent_key).await? {
            return Ok(true);
        }
        if expired {
            return Ok(false);
        }
        // A wake counts before the time does, so the time is looked at again: one read follows the deadline, not one per wake.
        let woken = tokio::time::timeout_at(deadline, done.notified()).await;
        expired = woken.is_err() || tokio::time::Instant::now() >= deadline;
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
    Ok(read_note(intent_key, payload.as_deref()))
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
#[doc(hidden)]
pub struct Answered {
    #[doc(hidden)]
    pub explicit: Option<ExplicitRequest>,
    #[serde(default)]
    #[doc(hidden)]
    pub note: Option<String>,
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
