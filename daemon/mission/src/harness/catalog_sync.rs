//! Keeps the harness, model and capability rows true to the installed providers, their accounts and their listings.
//! Nothing here writes a row or bumps a revision that is already right.

use std::collections::{BTreeMap, BTreeSet};

use akort_daemon_kernel::provider_catalog::{CatalogEntry, DiscoveredModel};
use akort_proto::v1::{self, HarnessConnection, IssueCode, ReceiptPhase};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use super::{AdapterFamily, capability_row_key, describe, new_harness, project_capabilities};
use crate::clock::ts;
use crate::error::{DaemonError, Rejection, issue, not_found};
use crate::mission::{bump, revision};
use crate::outbox::OUTBOX_KIND_DISCOVER_MODELS;
use crate::providers::types::descriptor::CAPABILITY_KEYS;
use crate::routing::accounts::usable::{sync_account_count, usable_accounts};
use crate::state::{CapabilityRow, DaemonState, Entity};
use crate::storage::{Tx, lookup_receipt};

const LISTING_METHOD: &str = "DiscoverModelsRequest";

/// The usable accounts of a harness, each with its probe epoch: a listing is only true for the set it was made with.
pub type AccountSet = Vec<(String, u64)>;

/// Registers every installed provider that has no harness yet and syncs them all; a seeded catalogue is left alone.
pub fn sync_catalog(tx: &mut Tx) -> Result<(), Rejection> {
    if tx.internal_ref().seeded_atlas {
        return Ok(());
    }
    let providers = tx.state().providers.clone();
    for CatalogEntry { meta, .. } in providers.entries() {
        let key = meta.harness_key;
        if tx.get::<v1::Harness>(key).is_none() {
            let harness = new_harness(tx, key, meta.label, key, HarnessConnection::Available);
            tx.put(harness);
        }
        sync_harness(tx, key)?;
    }
    Ok(())
}

/// Matches the account count, the connection and the capability rows of one harness to its accounts.
pub fn sync_harness(tx: &mut Tx, harness_key: &str) -> Result<(), Rejection> {
    sync_account_count(tx, harness_key);
    let mut harness = tx
        .get::<v1::Harness>(harness_key)
        .cloned()
        .ok_or_else(not_found)?;
    let connection = connection(tx.state(), &harness, harness.account_count);
    if harness.connection != connection {
        harness.connection = connection;
        bump(&mut harness.r#ref);
        tx.put(harness);
    }
    project_capabilities(tx, harness_key);
    Ok(())
}

/// Whether [`sync_harness`] would write anything, without reading any model.
pub fn needs_sync(state: &DaemonState, harness_key: &str) -> bool {
    let Some(harness) = state.get::<v1::Harness>(harness_key) else {
        return false;
    };
    let count = usable_accounts(state, harness_key).count() as u64;
    // One transaction projects every cell, so the first one tells which revision they all carry.
    let first_cell = capability_row_key(harness_key, "", CAPABILITY_KEYS[0]);
    let projected = state
        .get::<CapabilityRow>(&first_cell)
        .and_then(|row| Some(row.capability.as_ref()?.revision));
    !state.internal.seeded_atlas
        && (harness.account_count != count
            || harness.connection != connection(state, harness, count)
            || projected != Some(revision(&harness.r#ref)))
}

fn connection(state: &DaemonState, harness: &v1::Harness, accounts: u64) -> Option<i32> {
    if harness.connection == Some(HarnessConnection::Disabled as i32) {
        return harness.connection;
    }
    let held = state
        .providers
        .by_harness(&harness.harness_key)
        .is_some_and(|entry| entry.held.is_some());
    let connected = accounts > 0 && !held;
    Some(if connected {
        HarnessConnection::Connected as i32
    } else {
        HarnessConnection::Available as i32
    })
}

/// The accounts a listing of this harness may use, or why there can be none, in words for the owner.
pub fn discovery_accounts(state: &DaemonState, harness_key: &str) -> Result<AccountSet, String> {
    if state.internal.seeded_atlas {
        return Err("this environment holds demo data, so its model list is fixed".into());
    }
    let entry = state
        .providers
        .by_harness(harness_key)
        .ok_or("no installed provider can list the models of this harness")?;
    if let Some(reason) = &entry.held {
        return Err(reason.clone());
    }
    let epoch = |key: &str| {
        let meta = state.internal.accounts.get(key);
        meta.map_or(0, |meta| meta.probe_epoch)
    };
    let accounts: AccountSet = usable_accounts(state, harness_key)
        .map(|key| (key.to_owned(), epoch(key)))
        .collect();
    if accounts.is_empty() {
        return Err(format!("{} has no usable account", entry.meta.label));
    }
    Ok(accounts)
}

/// Stores what a provider listed on this host; `complete` also drops this host's rows it no longer names.
pub fn install_listing(
    tx: &mut Tx,
    harness_key: &str,
    models: &[DiscoveredModel],
    complete: bool,
) -> Result<(), Rejection> {
    let env = tx.env;
    store_models(tx, harness_key, env, models, complete)?;
    sync_harness(tx, harness_key)
}

pub(super) fn store_models(
    tx: &mut Tx,
    harness_key: &str,
    host_environment_id: &str,
    models: &[DiscoveredModel],
    complete: bool,
) -> Result<v1::Harness, Rejection> {
    let mut harness = tx
        .get::<v1::Harness>(harness_key)
        .cloned()
        .ok_or_else(not_found)?;
    let before = harness.clone();
    let mut listed: BTreeMap<&str, &str> = BTreeMap::new();
    for DiscoveredModel { model_key, label } in models {
        if model_key.trim().is_empty() {
            tracing::warn!(harness_key, "a listed model without a key was skipped");
            continue;
        }
        listed.entry(model_key).or_insert(label);
    }
    for (model_key, label) in &listed {
        put_model(tx, harness_key, host_environment_id, model_key, label);
    }
    if complete {
        prune_models(tx, harness_key, host_environment_id, &listed);
    }
    harness.model_count = tx
        .rows::<v1::Model>()
        .values()
        .filter(|model| model.harness_key == harness_key)
        .count() as u64;
    if describe(&tx.state().providers, &harness.adapter_key).family
        == AdapterFamily::LocalOpenAiCompatible
        && !listed.is_empty()
    {
        harness.handshake_verified = true;
    }
    if harness != before {
        bump(&mut harness.r#ref);
        tx.put(harness.clone());
    }
    project_capabilities(tx, harness_key);
    Ok(harness)
}

fn put_model(tx: &mut Tx, harness_key: &str, host: &str, model_key: &str, label: &str) {
    let id = format!("{harness_key}/{model_key}");
    let stored = tx.get::<v1::Model>(&id);
    if stored.is_some_and(|row| row.label == label && row.host_environment_id == host) {
        return;
    }
    let next = stored.map_or(0, |row| revision(&row.r#ref)) + 1;
    tx.put(v1::Model {
        r#ref: Some(tx.make_ref("models", &id, next)),
        harness_key: harness_key.to_owned(),
        model_key: model_key.to_owned(),
        label: label.to_owned(),
        host_environment_id: host.to_owned(),
        discovered_at: Some(ts(tx.now)),
    });
}

/// A model some agent is pinned to stays, or its next turn would run on an unknown model.
fn prune_models(tx: &mut Tx, harness_key: &str, host: &str, listed: &BTreeMap<&str, &str>) {
    let pinned: BTreeSet<&str> = tx
        .rows::<v1::Pin>()
        .values()
        .filter_map(|pin| pin.route.as_ref())
        .filter(|route| route.harness_key == harness_key)
        .map(|route| route.model_key.as_str())
        .collect();
    let gone: Vec<(String, String)> = tx
        .rows::<v1::Model>()
        .iter()
        .filter(|(_, model)| model.harness_key == harness_key && model.host_environment_id == host)
        .filter(|(_, model)| !listed.contains_key(model.model_key.as_str()))
        .filter(|(_, model)| !pinned.contains(model.model_key.as_str()))
        .map(|(id, model)| (id.clone(), model.model_key.clone()))
        .collect();
    for (id, model_key) in gone {
        tx.remove::<v1::Model>(&id);
        for capability in CAPABILITY_KEYS {
            tx.remove::<CapabilityRow>(&capability_row_key(harness_key, &model_key, capability));
        }
    }
}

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
    /// `None` when no single receipt can be told to be the asker's.
    requester: Option<ListingRequester>,
}

pub(super) fn enqueue_listing(tx: &mut Tx, harness_key: &str) -> Result<(), Rejection> {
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
    rows.into_iter()
        .map(|(intent_key, harness_key, payload)| {
            let requester = match payload.as_deref() {
                None | Some([]) => legacy_requester(sql, &intent_key, &harness_key)?,
                Some(bytes) => serde_json::from_slice(bytes)
                    .inspect_err(|error| {
                        tracing::warn!(%intent_key, %error, "a model listing request has an unreadable payload");
                    })
                    .ok(),
            };
            Ok(ListingIntent {
                intent_key,
                harness_key,
                requester,
            })
        })
        .collect()
}

/// Requests queued before the payload named the asker carry the request id in their key alone.
fn legacy_requester(
    sql: &Connection,
    intent_key: &str,
    harness_key: &str,
) -> Result<Option<ListingRequester>, DaemonError> {
    let Some(request_id) = intent_key.strip_prefix(&format!("discover:{harness_key}:")) else {
        return Ok(None);
    };
    let mut stmt = sql.prepare(
        "SELECT actor, device_id FROM receipts
         WHERE client_request_id = ?1 AND method = ?2 AND provenance_unknown = 0 LIMIT 2",
    )?;
    let mut askers = stmt
        .query_map(params![request_id, LISTING_METHOD], |row| {
            Ok(ListingRequester {
                actor: row.get(0)?,
                device_id: row.get(1)?,
                client_request_id: request_id.to_owned(),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let only = askers.pop();
    Ok(only.filter(|_| askers.is_empty()))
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

#[cfg(test)]
#[path = "catalog_sync_tests.rs"]
mod tests;
