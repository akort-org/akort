//! The model rows of one harness on one host, and what each account said it serves.

use std::collections::{BTreeMap, BTreeSet};

use akort_daemon_kernel::provider_catalog::{AccountModels, DiscoveredModel};
use akort_proto::v1;
use akort_provider_types::descriptor::CAPABILITY_KEYS;

use crate::clock::ts;
use crate::harness::capability_row_key;
use crate::mission::{bump, revision};
use crate::routing::accounts::usable::usable_accounts;
use crate::state::{CapabilityRow, DaemonState, ServedModels};
use crate::storage::Tx;

/// Keeps each account's own answer beside it, so one that fails later still counts with what it said before.
pub(super) fn remember_accounts(
    tx: &mut Tx,
    harness_key: &str,
    answers: Option<&BTreeMap<String, AccountModels>>,
    named: &BTreeMap<&str, &str>,
) {
    let mut changed: Vec<(String, Option<ServedModels>)> = Vec::new();
    for key in usable_accounts(tx.state(), harness_key) {
        let Some(meta) = tx.internal_ref().accounts.get(key) else {
            tracing::warn!(
                account_key = key,
                "an account without routing state; its models are not kept"
            );
            continue;
        };
        let (keys, mut models, partial) = match answers.map(|answers| answers.get(key)) {
            Some(None | Some(AccountModels::Failed)) => continue,
            None | Some(Some(AccountModels::Unknown)) => {
                if meta.served_models.is_some() {
                    changed.push((key.to_owned(), None));
                }
                continue;
            }
            Some(Some(AccountModels::Exactly(keys))) => (keys, BTreeMap::new(), false),
            Some(Some(AccountModels::AtLeast(keys))) => {
                (keys, meta.known_models().cloned().unwrap_or_default(), true)
            }
        };
        let label = |key: &String| named.get(key.as_str()).map(|label| (*label).to_owned());
        models.extend(
            keys.iter()
                .filter_map(|key| Some((key.clone(), label(key)?))),
        );
        let endpoint = meta.endpoint.clone();
        let served = Some(ServedModels {
            endpoint,
            models,
            partial,
        });
        if meta.served_models != served {
            changed.push((key.to_owned(), served));
        }
    }
    for (key, served) in changed {
        if let Some(meta) = tx.internal().accounts.get_mut(&key) {
            meta.served_models = served;
        }
    }
}

/// Whether the model may be picked unasked; one kept only because something still names it may not.
pub fn is_offered(model: &v1::Model) -> bool {
    model.discovered_at.is_some()
}

pub(super) enum ModelEdit {
    Put {
        id: String,
        model: DiscoveredModel,
        host: String,
    },
    /// Stays resolvable for what names it, but is no longer offered.
    Retire(String),
    Remove(String),
}

impl ModelEdit {
    pub(super) fn apply(self, tx: &mut Tx, harness_key: &str) {
        match self {
            Self::Put { id, model, host } => {
                let stored = tx.get::<v1::Model>(&id);
                let next = stored.map_or(0, |row| revision(&row.r#ref)) + 1;
                tx.put(v1::Model {
                    r#ref: Some(tx.make_ref("models", &id, next)),
                    harness_key: harness_key.to_owned(),
                    model_key: model.model_key,
                    label: model.label,
                    host_environment_id: host,
                    discovered_at: Some(ts(tx.now)),
                    effort_keys: Vec::new(),
                });
            }
            Self::Retire(id) => {
                if let Some(mut row) = tx.get::<v1::Model>(&id).cloned() {
                    row.discovered_at = None;
                    bump(&mut row.r#ref);
                    tx.put(row);
                }
            }
            Self::Remove(id) => {
                let Some(gone) = tx.remove::<v1::Model>(&id) else {
                    return;
                };
                let same_model = |row: &v1::Model| {
                    row.harness_key == harness_key && row.model_key == gone.model_key
                };
                // Another host's row of the same model shares the capability cells.
                if tx.rows::<v1::Model>().values().any(same_model) {
                    return;
                }
                for capability in CAPABILITY_KEYS {
                    let cell = capability_row_key(harness_key, &gone.model_key, capability);
                    tx.remove::<CapabilityRow>(&cell);
                }
            }
        }
    }
}

/// The edits that make this host's rows the union of what its usable accounts serve; none for a provider whose
/// accounts never answered one by one.
pub(super) fn account_model_edits(
    state: &DaemonState,
    env: &str,
    harness_key: &str,
) -> Vec<ModelEdit> {
    let asked_apart = state.internal.accounts.iter().any(|(key, meta)| {
        let of_harness = |row: &v1::Account| row.harness_key == harness_key;
        meta.served_models.is_some() && state.get::<v1::Account>(key).is_some_and(of_harness)
    });
    if !asked_apart {
        return Vec::new();
    }
    let mut offered: BTreeMap<&str, &str> = BTreeMap::new();
    for key in usable_accounts(state, harness_key) {
        let meta = state.internal.accounts.get(key);
        for (model, label) in meta
            .and_then(|meta| meta.known_models())
            .into_iter()
            .flatten()
        {
            offered.entry(model).or_insert(label);
        }
    }
    model_edits(state, env, harness_key, &offered, true)
}

pub(super) fn model_edits(
    state: &DaemonState,
    host: &str,
    harness_key: &str,
    offered: &BTreeMap<&str, &str>,
    prune: bool,
) -> Vec<ModelEdit> {
    let rows = state.rows::<v1::Model>();
    let mut edits: Vec<ModelEdit> = Vec::new();
    for (model_key, label) in offered {
        let id = row_id(rows, host, harness_key, model_key);
        let right = rows.get(&id).is_some_and(|row| {
            row.label == *label && row.host_environment_id == host && is_offered(row)
        });
        if !right {
            edits.push(ModelEdit::Put {
                id,
                model: DiscoveredModel {
                    model_key: (*model_key).to_owned(),
                    label: (*label).to_owned(),
                    // The catalog does not store efforts yet.
                    efforts: Vec::new(),
                },
                host: host.to_owned(),
            });
        }
    }
    if !prune {
        return edits;
    }
    let mut gone = rows
        .iter()
        .filter(|(_, row)| row.harness_key == harness_key && row.host_environment_id == host)
        .filter(|(_, row)| !offered.contains_key(row.model_key.as_str()))
        .peekable();
    if gone.peek().is_some() {
        let named = named_by_routes(state, harness_key);
        edits.extend(gone.filter_map(|(id, row)| {
            match (named.contains(row.model_key.as_str()), is_offered(row)) {
                (false, _) => Some(ModelEdit::Remove(id.clone())),
                (true, true) => Some(ModelEdit::Retire(id.clone())),
                (true, false) => None,
            }
        }));
    }
    edits
}

/// `harness/model`, unless another host's row holds that id; ours is then `harness:host/model`, which no plain id can be.
fn row_id(
    rows: &BTreeMap<String, v1::Model>,
    host: &str,
    harness_key: &str,
    model_key: &str,
) -> String {
    let plain = format!("{harness_key}/{model_key}");
    let own = format!("{harness_key}:{host}/{model_key}");
    let foreign = rows
        .get(&plain)
        .is_some_and(|row| !row.host_environment_id.is_empty() && row.host_environment_id != host);
    if foreign || rows.contains_key(&own) {
        own
    } else {
        plain
    }
}

/// The models an agent is pinned to or a policy routes to: they stay, or the next turn would run on an unknown one.
fn named_by_routes<'a>(state: &'a DaemonState, harness_key: &str) -> BTreeSet<&'a str> {
    let pins = state.rows::<v1::Pin>().values().map(|pin| &pin.route);
    let policies = state.rows::<v1::FallbackPolicy>().values();
    let entries = state.rows::<v1::FallbackEntry>().values();
    pins.chain(policies.map(|policy| &policy.primary))
        .chain(entries.map(|entry| &entry.route))
        .flatten()
        .filter(|route| route.harness_key == harness_key)
        .map(|route| route.model_key.as_str())
        .collect()
}
