//! Keeps the harness, model and capability rows true to the installed providers, their accounts and their listings.
//! Nothing here writes a row or bumps a revision that is already right.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use akort_daemon_kernel::provider_catalog::{AccountModels, CatalogEntry, DiscoveredModel};
use akort_proto::v1::{self, HarnessConnection};
use akort_provider_types::descriptor::CAPABILITY_KEYS;

use super::{AdapterFamily, capability_row_key, describe, new_harness, project_capabilities};
use crate::error::{Rejection, not_found};
use crate::mission::{bump, revision};
use crate::routing::accounts::usable::{is_usable, usable_accounts};
use crate::state::{CapabilityRow, DaemonState};
use crate::storage::Tx;

mod models;
mod requests;

pub use models::is_offered;
use models::{ModelEdit, Offered, account_model_edits, model_edits, remember_accounts};
pub(super) use requests::enqueue_listing;
pub use requests::{ListingIntent, UNREADABLE_LISTING, pending_listings, settle_listing};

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

/// Matches the models, the account count, the connection and the capability rows of one harness to its accounts.
pub fn sync_harness(tx: &mut Tx, harness_key: &str) -> Result<(), Rejection> {
    let edits = account_model_edits(tx.state(), tx.env, harness_key);
    reconcile(tx, harness_key, edits, follow_accounts).map(drop)
}

/// Whether [`sync_harness`] would write anything on the host `env`.
pub fn needs_sync(state: &DaemonState, env: &str, harness_key: &str) -> bool {
    let Some(harness) = state.get::<v1::Harness>(harness_key) else {
        return false;
    };
    let mut synced = harness.clone();
    follow_accounts(state, &mut synced);
    // One transaction projects every cell, so the first one tells which revision they all carry.
    let first_cell = capability_row_key(harness_key, "", CAPABILITY_KEYS[0]);
    let projected = state
        .get::<CapabilityRow>(&first_cell)
        .and_then(|row| Some(row.capability.as_ref()?.revision));
    !state.internal.seeded_atlas
        && (synced != *harness
            || projected != Some(revision(&harness.r#ref))
            || !account_model_edits(state, env, harness_key).is_empty())
}

/// Changes whenever an account becomes usable or not, or its probe epoch moves.
pub fn accounts_fingerprint(state: &DaemonState) -> u64 {
    let mut hasher = DefaultHasher::new();
    for (key, account) in state.rows::<v1::Account>() {
        let epoch = state
            .internal
            .accounts
            .get(key)
            .map(|meta| meta.probe_epoch);
        (key, &account.harness_key, is_usable(account), epoch).hash(&mut hasher);
    }
    hasher.finish()
}

fn follow_accounts(state: &DaemonState, harness: &mut v1::Harness) {
    harness.account_count = usable_accounts(state, &harness.harness_key).count() as u64;
    harness.connection = connection(state, harness, harness.account_count);
}

/// Applies the model edits and what `change` makes of the harness, then projects its capabilities once.
fn reconcile(
    tx: &mut Tx,
    harness_key: &str,
    edits: Vec<ModelEdit>,
    change: impl FnOnce(&DaemonState, &mut v1::Harness),
) -> Result<v1::Harness, Rejection> {
    let before = tx
        .get::<v1::Harness>(harness_key)
        .cloned()
        .ok_or_else(not_found)?;
    for edit in edits {
        edit.apply(tx, harness_key);
    }
    let mut harness = before.clone();
    harness.model_count = tx
        .rows::<v1::Model>()
        .values()
        .filter(|model| model.harness_key == harness_key)
        .count() as u64;
    change(tx.state(), &mut harness);
    if harness != before {
        bump(&mut harness.r#ref);
        tx.put(harness.clone());
    }
    project_capabilities(tx, harness_key);
    Ok(harness)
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

/// What a provider listed on this host.
pub struct Listing<'a> {
    pub models: &'a [DiscoveredModel],
    /// What each account serves; `None` when every account serves all of `models`.
    pub accounts: Option<&'a BTreeMap<String, AccountModels>>,
    /// Without `accounts`, whether a model it does not name is gone; with them, each account's answer says so.
    pub complete: bool,
}

/// Stores a listing, for each account that answered and as the harness's models, and syncs the harness.
pub fn install_listing(
    tx: &mut Tx,
    harness_key: &str,
    listing: &Listing<'_>,
) -> Result<(), Rejection> {
    let named = named_models(harness_key, listing.models);
    remember_accounts(tx, harness_key, listing.accounts, &named);
    let edits = match listing.accounts {
        Some(_) => account_model_edits(tx.state(), tx.env, harness_key),
        None => model_edits(tx.state(), tx.env, harness_key, &named, listing.complete),
    };
    reconcile(tx, harness_key, edits, |state, harness| {
        verify_local(state, harness, !named.is_empty());
        follow_accounts(state, harness);
    })
    .map(drop)
}

/// Adds or relabels models of `host` without pruning any or looking at the accounts.
pub(super) fn add_models(
    tx: &mut Tx,
    harness_key: &str,
    host: &str,
    models: &[DiscoveredModel],
) -> Result<v1::Harness, Rejection> {
    let named = named_models(harness_key, models);
    let edits = model_edits(tx.state(), host, harness_key, &named, false);
    reconcile(tx, harness_key, edits, |state, harness| {
        verify_local(state, harness, !named.is_empty());
    })
}

/// A local endpoint is proven by the first models it lists.
fn verify_local(state: &DaemonState, harness: &mut v1::Harness, listed: bool) {
    let family = describe(&state.providers, &harness.adapter_key).family;
    harness.handshake_verified |= listed && family == AdapterFamily::LocalOpenAiCompatible;
}

/// What was listed of each model key, the first of a repeated key.
fn named_models<'a>(
    harness_key: &str,
    models: &'a [DiscoveredModel],
) -> BTreeMap<&'a str, Offered<'a>> {
    let mut named = BTreeMap::new();
    for DiscoveredModel {
        model_key,
        label,
        efforts,
    } in models
    {
        if model_key.trim().is_empty() {
            tracing::warn!(harness_key, "a listed model without a key was skipped");
            continue;
        }
        named
            .entry(model_key.as_str())
            .or_insert(Offered { label, efforts });
    }
    named
}

#[cfg(test)]
mod tests;
