//! `DiscoverModels` requests: queued by the command, answered by the listing that ran for them.

use akort_proto::v1::{self, IssueCode, ReceiptPhase};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::error::{DaemonError, Rejection, issue};
use crate::mission::revision;
use crate::outbox::OUTBOX_KIND_DISCOVER_MODELS;
use crate::state::Entity;
use crate::storage::{Tx, lookup_receipt};

const LISTING_METHOD: &str = "DiscoverModelsRequest";

/// The answer to a request whose stored row cannot be decoded.
pub const UNREADABLE_LISTING: &str = "the stored request is unreadable";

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
    rowid: i64,
    pub intent_key: String,
    /// `None` when the row does not hold a readable one.
    harness_key: Option<String>,
    /// `None` when the payload does not name the asker.
    requester: Option<ListingRequester>,
}

impl ListingIntent {
    /// The harness to list, or `None` for a corrupt row, which can only be refused.
    pub fn harness(&self) -> Option<&str> {
        self.harness_key
            .as_deref()
            .filter(|_| self.requester.is_some())
    }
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

/// Every unanswered request, oldest first, those an earlier start left behind included; a corrupt row never hides another.
pub fn pending_listings(sql: &Connection) -> Result<Vec<ListingIntent>, DaemonError> {
    let mut stmt = sql.prepare(
        "SELECT rowid, intent_key, target_id, payload FROM outbox
         WHERE kind = ?1 AND state = 'pending' ORDER BY created_cursor, intent_key",
    )?;
    let rows = stmt.query_map(params![OUTBOX_KIND_DISCOVER_MODELS], |row| {
        let rowid: i64 = row.get(0)?;
        let intent_key = row
            .get(1)
            .unwrap_or_else(|_| format!("unreadable key of outbox row {rowid}"));
        let harness_key: Option<String> = row.get(2).ok();
        if harness_key.is_none() {
            tracing::warn!(%intent_key, "a model listing request has an unreadable harness key");
        }
        let payload = crate::storage::blob_payload(row, 3)?.unwrap_or_default();
        let requester = serde_json::from_slice(&payload)
            .inspect_err(|error| {
                let (category, line, column) = (error.classify(), error.line(), error.column());
                tracing::warn!(%intent_key, ?category, line, column, "a model listing request has an unreadable payload");
            })
            .ok();
        Ok(ListingIntent {
            rowid,
            intent_key,
            harness_key,
            requester,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The asker of the request's own receipt: the `DiscoverModels` receipt committed with the row, whatever its payload says.
/// The payload only chooses among several; none when it does not settle the choice.
fn own_asker(tx: &Tx, intent: &ListingIntent) -> Result<Option<ListingRequester>, DaemonError> {
    let mut stmt = tx.sql.prepare(
        "SELECT actor, device_id, client_request_id FROM receipts
         WHERE environment_id = ?1 AND method = ?2
           AND committed_cursor = (SELECT created_cursor FROM outbox WHERE rowid = ?3)",
    )?;
    let mut askers = stmt
        .query_map(params![tx.env, LISTING_METHOD, intent.rowid], |row| {
            Ok(ListingRequester {
                actor: row.get(0)?,
                device_id: row.get(1)?,
                client_request_id: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if askers.len() > 1 {
        askers.retain(|asker| intent.requester.as_ref() == Some(asker));
    }
    Ok(askers.pop())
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
            "UPDATE outbox SET state = 'done' WHERE rowid = ?1 AND kind = ?2 AND state = 'pending'",
            params![intent.rowid, OUTBOX_KIND_DISCOVER_MODELS],
        )
        .map_err(|error| refused(error.into()))?;
    if closed == 0 {
        return Ok(());
    }
    let asker = own_asker(tx, intent).map_err(refused)?;
    let receipt = match &asker {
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
    let (Some(asker), Some(mut receipt)) = (asker, receipt) else {
        tracing::error!(intent_key = %intent.intent_key, "a model listing request was closed without a receipt to settle");
        return Ok(());
    };
    let outcome = if intent.requester.as_ref() == Some(&asker) {
        outcome
    } else {
        tracing::error!(intent_key = %intent.intent_key, "a model listing request does not name its own receipt; that receipt fails");
        Err(UNREADABLE_LISTING)
    };
    match outcome {
        Ok(()) => {
            let harness = intent.harness().and_then(|key| tx.get::<v1::Harness>(key));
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
    tx.settle_receipt(asker.actor, asker.device_id, receipt);
    Ok(())
}
