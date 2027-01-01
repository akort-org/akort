//! The in-memory projection. Every row is a generated `akort.v1` message (or a small internal
//! prost record) persisted in SQLite and rebuilt on open; `InternalState` holds host-only policy state.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::event::Change;
use serde::{Deserialize, Serialize};

use crate::provider_catalog::ProviderCatalog;
use crate::storage::Tx;

pub mod agents;
mod secondary;

pub use agents::IndexedAgentTable;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use agents::test_support;

mod tables;
#[cfg(test)]
mod tests;

pub(crate) use tables::admit_change;
pub use tables::{
    CapabilityRow, IndexedEdgeTable, IndexedFileLockTable, NodeMetaEntry, NodeMetaGuard,
    NodeMetaTable, TableMut, Tables,
};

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRouteSwitch {
    pub route_bytes: Vec<u8>,
    pub account_key: Option<String>,
    pub context_policy: i32,
    pub requested_generation: u64,
    pub command_id: String,
    pub actor: String,
    pub device_id: String,
    pub target_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMeta {
    pub mission_id: String,
    pub turn_id: String,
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
    pub turn_settled: bool,
    pub pending_route: Option<PendingRouteSwitch>,
    /// Bound by `request_review`/`request_spec_review` in the spawn tx; `ReviewSubmit` authz enforces it.
    pub review_binding: Option<ReviewBinding>,
    /// Latest context-token count observed for the agent's session (rotation input).
    pub last_context_tokens: u64,
    /// Durable, fenced context-rotation intent recorded by the rotation sink.
    pub rotation: Option<RotationIntent>,
    /// Runtime-mode override set by `SetPermissions` at AGENT or SUBTREE scope.
    pub runtime_mode: Option<ScopedMode>,
    /// System wakes (wave wakes, nudges, answers) awaiting the agent's next turn.
    pub system_inbox: Vec<SystemWake>,
    /// The last wake Send minted for this inbox; a new one waits until it is done.
    pub wake_send: Option<String>,
    /// Wake Sends minted since entries were last delivered; keys the next attempt and its backoff.
    pub wake_attempts: u32,
    /// When maintenance may re-arm a released wake; cleared on delivery.
    pub wake_retry_at_ms: Option<i64>,
    /// The spawn's structured `owned_files`, so the first turn's doc hints need no lane lock yet.
    pub owned_files: Vec<String>,
    /// The turn attempt the runner reserved or the provider accepted; cleared by that attempt's settle, a release or an outage close.
    pub active_attempt: Option<ActiveAttempt>,
    /// Durable reason the agent's outbox claims stay pending; cleared only by proof of recovery or an Owner resume.
    pub hold: Option<AgentHold>,
    /// Highest pin generation ever issued to the agent; a re-pin after a released pin never reuses one.
    pub pin_high_water: u64,
    /// Last hold id minted for the agent; every new hold instance, agent or session, takes the next one.
    pub hold_seq: u64,
    /// Hold id minted with the latest `hold`; meaningful only while `hold` is set.
    pub agent_hold_id: u64,
    /// Hold id of each of the agent's sessions in `recovery_hold`, keyed by `session_store::hold_slot`.
    pub session_holds: BTreeMap<String, u64>,
    /// The Owner's requests to recover exactly these session hold instances.
    pub owner_recovery: Vec<OwnerRecovery>,
    /// The daemon instance that reserved the open attempt.
    pub attempt_daemon: Option<AttemptDaemon>,
    /// What the dispatch gate admitted the open attempt under; cleared with that attempt.
    pub attempt_governance: Option<AttemptGovernance>,
    /// Boot's proof that this exact open in-process attempt's runtime died with an earlier daemon instance.
    pub boot_absence: Option<ActiveAttempt>,
    /// The Owner resumed this agent after Stop, and its re-pin was not admitted; its Sends wait for a pin.
    pub awaiting_repin: bool,
    pub pending_fresh_context: bool,
    pub fresh_context_watermark: Option<u64>,
    pub checkout: Option<AgentCheckout>,
    /// Id of the agent owning the shared folder.
    pub checkout_from: Option<String>,
    pub spawn_route: Option<SpawnRoute>,
    pub last_turn_end: Option<TurnEnd>,
    pub terminal_seq: u64,
    pub open_results: Vec<TerminalResult>,
    /// When the agent's last ending was recorded; cleared when `reopen` brings it back.
    pub ended_at_ms: Option<i64>,
}

/// One recorded terminal ending of a non-root agent.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalResult {
    pub seq: u64,
    /// `v1::AgentState` as i32 (`Done`, `Failed` or `Stopped`).
    pub state: i32,
    pub turn_id: String,
    pub turn_generation: u64,
    pub reason: Option<String>,
    pub artifact_id: String,
}

/// How the last settled turn ended; valid only while `turn_id` and `turn_generation` both match the current turn.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEnd {
    pub turn_id: String,
    pub turn_generation: u64,
    pub completed: bool,
    pub reason: Option<String>,
}

/// Deferred spawn routing decision stored while an agent waits for capacity.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnRoute {
    pub pool_hint: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckoutState {
    #[default]
    Provisioning,
    Ready,
    Removing,
    Removed,
    Failed,
}

/// Whose HEAD a worktree starts from.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckoutOrigin {
    #[default]
    ProjectHead,
    Agent(String),
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCheckout {
    pub state: CheckoutState,
    pub origin: CheckoutOrigin,
    pub generation: u64,
    pub path: String,
    pub cwd: String,
    pub bound_root: String,
    pub branch: String,
    /// The branch `base_sha` was read from, fixed when the base is resolved; `None` for a detached `HEAD`.
    pub base_branch: Option<String>,
    pub base_sha: Option<String>,
    pub tip_sha: Option<String>,
    pub adopted: bool,
    pub was_ready: bool,
    /// `(session_process_id, session_gen)` pairs that must be relaunched before use.
    pub stale_sessions: Vec<(String, i64)>,
    pub kept: Option<String>,
    pub error: Option<String>,
}

/// The daemon instance that reserved one attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptDaemon {
    pub intent_key: String,
    pub turn_id: String,
    pub turn_generation: u64,
    pub instance: String,
    /// The delivering adapter's runtime class was InProcess at reservation.
    pub in_process: bool,
}

impl AttemptDaemon {
    pub fn names(&self, attempt: &ActiveAttempt) -> bool {
        self.intent_key == attempt.intent_key
            && self.turn_id == attempt.turn_id
            && self.turn_generation == attempt.turn_generation
    }
}

/// The admitted dispatch facts of one attempt, from which a later daemon checks the turn's model and login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptGovernance {
    pub intent_key: String,
    pub turn_id: String,
    pub turn_generation: u64,
    /// JSON only the harness writes and reads; opaque here, so that an unreadable record never stops the boot.
    pub admitted: String,
    /// The runtime was let to forget output that was still unwritten, so a restart cannot replay all of it.
    pub output_released: bool,
}

impl AttemptGovernance {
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
    Accepted { provider_turn_id: Option<String> },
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
        retry_after_until_ms: Option<i64>,
        resets_at: Option<i64>,
    },
    /// The DB refused the attempt's settle; it is never settled, and only an Owner `ResumeAgent` clears it.
    SettleFailed {
        attempt: ActiveAttempt,
        /// The attempt's usage, never written to `usage_calls`; the Owner resume replays it.
        usage: Vec<crate::usage::UsageSample>,
        /// The transcript tail that was never written.
        truncated_bytes: u64,
        truncated_rows: u32,
    },
    /// The provider rejected the account's login and no other account admits the agent.
    Credential { account: String },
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
    pub transcript_id: String,
    /// The in-flight Send carrying this entry; it leaves the inbox only when that Send's turn starts.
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
    pub structural_revision: u64,
    /// `PlanNode.review_generation` the reviewer was bound at.
    pub review_generation: u64,
    /// Review admitted under this binding; a re-submit on it never consumes another round.
    pub admitted_review_id: Option<String>,
}

impl Default for AgentMeta {
    fn default() -> Self {
        Self {
            mission_id: String::new(),
            turn_id: String::new(),
            turn_generation: 1,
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
            attempt_governance: None,
            boot_absence: None,
            awaiting_repin: false,
            pending_fresh_context: false,
            fresh_context_watermark: None,
            checkout: None,
            checkout_from: None,
            spawn_route: None,
            last_turn_end: None,
            terminal_seq: 0,
            open_results: Vec::new(),
            ended_at_ms: None,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attestation {
    pub head_sha: String,
    pub baseline_id: String,
    pub passed: Option<bool>,
    pub attempt_id: String,
    pub repo_id: String,
    pub evidence_revision: u64,
    pub scope_grant_version: u64,
    pub policy_hash: String,
    pub commands_hash: String,
    pub owner_epoch: u64,
    pub claim_generation: u64,
    pub artifact_ref: Option<String>,
    /// Whole-attempt diffstat written with the settlement; `lane_inspect` reads it.
    pub diffstat: Option<DiffCounts>,
    /// The first 20 non-passing manifest entries of the settled attempt.
    pub failed_entries: Vec<FailedEntry>,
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
    pub running: bool,
    pub repo_id: String,
    pub ownership_version: u64,
    pub attestation: Option<Attestation>,
    /// Review rounds submitted against this node; a fresh reviewer never resets it.
    pub review_rounds: u32,
    /// Lead/Coordinator reason allowing a review round beyond the second.
    pub review_round_override: Option<String>,
    /// Set by FixNow triage: an APPROVE at or after this review generation is required.
    pub rereview_after_generation: Option<u64>,
    /// Review generation of the latest APPROVE.
    pub last_approve_generation: Option<u64>,
    /// `ownership_version` at the latest APPROVE; locks granted after it form the review delta.
    pub approved_ownership_version: Option<u64>,
}

/// Per-node `DesignGate` mirror and `AdoptAgent` record, keyed like `InternalState::nodes`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDesignAdoption {
    /// Mirror of the node's latest `design_approvals` row, written in the same tx as the row.
    pub design_bound: Option<DesignBinding>,
    pub adopted_at_sha: Option<String>,
    /// The agent that adopted the node; `adopted_at_sha` is valid only while it still owns the node.
    pub adopted_by: Option<String>,
    /// Paths already dirty in a shared workspace at adoption; empty when the workspace is private.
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
    pub retry_after_until_ms: Option<i64>,
    pub outage_since_ms: Option<i64>,
    pub in_flight_reservations: u32,
    /// The one resolved Local /v1 endpoint: an enabled source's `--route-endpoint` flag, else its own keyless address; written only by the account sync and the boot reconcile.
    pub endpoint: Option<AccountEndpoint>,
    /// Bumped whenever a hold is recorded for the account; a probe result carrying an older epoch is stale.
    pub probe_epoch: u64,
    /// Native codex thread id to the cumulative token total already counted for it; one u64 per thread per account, pruned when sessions retire (L4b follow-up).
    pub codex_thread_totals: BTreeMap<String, u64>,
    /// What the account last listed; read it through [`Self::known_models`].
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
    /// Model key to the reasoning efforts it advertises; a model without any has no entry.
    pub efforts: BTreeMap<String, Vec<String>>,
    /// The list was cut short, so a model missing from it may still be served.
    pub partial: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountEndpoint {
    pub url: String,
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

/// PID-namespace init processes recorded for a lease's holder sessions at grant time.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HeldSandboxes {
    #[default]
    Pending,
    Known(Vec<SandboxInit>),
    Incomplete,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxInit {
    /// Admitted session identity (`cgroup::member_key`).
    pub session: String,
    pub pid: u32,
    pub start_identity: String,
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
    pub granted_revision: u64,
    /// The `leases` directory the scope was made in; `None` (never made, or a name collision) is never joined,
    /// killed or ENOENT proof.
    pub parent: Option<ScopeParent>,
    /// `resume_attempt_id`s authorized to join, not yet recorded as processes.
    pub reservations: BTreeSet<String>,
    /// Exact admitted identities `<pid>:<start_identity>` (see `cgroup::member_key`); a ref alone is reusable.
    pub members: BTreeSet<String>,
    /// Agents behind the holder when the lease was granted.
    pub granted_agents: Vec<String>,
    /// True once ownership moved to another agent after the grant.
    pub moved: bool,
    pub sandboxes: HeldSandboxes,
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
    pub checkpoint: Option<MissionCheckpoint>,
    /// Mission-scope `v1::RuntimeMode`, validated at create and updated by `SetPermissions`.
    pub runtime_mode: Option<i32>,
    /// Mission-scope `v1::InteractionMode`, validated and persisted at create.
    pub interaction_mode: Option<i32>,
    pub auto_title_reserved: bool,
    pub auto_title_pending: Option<PendingAutoTitle>,
    pub title_revision: u64,
    pub target_folders: Vec<String>,
    pub plan_revision: u64,
    /// Mission-scope worktree isolation policy (`v1::WorktreePolicy` as i32); `None` means shared.
    pub worktree_policy: Option<i32>,
    /// Mission revision at which a person last started work.
    pub work_revision: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSpecMeta {
    pub spec: Option<String>,
    pub summary: Option<String>,
    pub repo_id: String,
    pub planned_owned_files: Vec<String>,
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

/// Host-only scheduler, plan and federation state; a commit rewrites only the `state_snapshots` rows of changed entries.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalState {
    pub seeded_atlas: bool,
    pub sequence: u64,
    pub agent_ordinal: u64,
    pub agents: BTreeMap<String, AgentMeta>,
    pub nodes: NodeMetaTable,
    pub node_design_adoption: BTreeMap<String, NodeDesignAdoption>,
    pub accounts: BTreeMap<String, AccountMeta>,
    pub missions: BTreeMap<String, MissionMeta>,
    pub review_slots: BTreeMap<String, u32>,
    pub policy_active_ordinal: BTreeMap<String, u64>,
    pub resources: BTreeMap<String, ResourceMeta>,
    pub staged_bindings: BTreeMap<String, StagedBinding>,
    /// Device ID to the SHA-256 hex digest of its paired credential.
    pub device_credentials: BTreeMap<String, String>,
    /// Unresolved remote inference reservations keyed by their reservation intent key.
    pub inference_reservations: BTreeMap<String, InferenceReservation>,
    /// Handoff ID to the destination acknowledgment of one exact preparation.
    pub transfer_acknowledgments: BTreeMap<String, TransferAck>,
    /// Claimed agent outbox intents fenced as uncertain after recovery reconciliation.
    pub uncertain_outbox_intents: BTreeMap<String, String>,
    pub removed_watcher_missions: BTreeMap<String, String>,
    pub removed_watcher_targets: BTreeMap<String, RemovedWatcherTarget>,
    /// Wave id to host-only barrier state; retired ids are never reused.
    pub wave_meta: BTreeMap<String, WaveMeta>,
    /// Lease id to its cgroup scope.
    pub lease_scopes: BTreeMap<String, LeaseScope>,
    /// The `--route-endpoint` flags as of this boot, keyed by account; read only to resolve `AccountMeta::endpoint` and to check an added account.
    pub route_endpoints: BTreeMap<String, AccountEndpoint>,
    pub queued_send_meta: BTreeMap<String, QueuedSendMeta>,
    pub node_specs: BTreeMap<String, NodeSpecMeta>,
    /// Lane id to its linked PR ids as far as their order is known, last link last; only lanes with several PRs have an entry.
    pub lane_pr_order: BTreeMap<String, Vec<String>>,
    /// Mirror of the pipelining tables, loaded by `load_state`; never part of the JSON snapshot.
    #[serde(skip)]
    pub pipelining: std::sync::Arc<crate::pipelining::PipeliningState>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedCitation {
    pub id: String,
    pub source_item_id: String,
    pub quoted_text: String,
    pub comment: String,
    pub start_offset: u32,
    pub end_offset: u32,
    pub prefix: String,
    pub suffix: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedSendMeta {
    pub citations: Vec<QueuedCitation>,
    pub fresh_context: bool,
    pub attachments: Vec<Vec<u8>>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedWatcherTarget {
    pub root_id: String,
    pub rule_id: String,
    /// Watcher cursor generation at removal; notifications at other generations are stale.
    pub generation: u64,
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
    /// `(agent_id, terminal_seq)` pairs consumed when this wave's barrier fired.
    pub consumed_results: Vec<(String, u64)>,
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
