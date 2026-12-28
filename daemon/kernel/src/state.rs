//! The in-memory projection. Every row is a generated `akort.v1` message (or a small internal
//! prost record) persisted in SQLite and rebuilt on open; `InternalState` holds host-only policy state.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::event::Change;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::DaemonError;
use crate::provider_catalog::ProviderCatalog;
use crate::storage::Tx;

mod agents;
mod secondary;

pub use agents::IndexedAgentTable;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use agents::test_support;
use secondary::{insert_secondary, remove_secondary};

/// Capability matrix row: one effective capability for a (harness, model) pair.
#[derive(Clone, PartialEq, prost::Message)]
pub struct CapabilityRow {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub harness_key: String,
    #[prost(string, tag = "3")]
    pub model_key: String,
    #[prost(message, optional, tag = "4")]
    pub capability: Option<v1::Capability>,
}

/// Edge table with an eagerly maintained `node_id -> incident edge keys` secondary index.
#[derive(Debug, Default, Clone)]
pub struct IndexedEdgeTable {
    rows: BTreeMap<String, v1::Edge>,
    by_node: BTreeMap<String, BTreeSet<String>>,
}

impl Deref for IndexedEdgeTable {
    type Target = BTreeMap<String, v1::Edge>;

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl IndexedEdgeTable {
    pub fn insert(&mut self, key: String, value: v1::Edge) -> Option<v1::Edge> {
        let previous = self.rows.insert(key.clone(), value.clone());
        if let Some(old) = &previous {
            remove_secondary(&mut self.by_node, &old.prerequisite_id, &key);
            remove_secondary(&mut self.by_node, &old.dependent_id, &key);
        }
        insert_secondary(&mut self.by_node, &value.prerequisite_id, &key);
        insert_secondary(&mut self.by_node, &value.dependent_id, &key);
        previous
    }

    pub fn remove(&mut self, key: &str) -> Option<v1::Edge> {
        let previous = self.rows.remove(key)?;
        remove_secondary(&mut self.by_node, &previous.prerequisite_id, key);
        remove_secondary(&mut self.by_node, &previous.dependent_id, key);
        Some(previous)
    }

    pub fn incident_edge_ids(&self, node_id: &str) -> impl Iterator<Item = &str> {
        self.by_node
            .get(node_id)
            .into_iter()
            .flat_map(|keys| keys.iter().map(String::as_str))
    }
}

/// File-lock table with an eagerly maintained `holder_lane_id -> lock keys` secondary index.
#[derive(Debug, Default, Clone)]
pub struct IndexedFileLockTable {
    rows: BTreeMap<String, v1::FileLock>,
    by_holder: BTreeMap<String, BTreeSet<String>>,
}

impl Deref for IndexedFileLockTable {
    type Target = BTreeMap<String, v1::FileLock>;

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl IndexedFileLockTable {
    pub fn insert(&mut self, key: String, value: v1::FileLock) -> Option<v1::FileLock> {
        let previous = self.rows.insert(key.clone(), value.clone());
        if let Some(old) = &previous {
            remove_secondary(&mut self.by_holder, &old.holder_lane_id, &key);
        }
        insert_secondary(&mut self.by_holder, &value.holder_lane_id, &key);
        previous
    }

    pub fn remove(&mut self, key: &str) -> Option<v1::FileLock> {
        let previous = self.rows.remove(key)?;
        remove_secondary(&mut self.by_holder, &previous.holder_lane_id, key);
        Some(previous)
    }

    pub fn lock_keys_for_holder(&self, holder_lane_id: &str) -> impl Iterator<Item = &str> {
        self.by_holder
            .get(holder_lane_id)
            .into_iter()
            .flat_map(|keys| keys.iter().map(String::as_str))
    }
}

/// `InternalState::nodes` map with an eagerly maintained `mission_id -> node_ids` secondary index.
///
/// Every mutable entry point (`insert`, `remove`, `modify`, `get_mut`, `entry().or_default()`,
/// `for_each_mut`) maintains `by_mission` synchronously on write via panic-safe RAII guards, so
/// `node_ids_for_mission` is a zero-copy, lock-free borrowed iterator under `state.read()`.
#[derive(Debug, Default, Clone)]
pub struct NodeMetaTable {
    rows: BTreeMap<String, NodeMeta>,
    by_mission: BTreeMap<String, BTreeSet<String>>,
}

impl PartialEq for NodeMetaTable {
    fn eq(&self, other: &Self) -> bool {
        self.rows == other.rows
    }
}

impl Eq for NodeMetaTable {}

impl Deref for NodeMetaTable {
    type Target = BTreeMap<String, NodeMeta>;

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl<'a> IntoIterator for &'a NodeMetaTable {
    type Item = (&'a String, &'a NodeMeta);
    type IntoIter = std::collections::btree_map::Iter<'a, String, NodeMeta>;

    fn into_iter(self) -> Self::IntoIter {
        self.rows.iter()
    }
}

impl Serialize for NodeMetaTable {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.rows.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for NodeMetaTable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let rows = BTreeMap::<String, NodeMeta>::deserialize(deserializer)?;
        let mut by_mission = BTreeMap::new();
        for (id, meta) in &rows {
            insert_secondary(&mut by_mission, &meta.mission_id, id);
        }
        Ok(Self { rows, by_mission })
    }
}

/// Panic-safe RAII guard that reconciles `NodeMetaTable::by_mission` on drop if `mission_id` changed.
pub struct NodeMetaGuard<'a> {
    table: &'a mut NodeMetaTable,
    id: String,
    old_mission: String,
}

impl Deref for NodeMetaGuard<'_> {
    type Target = NodeMeta;

    fn deref(&self) -> &Self::Target {
        self.table
            .rows
            .get(&self.id)
            .expect("guarded node meta exists")
    }
}

impl DerefMut for NodeMetaGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.table
            .rows
            .get_mut(&self.id)
            .expect("guarded node meta exists")
    }
}

impl Drop for NodeMetaGuard<'_> {
    fn drop(&mut self) {
        let new_mission = self
            .table
            .rows
            .get(&self.id)
            .map(|meta| meta.mission_id.clone())
            .unwrap_or_default();
        if new_mission != self.old_mission {
            remove_secondary(&mut self.table.by_mission, &self.old_mission, &self.id);
            insert_secondary(&mut self.table.by_mission, &new_mission, &self.id);
        }
    }
}

pub struct NodeMetaEntry<'a> {
    table: &'a mut NodeMetaTable,
    id: String,
}

impl<'a> NodeMetaEntry<'a> {
    pub fn or_default(self) -> NodeMetaGuard<'a> {
        let old_mission = self
            .table
            .rows
            .get(&self.id)
            .map(|meta| meta.mission_id.clone())
            .unwrap_or_default();
        self.table.rows.entry(self.id.clone()).or_default();
        NodeMetaGuard {
            table: self.table,
            id: self.id,
            old_mission,
        }
    }
}

impl NodeMetaTable {
    pub fn insert(&mut self, id: String, meta: NodeMeta) -> Option<NodeMeta> {
        let mission = meta.mission_id.clone();
        let previous = self.rows.insert(id.clone(), meta);
        if let Some(old) = &previous {
            remove_secondary(&mut self.by_mission, &old.mission_id, &id);
        }
        insert_secondary(&mut self.by_mission, &mission, &id);
        previous
    }

    pub fn remove(&mut self, id: &str) -> Option<NodeMeta> {
        let previous = self.rows.remove(id)?;
        remove_secondary(&mut self.by_mission, &previous.mission_id, id);
        Some(previous)
    }

    /// Scoped mutation helper using the panic-safe RAII guard so `by_mission` stays exact even on unwind.
    pub fn modify<R>(&mut self, id: &str, f: impl FnOnce(&mut NodeMeta) -> R) -> Option<R> {
        let mut guard = self.get_mut(id)?;
        Some(f(&mut guard))
    }

    pub fn get_mut(&mut self, id: &str) -> Option<NodeMetaGuard<'_>> {
        let old_mission = self.rows.get(id)?.mission_id.clone();
        Some(NodeMetaGuard {
            table: self,
            id: id.to_owned(),
            old_mission,
        })
    }

    pub fn entry(&mut self, id: String) -> NodeMetaEntry<'_> {
        NodeMetaEntry { table: self, id }
    }

    /// Iterates every node mutably through `NodeMetaGuard`, keeping `by_mission` exact even on unwind.
    pub fn for_each_mut(&mut self, mut f: impl FnMut(&str, &mut NodeMeta)) {
        let ids: Vec<String> = self.rows.keys().cloned().collect();
        for id in ids {
            let _ = self.modify(&id, |meta| f(&id, meta));
        }
    }

    /// Zero-copy borrowed iterator over the mission's node IDs in deterministic sorted order.
    pub fn node_ids_for_mission(&self, mission_id: &str) -> impl Iterator<Item = &str> {
        self.by_mission
            .get(mission_id)
            .into_iter()
            .flat_map(|ids| ids.iter().map(String::as_str))
    }
}

pub enum TableMut<'a, T> {
    Map(&'a mut BTreeMap<String, T>),
    Indexed {
        tables: &'a mut Tables,
        insert_fn: fn(&mut Tables, String, T) -> Option<T>,
        remove_fn: fn(&mut Tables, &str) -> Option<T>,
    },
}

impl<T> TableMut<'_, T> {
    pub fn insert(self, key: String, value: T) -> Option<T> {
        match self {
            Self::Map(map) => map.insert(key, value),
            Self::Indexed {
                tables, insert_fn, ..
            } => insert_fn(tables, key, value),
        }
    }

    pub fn remove(self, key: &str) -> Option<T> {
        match self {
            Self::Map(map) => map.remove(key),
            Self::Indexed {
                tables, remove_fn, ..
            } => remove_fn(tables, key),
        }
    }
}

pub trait Entity: prost::Message + Default + Clone + Send + Sync + 'static {
    const KIND: &'static str;
    fn key(&self) -> String;
    fn change(&self) -> Option<Change> {
        None
    }
    /// Wire limits a row must meet before any write, so neither the ledger nor SyncEvents ever carries it.
    fn admit(&self) -> Result<(), String> {
        Ok(())
    }
    /// The row `tx` would replace or remove.
    fn stored(tx: &mut Tx<'_>, key: &str) -> Option<Self>;
    fn store(self, tx: &mut Tx<'_>, key: String);
    fn erase(tx: &mut Tx<'_>, key: &str);
}

/// An [`Entity`] whose rows are served from a table of the in-memory projection.
pub trait TableEntity: Entity {
    fn table(tables: &Tables) -> &BTreeMap<String, Self>;
    fn table_mut(tables: &mut Tables) -> TableMut<'_, Self>;
}

pub fn ref_id(value: &Option<v1::Ref>) -> String {
    value.as_ref().map(|r| r.id.clone()).unwrap_or_default()
}

macro_rules! table_field_ty {
    ($ty:ty) => {
        BTreeMap<String, $ty>
    };
    ($ty:ty, $store:ty) => {
        $store
    };
}

macro_rules! table_mut_expr {
    ($tables:ident, $field:ident) => {
        TableMut::Map(&mut $tables.$field)
    };
    ($tables:ident, $field:ident, $store:ty) => {
        TableMut::Indexed {
            tables: $tables,
            insert_fn: |t, k, v| t.$field.insert(k, v),
            remove_fn: |t, k| t.$field.remove(k),
        }
    };
}

macro_rules! tables {
    ($($field:ident : $ty:ty => $kind:literal, |$v:ident| $key:expr $(, change $variant:ident)? $(, admit $admit:path)? $(, indexed $store:ty)? ;)*) => {
        #[derive(Debug, Default, Clone)]
        pub struct Tables {
            $(pub $field: table_field_ty!($ty $(, $store)?),)*
        }

        $(
            impl Entity for $ty {
                const KIND: &'static str = $kind;
                fn key(&self) -> String {
                    let $v = self;
                    $key
                }
                fn stored(tx: &mut Tx<'_>, key: &str) -> Option<Self> {
                    tx.get::<Self>(key).cloned()
                }
                fn store(self, tx: &mut Tx<'_>, key: String) {
                    tx.store_in_table(key, self);
                }
                fn erase(tx: &mut Tx<'_>, key: &str) {
                    tx.erase_from_table::<Self>(key);
                }
                $(fn change(&self) -> Option<Change> {
                    Some(Change::$variant(self.clone()))
                })?
                $(fn admit(&self) -> Result<(), String> {
                    $admit(self)
                })?
            }

            impl TableEntity for $ty {
                fn table(tables: &Tables) -> &BTreeMap<String, Self> {
                    &tables.$field
                }
                fn table_mut(tables: &mut Tables) -> TableMut<'_, Self> {
                    table_mut_expr!(tables, $field $(, $store)?)
                }
            }
        )*

        impl Tables {
            pub(crate) fn load_row(&mut self, kind: &str, body: &[u8]) -> Result<(), DaemonError> {
                match kind {
                    $($kind => {
                        let value = <$ty as prost::Message>::decode(body)?;
                        self.$field.insert(value.key(), value);
                    })*
                    other => {
                        return Err(DaemonError::Invalid(format!("unknown entity kind {other}")));
                    }
                }
                Ok(())
            }
        }

        /// Wire limits every emitted change must meet, so no path into the ledger or SyncEvents skips `Entity::admit`.
        pub(crate) fn admit_change(change: &Change) -> Result<(), String> {
            match change {
                $($(Change::$variant(v) => v.admit(),)?)*
                Change::TranscriptItem(v) => v.admit(),
                Change::Receipt(_) | Change::Deleted(_) | Change::Invalidated(_) => Ok(()),
            }
        }
    };
}

tables! {
    agents: v1::Agent => "agents", |v| ref_id(&v.r#ref), change Agent, indexed IndexedAgentTable;
    missions: v1::Mission => "missions", |v| ref_id(&v.r#ref), change Mission;
    waves: v1::Wave => "waves", |v| ref_id(&v.r#ref), change Wave;
    queue_items: v1::QueueItem => "queue", |v| ref_id(&v.r#ref), change QueueItem;
    requests: v1::OwnerRequest => "requests", |v| ref_id(&v.r#ref), change OwnerRequest, admit admit_owner_request;
    todos: v1::Todo => "todos", |v| ref_id(&v.r#ref);
    projects: v1::Project => "projects", |v| ref_id(&v.r#ref), change Project, admit admit_project;
    tree_milestones: v1::Milestone => "tree_milestones", |v| ref_id(&v.r#ref);
    watchers: v1::Watcher => "watchers", |v| ref_id(&v.r#ref);
    plan_nodes: v1::PlanNode => "plan_nodes", |v| v.id.clone(), change PlanNode;
    edges: v1::Edge => "edges", |v| ref_id(&v.r#ref), change Edge, indexed IndexedEdgeTable;
    findings: v1::Finding => "findings", |v| ref_id(&v.r#ref), change Finding;
    milestones: v1::MilestoneSummary => "milestones", |v| ref_id(&v.r#ref);
    file_locks: v1::FileLock => "file_locks", |v| ref_id(&v.r#ref), indexed IndexedFileLockTable;
    landing_stages: v1::LandingStage => "landing_stages", |v| ref_id(&v.r#ref);
    structural_changes: v1::StructuralChange => "structural_changes", |v| ref_id(&v.r#ref);
    prs: v1::PullRequest => "prs", |v| ref_id(&v.r#ref), change PullRequest;
    pr_checks: v1::PrCheck => "pr_checks", |v| ref_id(&v.r#ref);
    review_threads: v1::ReviewThread => "review_threads", |v| ref_id(&v.r#ref);
    guides: v1::GuideEntry => "guides", |v| ref_id(&v.r#ref);
    harnesses: v1::Harness => "harnesses", |v| v.harness_key.clone();
    models: v1::Model => "models", |v| ref_id(&v.r#ref);
    pools: v1::Pool => "pools", |v| v.pool_key.clone();
    accounts: v1::Account => "accounts", |v| ref_id(&v.r#ref), change Account;
    pins: v1::Pin => "pins", |v| v.agent_id.clone(), change Pin;
    route_events: v1::RouteEvent => "route_events", |v| ref_id(&v.r#ref), change RouteEvent;
    policies: v1::FallbackPolicy => "policies", |v| ref_id(&v.r#ref);
    fallback_entries: v1::FallbackEntry => "fallback_entries", |v| ref_id(&v.r#ref);
    capabilities: CapabilityRow => "capabilities", |v| v.key.clone();
    roles: v1::Role => "roles", |v| v.role_key.clone();
    mcp_servers: v1::McpServer => "mcp_servers", |v| v.server_key.clone();
    quotas: v1::QuotaWindow => "quotas", |v| ref_id(&v.r#ref), change QuotaWindow;
    usage: v1::UsageSample => "usage", |v| ref_id(&v.r#ref);
    environments: v1::Environment => "environments", |v| ref_id(&v.r#ref), change Environment;
    routes: v1::ConnectionRoute => "routes", |v| ref_id(&v.r#ref), change ConnectionRoute;
    devices: v1::Device => "devices", |v| ref_id(&v.r#ref);
    leases: v1::Lease => "leases", |v| ref_id(&v.r#ref);
    waiters: v1::Waiter => "waiters", |v| ref_id(&v.r#ref);
    handoffs: v1::Handoff => "handoffs", |v| ref_id(&v.r#ref);
    host_receipts: v1::HostReceipt => "host_receipts", |v| ref_id(&v.r#ref);
    processes: v1::OwnedProcess => "processes", |v| ref_id(&v.r#ref);
    recovery_batches: v1::RecoveryBatch => "recovery_batches", |v| v.recovery_id.clone(), change RecoveryBatch;
    recovery_leads: v1::RecoveryLeadEntry => "recovery_leads", |v| format!("{}/{}", v.recovery_id, v.lead_id), change RecoveryLead;
    stages: v1::Stage => "stages", |v| ref_id(&v.r#ref);
    stage_checks: v1::StageCheck => "stage_checks", |v| ref_id(&v.r#ref);
    artifacts: v1::Artifact => "artifacts", |v| ref_id(&v.r#ref);
    chunks: v1::Chunk => "chunks", |v| ref_id(&v.r#ref);
    watcher_runs: v1::WatcherRun => "watcher_runs", |v| ref_id(&v.r#ref);
    contracts: v1::Contract => "contracts", |v| ref_id(&v.r#ref);
    log_chunks: v1::LogChunk => "log_chunks", |v| ref_id(&v.r#ref);
    scheduled_tasks: v1::ScheduledTask => "scheduled_tasks", |v| v.id.clone(), change ScheduledTask;
}

fn admit_owner_request(req: &v1::OwnerRequest) -> Result<(), String> {
    if let Some(v1::owner_request::Body::ActionPrompt(prompt)) = req.body.as_ref() {
        akort_proto::validate_action_prompt_body(prompt).map_err(|error| error.to_string())?;
        let encoded_len = prost::Message::encoded_len(req);
        if encoded_len > akort_proto::MAX_ACTION_PROMPT_REQUEST_ROW_BYTES {
            return Err(format!(
                "action_prompt request encoded size {encoded_len} exceeds maximum {}",
                akort_proto::MAX_ACTION_PROMPT_REQUEST_ROW_BYTES
            ));
        }
    }
    Ok(())
}

fn admit_project(project: &v1::Project) -> Result<(), String> {
    if let Some(settings) = project.settings.as_ref() {
        akort_proto::validate_project_settings(settings).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn default_turn_generation() -> u64 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRouteSwitch {
    pub route_bytes: Vec<u8>,
    pub account_key: Option<String>,
    pub context_policy: i32,
    pub requested_generation: u64,
    #[serde(default)]
    pub command_id: String,
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub target_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMeta {
    pub mission_id: String,
    pub turn_id: String,
    #[serde(default = "default_turn_generation")]
    pub turn_generation: u64,
    pub explicit_stop: bool,
    pub recovery_paused: bool,
    pub failback_pending: bool,
    pub policy_id: Option<String>,
    pub route_ordinal: u64,
    pub reconnect_attempts: u32,
    /// Spawn order among the agent's depth peers; subtree pages sort by (depth, ordinal).
    pub ordinal: u64,
    /// True only once `turn_boundary` affirmatively recorded the end of `turn_id`.
    #[serde(default)]
    pub turn_settled: bool,
    #[serde(default)]
    pub pending_route: Option<PendingRouteSwitch>,
    /// Bound by `request_review`/`request_spec_review` in the spawn tx; `ReviewSubmit` authz enforces it.
    #[serde(default)]
    pub review_binding: Option<ReviewBinding>,
    /// Latest context-token count observed for the agent's session (rotation input).
    #[serde(default)]
    pub last_context_tokens: u64,
    /// Durable, fenced context-rotation intent recorded by the rotation sink.
    #[serde(default)]
    pub rotation: Option<RotationIntent>,
    /// Runtime-mode override set by `SetPermissions` at AGENT or SUBTREE scope.
    #[serde(default)]
    pub runtime_mode: Option<ScopedMode>,
    /// System wakes (wave wakes, nudges, answers) awaiting the agent's next turn.
    #[serde(default)]
    pub system_inbox: Vec<SystemWake>,
    /// The last wake Send minted for this inbox; a new one waits until it is done.
    #[serde(default)]
    pub wake_send: Option<String>,
    /// Wake Sends minted since entries were last delivered; keys the next attempt and its backoff.
    #[serde(default)]
    pub wake_attempts: u32,
    /// When maintenance may re-arm a released wake; cleared on delivery.
    #[serde(default)]
    pub wake_retry_at_ms: Option<i64>,
    /// The spawn's structured `owned_files`, so the first turn's doc hints need no lane lock yet.
    #[serde(default)]
    pub owned_files: Vec<String>,
    /// The turn attempt the runner reserved or the provider accepted; cleared by that attempt's settle, a release or an outage close.
    #[serde(default)]
    pub active_attempt: Option<ActiveAttempt>,
    /// Durable reason the agent's outbox claims stay pending; cleared only by proof of recovery or an Owner resume.
    #[serde(default)]
    pub hold: Option<AgentHold>,
    /// Highest pin generation ever issued to the agent; a re-pin after a released pin never reuses one.
    #[serde(default)]
    pub pin_high_water: u64,
    /// Last hold id minted for the agent; every new hold instance, agent or session, takes the next one.
    #[serde(default)]
    pub hold_seq: u64,
    /// Hold id minted with the latest `hold`; meaningful only while `hold` is set.
    #[serde(default)]
    pub agent_hold_id: u64,
    /// Hold id of each of the agent's sessions in `recovery_hold`, keyed by `session_store::hold_slot`.
    #[serde(default)]
    pub session_holds: BTreeMap<String, u64>,
    /// The Owner's requests to recover exactly these session hold instances.
    #[serde(default)]
    pub owner_recovery: Vec<OwnerRecovery>,
    /// The daemon instance that reserved the open attempt.
    #[serde(default)]
    pub attempt_daemon: Option<AttemptDaemon>,
    /// Boot's proof that this exact open in-process attempt's runtime died with an earlier daemon instance.
    #[serde(default)]
    pub boot_absence: Option<ActiveAttempt>,
    /// The Owner resumed this agent after Stop, and its re-pin was not admitted; its Sends wait for a pin.
    #[serde(default)]
    pub awaiting_repin: bool,
    #[serde(default)]
    pub pending_fresh_context: bool,
    #[serde(default)]
    pub fresh_context_watermark: Option<u64>,
}

/// The daemon instance that reserved one attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptDaemon {
    pub intent_key: String,
    pub turn_id: String,
    pub turn_generation: u64,
    pub instance: String,
    /// The delivering adapter's runtime class was InProcess at reservation.
    #[serde(default)]
    pub in_process: bool,
}

impl AttemptDaemon {
    pub fn names(&self, attempt: &ActiveAttempt) -> bool {
        self.intent_key == attempt.intent_key
            && self.turn_id == attempt.turn_id
            && self.turn_generation == attempt.turn_generation
    }
}

/// The Owner's request to recover one held session instance; it never authorizes another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerRecovery {
    pub hold_id: u64,
    /// Epoch of the recovery pass that claimed this request (0: unclaimed); only that pass may tear down the runtime.
    #[serde(default)]
    pub claim: u64,
}

/// Session identity an attempt was delivered to.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptKey {
    pub harness_key: String,
    pub provider_key: String,
    pub account_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttemptKind {
    Send,
    Seed,
    SafeRestart,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttemptPhase {
    /// Written in the revalidate tx, before the adapter is asked to deliver.
    Reserved,
    /// Written when the delivery is accepted; `provider_turn_id` is known only to adapters with turn identity.
    Accepted {
        #[serde(default)]
        provider_turn_id: Option<String>,
    },
}

/// One turn attempt delivered, or about to be delivered, to a provider session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveAttempt {
    pub intent_key: String,
    pub turn_id: String,
    pub turn_generation: u64,
    pub kind: AttemptKind,
    pub key: AttemptKey,
    pub session_gen: i64,
    pub session_bind_token: String,
    /// The pin generation at reservation; a settle arms rotation only against this pin, never a later one.
    #[serde(default)]
    pub pin_generation: u64,
    pub phase: AttemptPhase,
}

/// Why an agent is held, with the evidence recorded when the hold was taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HoldReason {
    Outage {
        account: String,
        /// `v1::ErrorClass` as i32.
        class: i32,
        #[serde(default)]
        retry_after_until_ms: Option<i64>,
        #[serde(default)]
        resets_at: Option<i64>,
    },
    /// The DB refused the attempt's settle; it is never settled, and only an Owner `ResumeAgent` clears it.
    SettleFailed {
        attempt: ActiveAttempt,
        /// The attempt's usage, never written to `usage_calls`; the Owner resume replays it.
        #[serde(default)]
        usage: Vec<crate::mcp::advisories::UsageSample>,
        /// The transcript tail that was never written.
        #[serde(default)]
        truncated_bytes: u64,
        #[serde(default)]
        truncated_rows: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentHold {
    pub reason: HoldReason,
    pub since_ms: i64,
}

/// One queued system wake; `key` makes pushes idempotent.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemWake {
    pub key: String,
    pub text: String,
    /// The transcript notice stamped with the turn that drains it.
    #[serde(default)]
    pub transcript_id: String,
    /// The in-flight Send carrying this entry; it leaves the inbox only when that Send's turn starts.
    #[serde(default)]
    pub claimed_by: Option<String>,
}

/// Lifecycle of a [`RotationIntent`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RotationState {
    #[default]
    Pending,
    Applied,
    /// The restart was proven never to execute within its retry cap; the session is unchanged.
    Abandoned,
}

impl RotationState {
    /// True once the intent can no longer arm or apply.
    pub fn is_closed(self) -> bool {
        matches!(self, Self::Applied | Self::Abandoned)
    }
}

/// A context rotation decided at a usage threshold and applied once the turn settles.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotationIntent {
    pub rotation_gen: u64,
    pub target_session_gen: u64,
    pub seed_ref: Option<String>,
    pub observed_tokens: u64,
    pub turn_generation: u64,
    pub pin_generation: u64,
    pub state: RotationState,
}

/// A `v1::RuntimeMode` value with the `v1::PermissionScope` it was set at.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedMode {
    pub mode: i32,
    pub scope: i32,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewBinding {
    pub lane_id: String,
    pub head_sha: String,
    pub review_slot_id: String,
    pub round: u32,
    pub tail_items: Vec<String>,
    pub plan_id: String,
    /// `PlanNode.structural_revision` the reviewer was bound at.
    #[serde(default)]
    pub structural_revision: u64,
    /// `PlanNode.review_generation` the reviewer was bound at.
    #[serde(default)]
    pub review_generation: u64,
    /// Review admitted under this binding; a re-submit on it never consumes another round.
    #[serde(default)]
    pub admitted_review_id: Option<String>,
}

impl Default for AgentMeta {
    fn default() -> Self {
        Self {
            mission_id: String::new(),
            turn_id: String::new(),
            turn_generation: default_turn_generation(),
            explicit_stop: false,
            recovery_paused: false,
            failback_pending: false,
            policy_id: None,
            route_ordinal: 0,
            reconnect_attempts: 0,
            ordinal: 0,
            turn_settled: false,
            pending_route: None,
            review_binding: None,
            last_context_tokens: 0,
            rotation: None,
            runtime_mode: None,
            system_inbox: Vec::new(),
            wake_send: None,
            wake_attempts: 0,
            wake_retry_at_ms: None,
            owned_files: Vec::new(),
            active_attempt: None,
            hold: None,
            pin_high_water: 0,
            hold_seq: 0,
            agent_hold_id: 0,
            session_holds: BTreeMap::new(),
            owner_recovery: Vec::new(),
            attempt_daemon: None,
            boot_absence: None,
            awaiting_repin: false,
            pending_fresh_context: false,
            fresh_context_watermark: None,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attestation {
    pub head_sha: String,
    pub baseline_id: String,
    pub passed: Option<bool>,
    #[serde(default)]
    pub attempt_id: String,
    #[serde(default)]
    pub repo_id: String,
    #[serde(default)]
    pub evidence_revision: u64,
    #[serde(default)]
    pub scope_grant_version: u64,
    #[serde(default)]
    pub policy_hash: String,
    #[serde(default)]
    pub commands_hash: String,
    #[serde(default)]
    pub owner_epoch: u64,
    #[serde(default)]
    pub claim_generation: u64,
    #[serde(default)]
    pub artifact_ref: Option<String>,
    /// Whole-attempt diffstat written with the settlement; `lane_inspect` reads it.
    #[serde(default)]
    pub diffstat: Option<DiffCounts>,
    /// The first 20 non-passing manifest entries of the settled attempt.
    #[serde(default)]
    pub failed_entries: Vec<FailedEntry>,
    #[serde(default)]
    pub failed_entries_total: u64,
}

/// Serde mirror of `v1::VerificationEntry` (prost types carry no serde derives).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedEntry {
    pub path: String,
    pub change_kind: String,
    pub old_mode: String,
    pub new_mode: String,
    /// `v1::VerificationEntryStatus` as i32.
    pub status: i32,
    pub reason: Option<String>,
}

/// Verify diffstat over one attempt's `base..head` range.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffCounts {
    pub files: u64,
    pub added: u64,
    pub removed: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeMeta {
    pub mission_id: String,
    pub done: bool,
    #[serde(default)]
    pub running: bool,
    pub repo_id: String,
    #[serde(default)]
    pub ownership_version: u64,
    pub attestation: Option<Attestation>,
    /// Review rounds submitted against this node; a fresh reviewer never resets it.
    #[serde(default)]
    pub review_rounds: u32,
    /// False only on nodes predating `review_rounds`; the first submit seeds the count from `review_count`.
    #[serde(default)]
    pub review_rounds_seeded: bool,
    /// Lead/Coordinator reason allowing a review round beyond the second.
    #[serde(default)]
    pub review_round_override: Option<String>,
    /// Set by FixNow triage: an APPROVE at or after this review generation is required.
    #[serde(default)]
    pub rereview_after_generation: Option<u64>,
    /// Review generation of the latest APPROVE.
    #[serde(default)]
    pub last_approve_generation: Option<u64>,
    /// `ownership_version` at the latest APPROVE; locks granted after it form the review delta.
    #[serde(default)]
    pub approved_ownership_version: Option<u64>,
}

/// Per-node `DesignGate` mirror and `AdoptAgent` record, keyed like `InternalState::nodes`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDesignAdoption {
    /// Mirror of the node's latest `design_approvals` row, written in the same tx as the row.
    #[serde(default)]
    pub design_bound: Option<DesignBinding>,
    #[serde(default)]
    pub adopted_at_sha: Option<String>,
    /// The agent that adopted the node; `adopted_at_sha` is valid only while it still owns the node.
    #[serde(default)]
    pub adopted_by: Option<String>,
    /// Paths already dirty in a shared workspace at adoption; empty when the workspace is private.
    #[serde(default)]
    pub dirty_snapshot: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesignDecision {
    Pending,
    Approved,
    Revise,
    Waived,
}

/// One design revision and its decision, bound to the node's `structural_revision` when decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignBinding {
    pub revision: u64,
    pub content_digest: Option<String>,
    pub decision: DesignDecision,
    pub node_revision: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountMeta {
    pub pool_key: String,
    pub aimd_window: u32,
    pub aimd_capacity: u32,
    /// Retired: launches are derived (`routing::capacity::InFlight`). Always 0, and written only so an older build can load the row.
    #[serde(rename = "launches_in_window", default, skip_deserializing)]
    pub retired_launches: u32,
    pub retry_after_until_ms: Option<i64>,
    pub outage_since_ms: Option<i64>,
    pub drain_request: Option<String>,
    #[serde(default)]
    pub in_flight_reservations: u32,
    /// Where the account is reached: its `--route-endpoint` flag, else its enabled keyless owner-added local endpoint; rebuilt on every account sync and start.
    #[serde(default)]
    pub endpoint: Option<AccountEndpoint>,
    /// Bumped whenever a hold is recorded for the account; a probe result carrying an older epoch is stale.
    #[serde(default)]
    pub probe_epoch: u64,
    /// Native codex thread id to the cumulative token total already counted for it; one u64 per thread per account, pruned when sessions retire (L4b follow-up).
    #[serde(default)]
    pub codex_thread_totals: BTreeMap<String, u64>,
    /// What the account last listed; read it through [`Self::known_models`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_models: Option<ServedModels>,
}

impl AccountMeta {
    /// Model key to label of what the account serves; `None` when unknown, as it is after a move to another endpoint.
    pub fn known_models(&self) -> Option<&BTreeMap<String, String>> {
        let served = self.served_models.as_ref()?;
        (served.endpoint == self.endpoint).then_some(&served.models)
    }
}

/// The models an account listed, and the endpoint it listed them at.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServedModels {
    pub endpoint: Option<AccountEndpoint>,
    pub models: BTreeMap<String, String>,
    /// The list was cut short, so a model missing from it may still be served.
    #[serde(default)]
    pub partial: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountEndpoint {
    pub url: String,
    #[serde(default)]
    pub secret: Option<SecretRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SecretRef {
    Env(String),
    File(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseScopeState {
    Active,
    Withdrawn,
    Removed,
}

/// The `leases` directory under the delegated root, pinned by its `(st_dev, st_ino)` at `mkdir`; always reopened
/// beneath the current root, never by a stored path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeParent {
    pub dev: u64,
    pub ino: u64,
}

/// One lease's cgroup scope `<delegated>/leases/<lease_id>-<seq>`; `seq` is never reused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseScope {
    pub scope_id: String,
    pub state: LeaseScopeState,
    /// Set by the grant tx; the post-commit `mkdir` follows it and boot never recreates a created scope.
    pub created: bool,
    /// Every process of the holder and its lanes was inside the scope from the grant on.
    pub covered: bool,
    /// The holder's ownership revision the grant's coverage proof was taken at; any other revision voids it.
    #[serde(default)]
    pub granted_revision: u64,
    /// The `leases` directory the scope was made in; `None` (never made, or a name collision) is never joined,
    /// killed or ENOENT proof.
    #[serde(default)]
    pub parent: Option<ScopeParent>,
    /// `resume_attempt_id`s authorized to join, not yet recorded as processes.
    #[serde(default)]
    pub reservations: BTreeSet<String>,
    /// Exact admitted identities `<pid>:<start_identity>` (see `cgroup::member_key`); a ref alone is reusable.
    #[serde(default)]
    pub members: BTreeSet<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAutoTitle {
    pub trigger_ref_id: String,
    pub observed_rev: u64,
    pub observed_title: String,
    pub observed_title_rev: u64,
    pub prompt: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionMeta {
    pub owner_epoch: u64,
    pub owner_environment_id: String,
    /// Recorded when the tree reaches `Paused`; cleared when it runs again.
    #[serde(default)]
    pub checkpoint: Option<MissionCheckpoint>,
    /// Mission-scope `v1::RuntimeMode`, validated at create and updated by `SetPermissions`.
    #[serde(default)]
    pub runtime_mode: Option<i32>,
    /// Mission-scope `v1::InteractionMode`, validated and persisted at create.
    #[serde(default)]
    pub interaction_mode: Option<i32>,
    #[serde(default)]
    pub auto_title_reserved: bool,
    #[serde(default)]
    pub auto_title_pending: Option<PendingAutoTitle>,
    #[serde(default)]
    pub title_revision: u64,
    #[serde(default)]
    pub target_folders: Vec<String>,
    #[serde(default)]
    pub plan_revision: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSpecMeta {
    #[serde(default)]
    pub spec: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub repo_id: String,
    #[serde(default)]
    pub planned_owned_files: Vec<String>,
    #[serde(default)]
    pub released_files: BTreeSet<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDagMetrics {
    pub node_count: usize,
    pub edge_count: usize,
    pub critical_path: usize,
    pub widest_level: usize,
    pub max_ready_antichain: usize,
    pub ownership_entries: usize,
    pub ownership_bytes: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionCheckpoint {
    pub checkpoint_id: String,
    pub mission_revision: u64,
    pub owner_epoch: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceMeta {
    pub capacity: u32,
    pub fence: u64,
    pub waiter_seq: u64,
}

/// Host-only scheduler, plan and federation state persisted as one `state_snapshots` row per commit.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalState {
    pub seeded_atlas: bool,
    pub sequence: u64,
    pub agent_ordinal: u64,
    pub agents: BTreeMap<String, AgentMeta>,
    pub nodes: NodeMetaTable,
    #[serde(default)]
    pub node_design_adoption: BTreeMap<String, NodeDesignAdoption>,
    pub accounts: BTreeMap<String, AccountMeta>,
    pub missions: BTreeMap<String, MissionMeta>,
    pub review_slots: BTreeMap<String, u32>,
    pub policy_active_ordinal: BTreeMap<String, u64>,
    pub resources: BTreeMap<String, ResourceMeta>,
    pub pairing_codes: BTreeMap<String, PairingCode>,
    #[serde(default)]
    pub staged_bindings: BTreeMap<String, StagedBinding>,
    /// Device ID to the SHA-256 hex digest of its paired credential.
    #[serde(default)]
    pub device_credentials: BTreeMap<String, String>,
    #[serde(default)]
    pub credential_verifier_version: u32,
    #[serde(default)]
    pub devices_requiring_repair: BTreeSet<String>,
    /// Unresolved remote inference reservations keyed by their reservation intent key.
    #[serde(default)]
    pub inference_reservations: BTreeMap<String, InferenceReservation>,
    /// Handoff ID to the destination acknowledgment of one exact preparation.
    #[serde(default)]
    pub transfer_acknowledgments: BTreeMap<String, TransferAck>,
    /// Claimed agent outbox intents fenced as uncertain after recovery reconciliation.
    #[serde(default)]
    pub uncertain_outbox_intents: BTreeMap<String, String>,
    #[serde(default)]
    pub removed_watcher_missions: BTreeMap<String, String>,
    #[serde(default)]
    pub removed_watcher_targets: BTreeMap<String, RemovedWatcherTarget>,
    /// Wave id to host-only barrier state; retired ids are never reused.
    #[serde(default)]
    pub wave_meta: BTreeMap<String, WaveMeta>,
    /// Lease id to its cgroup scope.
    #[serde(default)]
    pub lease_scopes: BTreeMap<String, LeaseScope>,
    /// `--route-endpoint` routes as of this boot, keyed by account; an account connected later starts with its route.
    #[serde(default)]
    pub route_endpoints: BTreeMap<String, AccountEndpoint>,
    #[serde(default)]
    pub queued_send_meta: BTreeMap<String, QueuedSendMeta>,
    #[serde(default)]
    pub node_specs: BTreeMap<String, NodeSpecMeta>,
    /// Lane id to its linked PR ids as far as their order is known, last link last; only lanes with several PRs have an entry.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lane_pr_order: BTreeMap<String, Vec<String>>,
    /// Mirror of the 0019 tables, loaded by `load_state`; never part of the JSON snapshot.
    #[serde(skip)]
    pub pipelining: std::sync::Arc<crate::plan_engine::pipelining::PipeliningState>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedCitation {
    pub id: String,
    pub source_item_id: String,
    pub quoted_text: String,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub start_offset: u32,
    #[serde(default)]
    pub end_offset: u32,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub suffix: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedSendMeta {
    #[serde(default)]
    pub citations: Vec<QueuedCitation>,
    #[serde(default)]
    pub fresh_context: bool,
    #[serde(default)]
    pub attachments: Vec<Vec<u8>>,
    #[serde(default)]
    pub legacy_parked: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedWatcherTarget {
    pub root_id: String,
    #[serde(default)]
    pub rule_id: String,
    /// Watcher cursor generation at removal; notifications at other generations are stale.
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub mission_id: String,
}

/// Host-only wave barrier state alongside the public `v1::Wave` row.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaveMeta {
    /// True once the member count is fixed (by `expected_count` or by sealing).
    pub armed: bool,
    pub expected_count: Option<u64>,
    /// Spawned members; written only by `waves::on_member_spawned` in the spawn tx.
    pub member_count: u64,
    pub retired: bool,
    /// A fired barrier whose parent could not be woken yet; delivered once on resume.
    pub wake_pending: Option<WakeRecord>,
}

/// One fired wave barrier awaiting delivery to its parent.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeRecord {
    pub generation: u64,
    pub receipt_ref: String,
    pub child_results_ref: String,
}

/// A destination's acceptance of one preparation of a handoff; a re-prepare needs a fresh one.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferAck {
    pub destination_environment_id: String,
    pub preparation_revision: u64,
    pub checkpoint_id: String,
    pub handoff_fence: u64,
}

/// Who may consume a staged batch, fixed when its first chunk is admitted.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedBinding {
    pub principal_id: String,
    pub environment_id: String,
    pub target_key: String,
}

/// One remote inference reservation, bound to the account and pin generation that made it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceReservation {
    pub agent_id: String,
    pub turn_id: String,
    pub account_key: String,
    pub pin_generation: u64,
    pub lease_id: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingCode {
    pub device_id: String,
    pub expires_at_ms: i64,
}

#[derive(Debug, Default, Clone)]
pub struct DaemonState {
    pub tables: Tables,
    pub internal: InternalState,
    /// Set once at boot; neither persisted nor rolled back.
    pub providers: Arc<ProviderCatalog>,
}

impl DaemonState {
    pub fn get<T: TableEntity>(&self, key: &str) -> Option<&T> {
        T::table(&self.tables).get(key)
    }

    pub fn rows<T: TableEntity>(&self) -> &BTreeMap<String, T> {
        T::table(&self.tables)
    }

    /// Agents in a mission tree counted once each, by state.
    pub fn agent_counts(&self, mission_id: &str) -> v1::AgentCounts {
        let mut counts = v1::AgentCounts::default();
        for (id, agent) in &self.tables.agents {
            let in_mission = self
                .internal
                .agents
                .get(id)
                .is_some_and(|meta| meta.mission_id == mission_id);
            if !in_mission {
                continue;
            }
            match agent.state.and_then(|s| v1::AgentState::try_from(s).ok()) {
                Some(v1::AgentState::Running) => counts.running += 1,
                Some(v1::AgentState::Waiting) => counts.waiting += 1,
                Some(v1::AgentState::NeedsYou) => counts.needs_you += 1,
                Some(v1::AgentState::Queued) => counts.queued += 1,
                Some(v1::AgentState::Done) => counts.done += 1,
                Some(v1::AgentState::Failed) => counts.failed += 1,
                Some(v1::AgentState::Stopped) => counts.stopped += 1,
                None => {}
            }
        }
        counts
    }
}

pub fn agent_state(agent: &v1::Agent) -> Option<v1::AgentState> {
    agent.state.and_then(|s| v1::AgentState::try_from(s).ok())
}

pub fn account_status(account: &v1::Account) -> Option<v1::AccountLifecycleStatus> {
    account
        .status
        .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok())
}

pub fn account_health(account: &v1::Account) -> Option<v1::AccountHealth> {
    account
        .health
        .and_then(|s| v1::AccountHealth::try_from(s).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_without_track4a_fields_decode_to_defaults() {
        let agent: AgentMeta = serde_json::from_str(
            r#"{"mission_id":"m","turn_id":"t","explicit_stop":false,"recovery_paused":false,"failback_pending":false,"policy_id":null,"route_ordinal":0,"reconnect_attempts":0,"ordinal":1}"#,
        )
        .expect("old agent row");
        assert_eq!((agent.active_attempt, agent.hold), (None, None));
        let account: AccountMeta = serde_json::from_str(
            r#"{"pool_key":"p","aimd_window":1,"aimd_capacity":1,"launches_in_window":8,"retry_after_until_ms":null,"outage_since_ms":null,"drain_request":null}"#,
        )
        .expect("old account row");
        assert_eq!(account.known_models(), None);
        assert_eq!((account.retired_launches, account.probe_epoch), (0, 0));
        assert_eq!(account.endpoint, None);
        let row = serde_json::to_value(AccountMeta::default()).unwrap();
        assert_eq!(
            row["launches_in_window"], 0,
            "an older build still needs it"
        );
        let internal: InternalState = serde_json::from_str(
            r#"{"seeded_atlas":true,"sequence":3,"agent_ordinal":0,"agents":{},"nodes":{},"accounts":{},"missions":{},"review_slots":{},"policy_active_ordinal":{},"resources":{},"pairing_codes":{}}"#,
        )
        .expect("old internal state");
        assert!(internal.lease_scopes.is_empty());
        let intent: RotationIntent = serde_json::from_str(
            r#"{"rotation_gen":1,"target_session_gen":2,"seed_ref":null,"observed_tokens":9,"turn_generation":1,"pin_generation":1,"state":"Applied"}"#,
        )
        .expect("old intent");
        assert_eq!(intent.state, RotationState::Applied);
    }

    #[test]
    fn hold_evidence_round_trips() {
        let attempt = ActiveAttempt {
            intent_key: "send:a".into(),
            turn_id: "t".into(),
            turn_generation: 2,
            kind: AttemptKind::Seed,
            key: AttemptKey::default(),
            session_gen: 4,
            session_bind_token: "tok".into(),
            pin_generation: 7,
            phase: AttemptPhase::Accepted {
                provider_turn_id: Some("p1".into()),
            },
        };
        for reason in [
            HoldReason::Outage {
                account: "acct".into(),
                class: v1::ErrorClass::MacroQuotaExhausted as i32,
                retry_after_until_ms: Some(10),
                resets_at: Some(20),
            },
            HoldReason::SettleFailed {
                attempt: attempt.clone(),
                usage: vec![crate::mcp::advisories::UsageSample {
                    context_tokens: 3,
                    ..Default::default()
                }],
                truncated_bytes: 9,
                truncated_rows: 2,
            },
        ] {
            let hold = AgentHold {
                reason,
                since_ms: 5,
            };
            let back: AgentHold =
                serde_json::from_slice(&serde_json::to_vec(&hold).unwrap()).unwrap();
            assert_eq!(back, hold);
        }
        let old = format!(
            r#"{{"reason":{{"SettleFailed":{{"attempt":{}}}}},"since_ms":5}}"#,
            serde_json::to_string(&attempt).unwrap()
        );
        let decoded: AgentHold =
            serde_json::from_str(&old).expect("pre-evidence settle-failed hold");
        assert_eq!(
            decoded.reason,
            HoldReason::SettleFailed {
                attempt,
                usage: Vec::new(),
                truncated_bytes: 0,
                truncated_rows: 0,
            }
        );
    }

    #[test]
    fn node_meta_table_reindexes_mission_id_across_every_mutable_api() {
        let mut table = NodeMetaTable::default();
        table.insert(
            "n1".into(),
            NodeMeta {
                mission_id: "m1".into(),
                ..Default::default()
            },
        );
        fn ids<'a>(t: &'a NodeMetaTable, m: &str) -> Vec<&'a str> {
            t.node_ids_for_mission(m).collect()
        }
        assert_eq!(ids(&table, "m1"), vec!["n1"]);
        assert!(ids(&table, "m2").is_empty());

        // Scoped modify helper re-indexes immediately.
        table.modify("n1", |meta| meta.mission_id = "m2".into());
        assert!(ids(&table, "m1").is_empty());
        assert_eq!(ids(&table, "m2"), vec!["n1"]);

        // Direct get_mut RAII guard re-indexes on drop.
        table.get_mut("n1").expect("n1").mission_id = "m3".into();
        assert!(ids(&table, "m2").is_empty());
        assert_eq!(ids(&table, "m3"), vec!["n1"]);

        // entry().or_default() RAII guard re-indexes on drop.
        table.entry("n2".into()).or_default().mission_id = "m3".into();
        assert_eq!(ids(&table, "m3"), vec!["n1", "n2"]);

        // for_each_mut re-indexes every modified node.
        table.for_each_mut(|_, meta| meta.mission_id = "m4".into());
        assert!(ids(&table, "m3").is_empty());
        assert_eq!(ids(&table, "m4"), vec!["n1", "n2"]);

        // F490: unwinding during modify or while holding NodeMetaGuard still reconciles by_mission.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            table.modify("n1", |meta| {
                meta.mission_id = "m5".into();
                panic!("boom inside modify");
            });
        }));
        assert!(panicked.is_err());
        assert_eq!(ids(&table, "m4"), vec!["n2"]);
        assert_eq!(ids(&table, "m5"), vec!["n1"]);

        let panicked_guard = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = table.get_mut("n2").expect("n2");
            guard.mission_id = "m5".into();
            panic!("boom while holding guard");
        }));
        assert!(panicked_guard.is_err());
        assert!(ids(&table, "m4").is_empty());
        assert_eq!(ids(&table, "m5"), vec!["n1", "n2"]);

        table.remove("n1");
        assert_eq!(ids(&table, "m5"), vec!["n2"]);
    }
}
