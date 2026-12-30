//! `DiscoverModels` requests: queued by the command, answered by the listing that ran for them.

use akort_proto::v1::{self, IssueCode, ReceiptPhase};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::error::{DaemonError, Rejection, issue};
use crate::mission::revision;
use crate::outbox::OUTBOX_KIND_DISCOVER_MODELS;
use crate::state::Entity;
use crate::storage::{Tx, lookup_receipt};

/// Whose `DiscoverModels` receipt a listing settles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListingRequester {
    actor: String,
    device_id: String,
    client_request_id: String,
}

/// One committed `DiscoverModels` that has not been answered yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListingIntent {
    pub intent_key: String,
    pub harness_key: String,
    /// `None` when the payload does not name the asker, so no receipt can be settled.
    requester: Option<ListingRequester>,
}

pub(in crate::harness) fn enqueue_listing(tx: &mut Tx, harness_key: &str) -> Result<(), Rejection> {
    let requester = ListingRequester {
        actor: tx.actor.to_owned(),
        device_id: tx.device.to_owned(),
        client_request_id: tx.request_id.unwrap_or_default().to_owned(),
    };
    let payload = serde_json::to_vec(&requester).map_err(|_| issue(IssueCode::Unsupported))?;
    let ListingRequester {
        actor,
        device_id,
        client_request_id,
    } = requester;
    tx.enqueue(
        format!("discover:{harness_key}:{actor}:{device_id}:{client_request_id}"),
        OUTBOX_KIND_DISCOVER_MODELS,
        (v1::Harness::KIND, harness_key),
        payload,
    );
    Ok(())
}

/// Every unanswered request, oldest first, those an earlier start left behind included.
pub fn pending_listings(sql: &Connection) -> Result<Vec<ListingIntent>, DaemonError> {
    let mut stmt = sql.prepare(
        "SELECT intent_key, target_id, payload FROM outbox
         WHERE kind = ?1 AND state = 'pending' ORDER BY created_cursor, intent_key",
    )?;
    let rows = stmt
        .query_map(params![OUTBOX_KIND_DISCOVER_MODELS], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                crate::storage::blob_payload(row, 2)?,
            ))
        })?
        .collect::<Result<Vec<(String, String, Option<Vec<u8>>)>, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(intent_key, harness_key, payload)| {
            let requester = serde_json::from_slice(payload.as_deref().unwrap_or_default())
                .inspect_err(|error| {
                    tracing::warn!(%intent_key, %error, "a model listing request has an unreadable payload");
                })
                .ok();
            ListingIntent {
                intent_key,
                harness_key,
                requester,
            }
        })
        .collect())
}

/// Closes one request and its receipt: `Completed` with the harness, or `Failed` with the reason.
pub fn settle_listing(
    tx: &mut Tx,
    intent: &ListingIntent,
    outcome: Result<(), &str>,
) -> Result<(), Rejection> {
    let refused = |error: DaemonError| {
        tracing::warn!(intent_key = %intent.intent_key, %error, "a model listing request could not be settled");
        issue(IssueCode::Unsupported)
    };
    let closed = tx
        .sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND kind = ?2 AND state = 'pending'",
            params![intent.intent_key, OUTBOX_KIND_DISCOVER_MODELS],
        )
        .map_err(|error| refused(error.into()))?;
    if closed == 0 {
        return Ok(());
    }
    let receipt = match &intent.requester {
        Some(asker) => lookup_receipt(
            tx.sql,
            &asker.actor,
            &asker.device_id,
            tx.env,
            &asker.client_request_id,
        )
        .map_err(refused)?,
        None => None,
    };
    let (Some(asker), Some(mut receipt)) = (&intent.requester, receipt) else {
        tracing::warn!(intent_key = %intent.intent_key, "a model listing request has no receipt to settle");
        return Ok(());
    };
    match outcome {
        Ok(()) => {
            let harness = tx.get::<v1::Harness>(&intent.harness_key);
            receipt.phase = Some(ReceiptPhase::Completed as i32);
            receipt.result = harness.and_then(|harness| harness.r#ref.clone());
            receipt.revision = revision(&receipt.result);
        }
        Err(reason) => {
            receipt.phase = Some(ReceiptPhase::Failed as i32);
            receipt.issue = Some(v1::Issue {
                code: Some(IssueCode::ProviderFailure as i32),
                provider: Some(v1::ProviderError {
                    reason_code: reason.to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
    }
    tx.settle_receipt(&asker.actor, &asker.device_id, receipt);
    Ok(())
}
