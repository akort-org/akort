use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Deref, DerefMut};

use akort_proto::v1;
use akort_proto::v1::event::Change;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::agents::IndexedAgentTable;
use super::secondary::{insert_secondary, remove_secondary};
use super::{Entity, NodeMeta, TableEntity, ref_id};
use crate::error::DaemonError;
use crate::storage::Tx;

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
    watchers: v1::Watcher => "watchers", |v| ref_id(&v.r#ref);
    plan_nodes: v1::PlanNode => "plan_nodes", |v| v.id.clone(), change PlanNode;
    edges: v1::Edge => "edges", |v| ref_id(&v.r#ref), change Edge, indexed IndexedEdgeTable;
    findings: v1::Finding => "findings", |v| ref_id(&v.r#ref), change Finding;
    milestones: v1::MilestoneSummary => "milestones", |v| ref_id(&v.r#ref);
    file_locks: v1::FileLock => "file_locks", |v| ref_id(&v.r#ref), indexed IndexedFileLockTable;
    landing_stages: v1::LandingStage => "landing_stages", |v| ref_id(&v.r#ref);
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
    activity: v1::ActivityEvent => "activity", |v| ref_id(&v.r#ref), change Activity, admit admit_activity;
}

fn admit_owner_request(req: &v1::OwnerRequest) -> Result<(), String> {
    if let Some(v1::owner_request::Body::ActionPrompt(prompt)) = req.body.as_ref() {
        akort_proto::validate_action_prompt_body(prompt).map_err(|error| error.to_string())?;
        akort_proto::validate_action_prompt_owner_request_budget(req)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn admit_project(project: &v1::Project) -> Result<(), String> {
    if let Some(settings) = project.settings.as_ref() {
        akort_proto::validate_project_settings(settings).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn admit_activity(row: &v1::ActivityEvent) -> Result<(), String> {
    let (bytes, max) = (
        prost::Message::encoded_len(row),
        akort_proto::MAX_ACTIVITY_ROW_BYTES,
    );
    if bytes > max {
        return Err(format!("an activity row of {bytes} bytes exceeds {max}"));
    }
    Ok(())
}
