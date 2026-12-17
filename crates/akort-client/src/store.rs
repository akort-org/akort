use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use tokio::sync::{Notify, mpsc, watch};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::client::{
    AkortClient, ArtifactStream, Inbound, Rpc, fetch_artifact_request,
    get_model_approval_policy_request, get_update_status_request, list_account_sources_request,
    list_import_items_request, list_review_guide_request, list_tab_bindings_request,
    list_thread_read_grants_request, list_transcript_bounded_request,
};
use crate::command::Command;
use crate::outbox::{
    AppliedCursor, DeviceScope, DeviceStorage, LocalBatch, MemoryDeviceStorage, PendingIntent,
};
use crate::sync::{Collection, InterestSpec, InterestStatus, InterestTable, SyncAction};
use crate::v1::event::Change;
use crate::{ClientError, staging, v1};

const OUTBOUND_CAPACITY: usize = 1024;
const ROUTE_EVENT_RESIDENCY: usize = 1000;
const SEEN_EVENT_IDS: usize = 4096;
const MAX_STAGE_CHUNK: usize = 512 * 1024;
/// Largest compaction selection sent inline; anything bigger is staged as a sealed manifest.
pub const INLINE_COMPACT_SELECTION: usize = 512;
const RESUME_GROUP: usize = 100;
const MAX_BACKOFF_MS: u64 = 30_000;

/// Transport health of the one environment stream; cached views stay readable while reconnecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    Idle,
    Connecting,
    Live,
    Reconnecting {
        attempt: u32,
    },
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingPhase {
    Sending,
    Accepted,
    Unknown,
}

/// Local, tentative view of an outstanding intent; never an invented approval, pin switch or landing.
#[derive(Debug, Clone, PartialEq)]
pub enum PendingPreview {
    None,
    Queue {
        thread_id: String,
        text: String,
    },
    QueueEdit {
        item_id: String,
        held: Option<bool>,
        removed: bool,
        text: Option<String>,
        before_id: Option<Option<String>>,
    },
    Triage {
        finding_id: String,
        disposition: v1::TriageDisposition,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingCommand {
    pub client_request_id: String,
    pub method: &'static str,
    pub target: Option<v1::Target>,
    pub phase: PendingPhase,
    pub preview: PendingPreview,
}

/// One row of a thread's visible queue: confirmed items with tentative edits, then tentative appends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub item_id: String,
    pub order_key: String,
    pub held: bool,
    pub tentative: bool,
    pub text: Option<String>,
    pub revision: u64,
}

/// The confirmed `RecoveryBatch` projection behind **Connection restored · N leads paused — [Resume all]**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryBanner {
    pub recovery_id: String,
    pub unresolved_count: u64,
    pub total_leads: u64,
}

/// Queue edits a surface can request; the server alone advances one eligible item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueEdit {
    Replace(String),
    SetHeld(bool),
    Remove,
    MoveBefore(Option<String>),
}

#[derive(Debug, Clone)]
pub struct AgentRouteState<'a> {
    pub pin: Option<&'a v1::Pin>,
    pub latest_event: Option<&'a v1::RouteEvent>,
    pub account: Option<&'a v1::Account>,
    pub quotas: Vec<&'a v1::QuotaWindow>,
    pub effective_policy: Option<&'a v1::FallbackPolicy>,
    pub can_failback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsYouSource<'a> {
    pub mission_id: Option<&'a str>,
    pub mission_title: Option<&'a str>,
    pub agent_title: Option<&'a str>,
    pub agent_role: Option<&'a str>,
}

/// Transparent token/cost counterfactual and planning efficiency metrics derived from snapshot state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DelegationEfficiency {
    pub actual_total_tokens: u64,
    pub actual_input_tokens: u64,
    pub actual_cached_tokens: u64,
    pub actual_cost_micros: u64,
    pub has_cost_data: bool,
    pub priced_sample_count: usize,
    pub total_sample_count: usize,
    pub all_samples_priced: bool,
    pub usage_pages_complete: bool,
    pub active_agent_count: usize,
    pub estimated_single_thread_tokens: u64,
    pub estimated_single_thread_cost_micros: u64,
    pub input_token_savings_pct: u8,
    pub planned_lane_count: usize,
    pub planned_reviewed_count: usize,
    pub planned_first_pass_count: usize,
    pub planned_first_pass_pct: u8,
    pub planned_avg_rounds_tenths: u16,
    pub adhoc_lane_count: usize,
    pub adhoc_reviewed_count: usize,
    pub adhoc_first_pass_count: usize,
    pub adhoc_first_pass_pct: u8,
    pub adhoc_avg_rounds_tenths: u16,
    pub resolved_spec_decisions: usize,
    pub open_spec_decisions: usize,
    pub precode_spec_catches: usize,
    pub delta_review_saves: usize,
    pub file_lock_collisions: usize,
}

const LONG_CONTEXT_CLIFF_TOKENS: u128 = 200_000;

/// Immutable projection published after every applied change; unchanged collections share their `Arc`.
#[derive(Debug, Clone, Default)]
pub struct StoreSnapshot {
    pub revision: u64,
    pub environment_id: String,
    pub connection: ConnectionState,
    pub interests: Arc<Vec<InterestStatus>>,
    pub missions: Arc<BTreeMap<String, v1::Mission>>,
    pub agents: Arc<BTreeMap<String, v1::Agent>>,
    pub waves: Arc<BTreeMap<String, v1::Wave>>,
    pub queue: Arc<BTreeMap<String, v1::QueueItem>>,
    pub transcript: Arc<BTreeMap<String, v1::TranscriptItem>>,
    pub requests: Arc<BTreeMap<String, v1::OwnerRequest>>,
    pub plan_nodes: Arc<BTreeMap<String, v1::PlanNode>>,
    pub plan_edges: Arc<BTreeMap<String, v1::Edge>>,
    pub findings: Arc<BTreeMap<String, v1::Finding>>,
    pub lane_gates: Arc<BTreeMap<String, v1::LaneGate>>,
    pub roi_summaries: Arc<BTreeMap<String, v1::MissionRoiSummary>>,
    pub file_locks: Arc<BTreeMap<String, v1::FileLock>>,
    pub prs: Arc<BTreeMap<String, v1::PullRequest>>,
    pub pins: Arc<BTreeMap<String, v1::Pin>>,
    pub accounts: Arc<BTreeMap<String, v1::Account>>,
    pub quotas: Arc<BTreeMap<String, v1::QuotaWindow>>,
    pub harnesses: Arc<BTreeMap<String, v1::Harness>>,
    pub models: Arc<BTreeMap<String, v1::Model>>,
    pub pools: Arc<BTreeMap<String, v1::Pool>>,
    pub route_events: Arc<BTreeMap<String, v1::RouteEvent>>,
    pub policies: Arc<BTreeMap<String, v1::FallbackPolicy>>,
    pub usage_samples: Arc<BTreeMap<String, v1::UsageSample>>,
    pub usage_pages_complete: bool,
    pub environments: Arc<BTreeMap<String, v1::Environment>>,
    pub connection_routes: Arc<BTreeMap<String, v1::ConnectionRoute>>,
    pub recovery_batches: Arc<BTreeMap<String, v1::RecoveryBatch>>,
    pub recovery_leads: Arc<BTreeMap<(String, String), v1::RecoveryLeadEntry>>,
    pub recovery_outcomes: Arc<BTreeMap<(String, String), v1::RecoveryLeadOutcome>>,
    pub dismissed_recoveries: Arc<BTreeSet<String>>,
    pub receipts: Arc<BTreeMap<String, v1::Receipt>>,
    pub pending: Arc<BTreeMap<String, PendingCommand>>,
    pub drafts: Arc<BTreeMap<String, String>>,
    pub stale: Arc<BTreeSet<String>>,
    pub account_sources: Arc<BTreeMap<String, v1::AccountSource>>,
    pub model_approval_policies: Arc<BTreeMap<(String, String), v1::ModelApprovalPolicy>>,
    pub tab_bindings: Arc<BTreeMap<String, v1::BrowserTabBinding>>,
    pub thread_read_grants: Arc<BTreeMap<String, v1::ThreadReadGrant>>,
    pub plan_adoptions: Arc<BTreeMap<String, v1::PlanAdoption>>,
    pub design_gates: Arc<BTreeMap<String, v1::DesignGate>>,
    /// Lightweight design metadata only; design bytes are fetched out of band and never cached here.
    pub design_artifacts: Arc<BTreeMap<String, v1::DesignArtifact>>,
    pub update_status: Option<Arc<v1::UpdateStatus>>,
    pub import_manifests: Arc<BTreeMap<String, v1::ImportManifest>>,
    pub import_items: Arc<BTreeMap<String, v1::ImportItem>>,
    pub pr_guides: Arc<BTreeMap<String, v1::GuideEntry>>,
    /// Peer rows refused by a Wave 4 validator or byte budget; the stream keeps flowing.
    pub rejected_malformed_events: u64,
}

/// Join of one account source with its runtime account, cooldown state and quota windows.
#[derive(Debug, Clone)]
pub struct AccountSourceStatus<'a> {
    pub source: &'a v1::AccountSource,
    pub account: Option<&'a v1::Account>,
    pub in_cooldown: bool,
    pub window_5h: Option<&'a v1::QuotaWindow>,
    pub window_7d: Option<&'a v1::QuotaWindow>,
    pub quotas: Vec<&'a v1::QuotaWindow>,
}

/// What an open owner request asks for, from its body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedsYouKind {
    ModelApproval,
    BrowserOrigin,
    Decision,
    Approval,
    Escalation,
    Grant,
    FailedCi,
    Other,
}

pub const MAX_ACCOUNT_SOURCES: usize = 256;
pub const MAX_ACCOUNT_SOURCE_ROW_BYTES: usize = 8 * 1024;
pub const MAX_MODEL_APPROVAL_POLICIES: usize = 256;
pub const MAX_MODEL_APPROVAL_POLICY_ROW_BYTES: usize = 1024;
pub const MAX_TAB_BINDINGS: usize = 256;
pub const MAX_TAB_BINDING_ROW_BYTES: usize = 2 * 1024;
pub const MAX_THREAD_READ_GRANTS: usize = 1024;
pub const MAX_THREAD_READ_GRANT_ROW_BYTES: usize = 2 * 1024;
pub const MAX_PLAN_ADOPTIONS: usize = 512;
pub const MAX_PLAN_ADOPTION_ROW_BYTES: usize = 1024;
pub const MAX_DESIGN_GATES: usize = 512;
pub const MAX_DESIGN_GATE_ROW_BYTES: usize = 4 * 1024;
pub const MAX_DESIGN_ARTIFACTS: usize = 512;
pub const MAX_DESIGN_ARTIFACT_ROW_BYTES: usize = 2 * 1024;
pub const MAX_UPDATE_STATUS_ROW_BYTES: usize = 16 * 1024;
pub const MAX_IMPORT_MANIFESTS: usize = 256;
pub const MAX_IMPORT_MANIFEST_ROW_BYTES: usize = 1024;
pub const MAX_IMPORT_ITEMS: usize = 4096;
pub const MAX_IMPORT_ITEM_ROW_BYTES: usize = 2 * 1024;
pub const MAX_PR_GUIDE_ENTRIES: usize = 2048;
/// Covers a full `RedBeforeGreen` witness (4K command, 64K test ids, 4K excerpts, SHAs/digests) plus title, summary and quote.
pub const MAX_PR_GUIDE_ENTRY_ROW_BYTES: usize = 84 * 1024;

fn ref_bytes(r: &Option<v1::Ref>) -> usize {
    r.as_ref()
        .map_or(0, |r| r.kind.len() + r.id.len() + r.environment_id.len())
}

fn opt_bytes(s: &Option<String>) -> usize {
    s.as_deref().map_or(0, str::len)
}

fn target_bytes(t: &Option<v1::Target>) -> usize {
    t.as_ref().map_or(0, |t| {
        t.environment_id.len()
            + opt_bytes(&t.project_id)
            + opt_bytes(&t.mission_id)
            + opt_bytes(&t.node_id)
            + opt_bytes(&t.thread_id)
            + opt_bytes(&t.turn_id)
            + opt_bytes(&t.entity_id)
    })
}

pub fn estimate_account_source_row_bytes(source: &v1::AccountSource) -> usize {
    std::mem::size_of::<v1::AccountSource>()
        + ref_bytes(&source.r#ref)
        + source.harness_key.len()
        + source.label.len()
        + opt_bytes(&source.base_url)
        + opt_bytes(&source.secret_ref)
        + source.upstream_identity.len()
        + opt_bytes(&source.home_path)
}

pub fn estimate_model_approval_policy_row_bytes(policy: &v1::ModelApprovalPolicy) -> usize {
    std::mem::size_of::<v1::ModelApprovalPolicy>() + policy.role_key.len() + policy.model_key.len()
}

pub fn estimate_tab_binding_row_bytes(binding: &v1::BrowserTabBinding) -> usize {
    std::mem::size_of::<v1::BrowserTabBinding>()
        + ref_bytes(&binding.r#ref)
        + binding.actor_id.len()
        + binding.mission_id.len()
        + binding.profile_id.len()
        + binding.tab_id.len()
        + binding.frame_id.len()
        + binding.document_id.len()
        + binding.origin.len()
}

pub fn estimate_thread_read_grant_row_bytes(grant: &v1::ThreadReadGrant) -> usize {
    std::mem::size_of::<v1::ThreadReadGrant>()
        + ref_bytes(&grant.r#ref)
        + grant.thread_id.len()
        + grant.grantee_id.len()
        + grant.granted_by.len()
        + grant.mission_id.len()
        + opt_bytes(&grant.revoked_by)
}

pub fn estimate_plan_adoption_row_bytes(adoption: &v1::PlanAdoption) -> usize {
    std::mem::size_of::<v1::PlanAdoption>()
        + adoption.agent_id.len()
        + adoption.node_id.len()
        + adoption.adopted_at_sha.len()
        + ref_bytes(&adoption.dirty_snapshot_ref)
}

fn design_artifact_heap_bytes(artifact: &v1::DesignArtifact) -> usize {
    use v1::design_artifact::Source;
    let source = match &artifact.source {
        Some(Source::Path(s) | Source::ExternalRef(s)) => s.len(),
        None => 0,
    };
    ref_bytes(&artifact.r#ref)
        + artifact.plan_id.len()
        + artifact.node_id.len()
        + source
        + artifact.content_digest.len()
}

pub fn estimate_design_artifact_row_bytes(artifact: &v1::DesignArtifact) -> usize {
    std::mem::size_of::<v1::DesignArtifact>() + design_artifact_heap_bytes(artifact)
}

pub fn estimate_design_gate_row_bytes(gate: &v1::DesignGate) -> usize {
    std::mem::size_of::<v1::DesignGate>()
        + target_bytes(&gate.target)
        + gate.artifact.as_ref().map_or(0, design_artifact_heap_bytes)
        + opt_bytes(&gate.decided_by)
        + opt_bytes(&gate.reason)
}

pub fn estimate_update_status_row_bytes(status: &v1::UpdateStatus) -> usize {
    let candidate = |c: &Option<v1::UpdateCandidate>| {
        c.as_ref().map_or(0, |c| {
            c.version.len()
                + c.source_sha.len()
                + c.target.len()
                + c.sha256.len()
                + c.changelog.len()
                + c.url.len()
        })
    };
    std::mem::size_of::<v1::UpdateStatus>()
        + status.current_version.len()
        + status.current_source_sha.len()
        + status
            .policy
            .as_ref()
            .map_or(0, |p| opt_bytes(&p.manifest_url))
        + candidate(&status.available)
        + candidate(&status.staged)
        + opt_bytes(&status.last_error)
        + opt_bytes(&status.active_update_id)
}

pub fn estimate_import_manifest_row_bytes(manifest: &v1::ImportManifest) -> usize {
    std::mem::size_of::<v1::ImportManifest>()
        + ref_bytes(&manifest.r#ref)
        + ref_bytes(&manifest.source_ref)
}

pub fn estimate_import_item_row_bytes(item: &v1::ImportItem) -> usize {
    std::mem::size_of::<v1::ImportItem>()
        + ref_bytes(&item.r#ref)
        + item.manifest_id.len()
        + item.source_path.len()
        + ref_bytes(&item.copy_ref)
}

pub fn estimate_pr_guide_entry_row_bytes(entry: &v1::GuideEntry) -> usize {
    let quote = entry.quote.as_ref().map_or(0, |q| {
        q.repo_id.len() + q.sha.len() + q.path.len() + ref_bytes(&q.excerpt_ref)
    });
    let witness = entry.red_before_green.as_ref().map_or(0, |w| {
        w.test_command.len()
            + w.test_ids.iter().map(String::len).sum::<usize>()
            + w.red_at_sha.len()
            + w.red_output_digest.len()
            + w.red_excerpt.len()
            + w.green_at_sha.len()
            + w.green_output_digest.len()
            + w.green_excerpt.len()
    });
    std::mem::size_of::<v1::GuideEntry>()
        + ref_bytes(&entry.r#ref)
        + entry.pr_id.len()
        + entry.title.len()
        + entry.summary.len()
        + quote
        + witness
}

fn require_text(field: &'static str, value: &str) -> Result<(), ClientError> {
    if value.trim().is_empty() {
        return Err(ClientError::InvalidArgument(format!("{field} is required")));
    }
    Ok(())
}

fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// A Wave 4 SQL-backed row: its map key, revision, residency cap, byte budget and wire validator.
trait BoundedRow: Clone + PartialEq {
    type Key: Ord + Clone;
    const KIND: &'static str;
    const MAX_ROWS: usize;
    const MAX_ROW_BYTES: usize;
    fn row_key(&self) -> Option<Self::Key>;
    fn row_revision(&self) -> u64;
    fn row_bytes(&self) -> usize;
    fn validate_row(&self) -> Result<(), ClientError>;
}

impl BoundedRow for v1::AccountSource {
    type Key = String;
    const KIND: &'static str = "account_source";
    const MAX_ROWS: usize = MAX_ACCOUNT_SOURCES;
    const MAX_ROW_BYTES: usize = MAX_ACCOUNT_SOURCE_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        match non_empty(rid(&self.r#ref)) {
            Some(id) => Some(id.to_owned()),
            None if self.harness_key.is_empty() && self.upstream_identity.is_empty() => None,
            None => Some(format!("{}:{}", self.harness_key, self.upstream_identity)),
        }
    }
    fn row_revision(&self) -> u64 {
        self.generation.max(rrev(&self.r#ref))
    }
    fn row_bytes(&self) -> usize {
        estimate_account_source_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        Ok(akort_proto::validate_account_source(self)?)
    }
}

impl BoundedRow for v1::ModelApprovalPolicy {
    type Key = (String, String);
    const KIND: &'static str = "model_approval_policy";
    const MAX_ROWS: usize = MAX_MODEL_APPROVAL_POLICIES;
    const MAX_ROW_BYTES: usize = MAX_MODEL_APPROVAL_POLICY_ROW_BYTES;
    fn row_key(&self) -> Option<(String, String)> {
        (!self.role_key.is_empty() && !self.model_key.is_empty())
            .then(|| (self.role_key.clone(), self.model_key.clone()))
    }
    fn row_revision(&self) -> u64 {
        self.policy_revision
    }
    fn row_bytes(&self) -> usize {
        estimate_model_approval_policy_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        Ok(akort_proto::validate_model_approval_policy(self)?)
    }
}

impl BoundedRow for v1::BrowserTabBinding {
    type Key = String;
    const KIND: &'static str = "tab_binding";
    const MAX_ROWS: usize = MAX_TAB_BINDINGS;
    const MAX_ROW_BYTES: usize = MAX_TAB_BINDING_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_tab_binding_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        Ok(akort_proto::validate_bind_tab(&v1::BindTabRequest {
            meta: None,
            binding: Some(self.clone()),
        })?)
    }
}

impl BoundedRow for v1::ThreadReadGrant {
    type Key = String;
    const KIND: &'static str = "thread_read_grant";
    const MAX_ROWS: usize = MAX_THREAD_READ_GRANTS;
    const MAX_ROW_BYTES: usize = MAX_THREAD_READ_GRANT_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_thread_read_grant_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        require_text("thread_id", &self.thread_id)?;
        require_text("grantee_id", &self.grantee_id)
    }
}

impl BoundedRow for v1::PlanAdoption {
    type Key = String;
    const KIND: &'static str = "plan_adoption";
    const MAX_ROWS: usize = MAX_PLAN_ADOPTIONS;
    const MAX_ROW_BYTES: usize = MAX_PLAN_ADOPTION_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(&self.node_id).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        0
    }
    fn row_bytes(&self) -> usize {
        estimate_plan_adoption_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        require_text("node_id", &self.node_id)?;
        require_text("agent_id", &self.agent_id)?;
        if !self.adopted_at_sha.is_empty() {
            akort_proto::validate_git_sha("adopted_at_sha", &self.adopted_at_sha)?;
        }
        Ok(())
    }
}

impl BoundedRow for v1::DesignArtifact {
    type Key = String;
    const KIND: &'static str = "design_artifact";
    const MAX_ROWS: usize = MAX_DESIGN_ARTIFACTS;
    const MAX_ROW_BYTES: usize = MAX_DESIGN_ARTIFACT_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        self.revision.max(rrev(&self.r#ref))
    }
    fn row_bytes(&self) -> usize {
        estimate_design_artifact_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        if !self.content_digest.is_empty() {
            akort_proto::validate_sha256("content_digest", &self.content_digest)?;
        }
        if let Some(v1::design_artifact::Source::Path(path)) = &self.source
            && !path.ends_with(akort_proto::DESIGN_FILE_SUFFIX)
        {
            return Err(ClientError::InvalidArgument(format!(
                "design path must end in {}",
                akort_proto::DESIGN_FILE_SUFFIX
            )));
        }
        Ok(())
    }
}

impl BoundedRow for v1::DesignGate {
    type Key = String;
    const KIND: &'static str = "design_gate";
    const MAX_ROWS: usize = MAX_DESIGN_GATES;
    const MAX_ROW_BYTES: usize = MAX_DESIGN_GATE_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        let target = self.target.as_ref();
        target
            .and_then(|t| t.entity_id.as_deref())
            .and_then(non_empty)
            .or_else(|| {
                target
                    .and_then(|t| t.node_id.as_deref())
                    .and_then(non_empty)
            })
            .or_else(|| self.artifact.as_ref().and_then(|a| non_empty(&a.node_id)))
            .map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        0
    }
    fn row_bytes(&self) -> usize {
        estimate_design_gate_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        if let Some(reason) = self.reason.as_deref()
            && reason.len() > akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES
        {
            return Err(ClientError::InvalidArgument(format!(
                "design gate reason longer than {} bytes",
                akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES
            )));
        }
        self.artifact.as_ref().map_or(Ok(()), check_row)
    }
}

impl BoundedRow for v1::ImportManifest {
    type Key = String;
    const KIND: &'static str = "import_manifest";
    const MAX_ROWS: usize = MAX_IMPORT_MANIFESTS;
    const MAX_ROW_BYTES: usize = MAX_IMPORT_MANIFEST_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_import_manifest_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        Ok(())
    }
}

impl BoundedRow for v1::ImportItem {
    type Key = String;
    const KIND: &'static str = "import_item";
    const MAX_ROWS: usize = MAX_IMPORT_ITEMS;
    const MAX_ROW_BYTES: usize = MAX_IMPORT_ITEM_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_import_item_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        Ok(())
    }
}

impl BoundedRow for v1::GuideEntry {
    type Key = String;
    const KIND: &'static str = "guide_entry";
    const MAX_ROWS: usize = MAX_PR_GUIDE_ENTRIES;
    const MAX_ROW_BYTES: usize = MAX_PR_GUIDE_ENTRY_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_pr_guide_entry_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        self.red_before_green
            .as_ref()
            .map_or(Ok(()), |w| Ok(akort_proto::validate_red_before_green(w)?))
    }
}

/// The one admission check for a Wave 4 row: wire validator, then in-memory byte budget.
fn check_row<T: BoundedRow>(row: &T) -> Result<(), ClientError> {
    row.validate_row()?;
    let bytes = row.row_bytes();
    if bytes > T::MAX_ROW_BYTES {
        return Err(ClientError::InvalidArgument(format!(
            "{} row is {bytes} bytes; maximum is {}",
            T::KIND,
            T::MAX_ROW_BYTES
        )));
    }
    Ok(())
}

fn insert_capped<T: BoundedRow>(rows: &mut BTreeMap<T::Key, T>, key: T::Key, row: T) {
    if !rows.contains_key(&key) {
        while rows.len() >= T::MAX_ROWS {
            rows.pop_first();
        }
    }
    rows.insert(key, row);
}

/// Inserts an admitted row; keyless, stale and unchanged rows leave the shared `Arc` untouched.
fn upsert_admitted<T: BoundedRow>(map: &mut Arc<BTreeMap<T::Key, T>>, row: T) {
    let Some(key) = row.row_key() else { return };
    match map.get(&key) {
        Some(current) if current.row_revision() > row.row_revision() || *current == row => return,
        _ => {}
    }
    insert_capped(Arc::make_mut(map), key, row);
}

fn upsert_bounded<T: BoundedRow>(
    map: &mut Arc<BTreeMap<T::Key, T>>,
    row: T,
) -> Result<(), ClientError> {
    check_row(&row)?;
    upsert_admitted(map, row);
    Ok(())
}

fn collect_rows<T: BoundedRow>(rows: Vec<T>) -> BTreeMap<T::Key, T> {
    let mut next: BTreeMap<T::Key, T> = BTreeMap::new();
    for row in rows {
        let Some(key) = row.row_key() else { continue };
        if next
            .get(&key)
            .is_some_and(|current| current.row_revision() > row.row_revision())
        {
            continue;
        }
        insert_capped(&mut next, key, row);
    }
    next
}

/// Installs an authoritative, already-admitted listing so rows the server dropped do not linger.
fn replace_admitted<T: BoundedRow>(map: &mut Arc<BTreeMap<T::Key, T>>, rows: Vec<T>) {
    let next = collect_rows(rows);
    if **map != next {
        *map = Arc::new(next);
    }
}

/// Replaces only the rows matching `in_subset` (one manifest's items, one PR's guide).
fn replace_subset_admitted<T: BoundedRow>(
    map: &mut Arc<BTreeMap<T::Key, T>>,
    in_subset: impl Fn(&T) -> bool,
    rows: Vec<T>,
) {
    let next = collect_rows(rows);
    let unchanged = map.values().filter(|row| in_subset(row)).count() == next.len()
        && next.iter().all(|(key, row)| map.get(key) == Some(row));
    if unchanged {
        return;
    }
    let rows = Arc::make_mut(map);
    rows.retain(|_, row| !in_subset(row));
    for (key, row) in next {
        insert_capped(rows, key, row);
    }
}

type RowMap<T> = Arc<BTreeMap<<T as BoundedRow>::Key, T>>;
type SelectRows<T> = fn(&mut StoreSnapshot) -> &mut RowMap<T>;

fn install_rows<T: BoundedRow>(map: &mut Arc<BTreeMap<T::Key, T>>, rows: Vec<T>, replace: bool) {
    if replace {
        replace_admitted(map, rows);
    } else {
        for row in rows {
            upsert_admitted(map, row);
        }
    }
}

/// Drops rows that fail admission, counting each one, and returns the rest.
fn admit_rows<T: BoundedRow>(rows: Vec<T>, rejected: &mut u64) -> Vec<T> {
    let mut admitted = Vec::with_capacity(rows.len());
    for row in rows {
        if check_row(&row).is_ok() {
            admitted.push(row);
        } else {
            *rejected = rejected.saturating_add(1);
        }
    }
    admitted
}

fn page_complete(page: &Option<v1::PageInfo>) -> bool {
    page.as_ref().is_none_or(|p| !p.has_more)
}

/// Treats a peer that does not expose an optional Wave 4 read yet as "nothing to hydrate".
fn optional<T>(result: Result<T, ClientError>) -> Result<Option<T>, ClientError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ClientError::IncompatibleProtocol(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_5h_window(key: &str) -> bool {
    ["5h", "five_hour", "5_hour"]
        .iter()
        .any(|k| key.eq_ignore_ascii_case(k))
}

fn is_7d_window(key: &str) -> bool {
    ["7d", "seven_day", "7_day", "weekly"]
        .iter()
        .any(|k| key.eq_ignore_ascii_case(k))
}

fn remove_row<K: Ord + Clone + std::borrow::Borrow<Q>, Q: Ord + ?Sized, T: Clone>(
    map: &mut Arc<BTreeMap<K, T>>,
    id: &Q,
) {
    if map.contains_key(id) {
        Arc::make_mut(map).remove(id);
    }
}

fn rid(r: &Option<v1::Ref>) -> &str {
    r.as_ref().map_or("", |r| r.id.as_str())
}

fn rrev(r: &Option<v1::Ref>) -> u64 {
    r.as_ref().map_or(0, |r| r.revision)
}

fn upsert<T: Clone>(
    map: &mut Arc<BTreeMap<String, T>>,
    id: &str,
    revision: u64,
    item: T,
    rev_of: impl Fn(&T) -> u64,
) {
    if id.is_empty() {
        return;
    }
    if map
        .get(id)
        .is_some_and(|current| rev_of(current) > revision)
    {
        return;
    }
    Arc::make_mut(map).insert(id.to_owned(), item);
}

impl StoreSnapshot {
    /// The banner, driven solely by the confirmed `RecoveryBatch.unresolved_count`.
    pub fn recovery_banner(&self) -> Option<RecoveryBanner> {
        self.recovery_batches
            .values()
            .filter(|b| {
                b.unresolved_count > 0 && !self.dismissed_recoveries.contains(&b.recovery_id)
            })
            .max_by(|a, b| {
                let at = |x: &v1::RecoveryBatch| x.created_at.as_ref().map_or(0, |t| t.seconds);
                at(a)
                    .cmp(&at(b))
                    .then_with(|| a.recovery_id.cmp(&b.recovery_id))
            })
            .map(|b| RecoveryBanner {
                recovery_id: b.recovery_id.clone(),
                unresolved_count: b.unresolved_count,
                total_leads: b.total_leads,
            })
    }

    pub fn interest(&self, interest_id: &str) -> Option<&InterestStatus> {
        self.interests.iter().find(|i| i.interest_id == interest_id)
    }

    /// Unresolved owner requests ordered by blocking priority, age and stable source ID.
    pub fn open_requests(&self) -> Vec<&v1::OwnerRequest> {
        let mut open: Vec<&v1::OwnerRequest> = self
            .requests
            .values()
            .filter(|r| r.resolution.is_none())
            .collect();
        open.sort_by(|a, b| {
            let at = |r: &v1::OwnerRequest| r.created_at.as_ref().map_or(0, |t| t.seconds);
            b.blocking
                .cmp(&a.blocking)
                .then_with(|| at(a).cmp(&at(b)))
                .then_with(|| a.source_id.cmp(&b.source_id))
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        open
    }

    pub fn agent_by_thread(&self, thread_id: &str) -> Option<&v1::Agent> {
        self.agents.values().find(|a| a.thread_id == thread_id)
    }

    fn agent_mission_entry(&self, agent_id: &str) -> Option<(&str, &v1::Mission)> {
        let mut cursor = agent_id;
        for _ in 0..=self.agents.len() {
            let agent = self.agents.get(cursor)?;
            match agent.parent_id.as_deref().filter(|p| !p.is_empty()) {
                Some(parent) => cursor = parent,
                None => {
                    return self
                        .missions
                        .iter()
                        .find(|(_, m)| m.root_id == cursor)
                        .map(|(id, m)| (id.as_str(), m));
                }
            }
        }
        None
    }

    pub fn agent_mission(&self, agent_id: &str) -> Option<String> {
        self.agent_mission_entry(agent_id)
            .map(|(id, _)| id.to_owned())
    }

    pub fn thread_transcript(&self, thread_id: &str) -> Vec<&v1::TranscriptItem> {
        let mut items: Vec<&v1::TranscriptItem> = self
            .transcript
            .values()
            .filter(|t| t.thread_id == thread_id)
            .collect();
        items.sort_by(|a, b| {
            a.ordinal
                .cmp(&b.ordinal)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        items
    }

    pub fn latest_handoff(&self, thread_id: &str) -> Option<&v1::HandoffNotice> {
        self.thread_transcript(thread_id)
            .into_iter()
            .rev()
            .find_map(|item| match &item.body {
                Some(v1::transcript_item::Body::Handoff(notice)) => Some(notice),
                _ => None,
            })
    }

    pub fn agent_route_state(&self, agent_id: &str) -> AgentRouteState<'_> {
        use v1::fallback_policy::Scope;
        let pin = self.pins.get(agent_id);
        let latest_event = self
            .route_events
            .values()
            .filter(|e| e.agent_id == agent_id)
            .max_by(|a, b| {
                let ts = |e: &v1::RouteEvent| {
                    e.occurred_at
                        .as_ref()
                        .map_or((0, 0), |t| (t.seconds, t.nanos))
                };
                ts(a)
                    .cmp(&ts(b))
                    .then_with(|| a.pin_generation.cmp(&b.pin_generation))
                    .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
            });
        let account_key = pin
            .map(|p| p.account_key.as_str())
            .filter(|k| !k.is_empty());
        let account = account_key.and_then(|k| self.accounts.get(k));
        let mut quotas: Vec<&v1::QuotaWindow> = match account_key {
            Some(key) => self
                .quotas
                .values()
                .filter(|q| q.account_key == key)
                .collect(),
            None => Vec::new(),
        };
        quotas.sort_by(|a, b| {
            a.window_key
                .cmp(&b.window_key)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        let mission_id = self.agent_mission_entry(agent_id).map(|(id, _)| id);
        let role_key = self
            .agents
            .get(agent_id)
            .map(|a| a.role_key.as_str())
            .filter(|k| !k.is_empty());
        let pool_key = pin
            .and_then(|p| p.route.as_ref())
            .map(|r| r.pool_key.as_str())
            .filter(|k| !k.is_empty());
        let find_policy = |pred: &dyn Fn(&Scope) -> bool| {
            self.policies
                .values()
                .find(|p| p.scope.as_ref().is_some_and(pred))
        };
        let effective_policy = mission_id
            .and_then(|id| find_policy(&|s| matches!(s, Scope::MissionId(m) if m == id)))
            .or_else(|| {
                role_key
                    .and_then(|key| find_policy(&|s| matches!(s, Scope::RoleKey(r) if r == key)))
            })
            .or_else(|| {
                pool_key
                    .and_then(|key| find_policy(&|s| matches!(s, Scope::PoolKey(p) if p == key)))
            });
        let on_non_primary = pin
            .and_then(|p| p.route.as_ref())
            .zip(effective_policy.and_then(|pol| pol.primary.as_ref()))
            .is_some_and(|(cur, primary)| {
                cur.harness_key != primary.harness_key
                    || cur.model_key != primary.model_key
                    || cur.pool_key != primary.pool_key
                    || (!primary.environment_id.is_empty()
                        && cur.environment_id != primary.environment_id)
            });
        let rolled_over = pin.zip(latest_event).is_some_and(|(p, e)| {
            e.pin_generation == p.generation && e.kind == Some(v1::RouteEventKind::Rollover as i32)
        });
        AgentRouteState {
            pin,
            latest_event,
            account,
            quotas,
            effective_policy,
            can_failback: pin.is_some() && (on_non_primary || rolled_over),
        }
    }

    pub fn environment_routes(&self, env_id: &str) -> Vec<&v1::ConnectionRoute> {
        let mut routes: Vec<&v1::ConnectionRoute> = self
            .connection_routes
            .values()
            .filter(|r| r.environment_id == env_id)
            .collect();
        routes.sort_by(|a, b| {
            b.preferred
                .cmp(&a.preferred)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        routes
    }

    pub fn preferred_route(&self, env_id: &str) -> Option<&v1::ConnectionRoute> {
        let env_route_id = self
            .environments
            .get(env_id)
            .and_then(|e| e.route_ref.as_ref())
            .map(|r| r.id.as_str())
            .filter(|id| !id.is_empty());
        let routes = self.environment_routes(env_id);
        routes
            .iter()
            .copied()
            .find(|r| r.preferred)
            .or_else(|| {
                env_route_id.and_then(|id| routes.iter().copied().find(|r| rid(&r.r#ref) == id))
            })
            .or_else(|| routes.into_iter().next())
    }

    /// The peer host an agent runs on, named for its badge; `None` when it runs on the connected environment.
    pub fn host_badge(&self, agent_id: &str) -> Option<&str> {
        let env_id = self.agents.get(agent_id)?.execution_environment_id.as_str();
        if env_id.is_empty() || env_id == self.environment_id {
            return None;
        }
        Some(
            self.environments
                .get(env_id)
                .map(|env| env.name.as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(env_id),
        )
    }

    /// Agents per peer environment whose host is stale (`stale_since` set), for the reconnecting overlay.
    pub fn stale_agent_counts(&self) -> BTreeMap<&str, usize> {
        let mut counts = BTreeMap::new();
        for agent in self.agents.values() {
            let env_id = agent.execution_environment_id.as_str();
            if self
                .environments
                .get(env_id)
                .is_some_and(|env| env.stale_since.is_some())
            {
                *counts.entry(env_id).or_insert(0) += 1;
            }
        }
        counts
    }

    pub fn needs_you_source<'a>(&'a self, req: &'a v1::OwnerRequest) -> NeedsYouSource<'a> {
        let non_empty = |s: Option<&'a str>| s.filter(|v| !v.is_empty());
        let agent = self.agents.get(&req.source_id);
        let mission_entry = self.agent_mission_entry(&req.source_id);
        let mission_id =
            non_empty(req.source_mission_id.as_deref()).or_else(|| mission_entry.map(|(id, _)| id));
        let mission_title = non_empty(req.source_mission_title.as_deref()).or_else(|| {
            mission_id
                .and_then(|id| self.missions.get(id))
                .or_else(|| mission_entry.map(|(_, m)| m))
                .map(|m| m.title.as_str())
                .filter(|t| !t.is_empty())
        });
        let agent_title = non_empty(req.source_agent_title.as_deref())
            .or_else(|| agent.map(|a| a.title.as_str()).filter(|t| !t.is_empty()));
        let agent_role = non_empty(req.source_agent_role.as_deref())
            .or_else(|| agent.map(|a| a.role_key.as_str()).filter(|r| !r.is_empty()));
        NeedsYouSource {
            mission_id,
            mission_title,
            agent_title,
            agent_role,
        }
    }

    /// Confirmed queue items with tentative edits applied, followed by tentative appends in submit order.
    pub fn queue_view(&self, thread_id: &str) -> Vec<QueueEntry> {
        let mut confirmed: Vec<&v1::QueueItem> = self
            .queue
            .values()
            .filter(|q| q.thread_id == thread_id)
            .collect();
        confirmed.sort_by(|a, b| a.order_key.cmp(&b.order_key));
        let mut out: Vec<QueueEntry> = Vec::new();
        for item in confirmed {
            let id = rid(&item.r#ref).to_owned();
            let mut held = item.held;
            let mut removed = false;
            let mut text = (!item.text_preview.is_empty()).then(|| item.text_preview.clone());
            for pending in self.pending.values() {
                if let PendingPreview::QueueEdit {
                    item_id,
                    held: h,
                    removed: r,
                    text: t,
                    ..
                } = &pending.preview
                    && item_id == &id
                {
                    held = h.unwrap_or(held);
                    removed |= *r;
                    if let Some(replacement) = t {
                        text = Some(replacement.clone());
                    }
                }
            }
            if !removed {
                out.push(QueueEntry {
                    item_id: id,
                    order_key: item.order_key.clone(),
                    held,
                    tentative: false,
                    text,
                    revision: rrev(&item.r#ref),
                });
            }
        }
        for pending in self.pending.values() {
            if let PendingPreview::QueueEdit {
                item_id,
                before_id: Some(before),
                ..
            } = &pending.preview
                && let Some(from) = out.iter().position(|e| e.item_id == *item_id)
            {
                let entry = out.remove(from);
                let to = match before.as_deref() {
                    Some(target_id) => out
                        .iter()
                        .position(|e| e.item_id == target_id)
                        .unwrap_or(out.len()),
                    None => out.len(),
                };
                out.insert(to, entry);
            }
        }
        for pending in self.pending.values() {
            if let PendingPreview::Queue { thread_id: t, text } = &pending.preview
                && t == thread_id
            {
                out.push(QueueEntry {
                    item_id: pending.client_request_id.clone(),
                    order_key: String::new(),
                    held: false,
                    tentative: true,
                    text: Some(text.clone()),
                    revision: 0,
                });
            }
        }
        out
    }

    /// Findings on a lane without a disposition; each one blocks MarkDone and LandLane.
    pub fn untriaged(&self, lane_id: &str) -> Vec<&v1::Finding> {
        self.findings
            .values()
            .filter(|f| f.lane_id == lane_id && f.disposition.is_none())
            .filter(|f| f.state != Some(v1::FindingState::Resolved as i32))
            .collect()
    }

    pub fn pending_triage(&self, finding_id: &str) -> Option<v1::TriageDisposition> {
        self.pending.values().find_map(|p| match &p.preview {
            PendingPreview::Triage {
                finding_id: f,
                disposition,
            } if f == finding_id => Some(*disposition),
            _ => None,
        })
    }

    pub fn pins_on(&self, account_key: &str) -> usize {
        self.pins
            .values()
            .filter(|p| p.account_key == account_key)
            .count()
    }

    /// Computes multi-agent delegation savings and planning-discipline metrics directly from real snapshot records.
    pub fn delegation_efficiency(&self) -> DelegationEfficiency {
        self.delegation_efficiency_scoped(None, None, None, None)
    }

    pub fn delegation_efficiency_scoped(
        &self,
        mission_id: Option<&str>,
        agent_id: Option<&str>,
        account_key: Option<&str>,
        harness_key: Option<&str>,
    ) -> DelegationEfficiency {
        let mission_id = mission_id.filter(|s| !s.is_empty());
        let agent_id = agent_id.filter(|s| !s.is_empty());
        let account_key = account_key.filter(|s| !s.is_empty());
        let harness_key = harness_key.filter(|s| !s.is_empty());
        let scoped = mission_id.is_some()
            || agent_id.is_some()
            || account_key.is_some()
            || harness_key.is_some();

        let sample_harness = |sample: &v1::UsageSample| -> Option<&str> {
            self.accounts
                .get(&sample.account_key)
                .map(|a| a.harness_key.as_str())
                .filter(|h| !h.is_empty())
                .or_else(|| {
                    self.pins
                        .get(&sample.agent_id)
                        .and_then(|p| p.route.as_ref())
                        .map(|r| r.harness_key.as_str())
                        .filter(|h| !h.is_empty())
                })
                .or_else(|| {
                    self.models
                        .values()
                        .find(|m| m.model_key == sample.model_key)
                        .map(|m| m.harness_key.as_str())
                        .filter(|h| !h.is_empty())
                })
        };

        let mut by_agent: BTreeMap<&str, (u64, u64, u64, u64)> = BTreeMap::new();
        let mut actual_input_tokens = 0u64;
        let mut actual_cached_tokens = 0u64;
        let mut actual_output_tokens = 0u64;
        let mut actual_cost_micros = 0u64;
        let mut priced_sample_count = 0usize;
        let mut total_sample_count = 0usize;

        for (sample_id, sample) in self.usage_samples.iter() {
            if let Some(aid) = agent_id
                && sample.agent_id != aid
            {
                continue;
            }
            if let Some(akey) = account_key
                && sample.account_key != akey
            {
                continue;
            }
            if let Some(mid) = mission_id
                && !self
                    .agent_mission_entry(&sample.agent_id)
                    .is_some_and(|(id, _)| id == mid)
            {
                continue;
            }
            if let Some(hkey) = harness_key
                && sample_harness(sample) != Some(hkey)
            {
                continue;
            }
            total_sample_count += 1;
            if sample.cost_micros.is_some() {
                priced_sample_count += 1;
            }
            let total = sample
                .input_tokens
                .saturating_add(sample.cached_tokens)
                .saturating_add(sample.output_tokens);
            let cost = sample.cost_micros.unwrap_or(0);
            if total == 0 && cost == 0 {
                continue;
            }
            actual_input_tokens = actual_input_tokens.saturating_add(sample.input_tokens);
            actual_cached_tokens = actual_cached_tokens.saturating_add(sample.cached_tokens);
            actual_output_tokens = actual_output_tokens.saturating_add(sample.output_tokens);
            actual_cost_micros = actual_cost_micros.saturating_add(cost);
            let key = if sample.agent_id.is_empty() {
                sample_id.as_str()
            } else {
                sample.agent_id.as_str()
            };
            let entry = by_agent.entry(key).or_default();
            entry.0 = entry.0.saturating_add(sample.input_tokens);
            entry.1 = entry.1.saturating_add(sample.cached_tokens);
            entry.2 = entry.2.saturating_add(sample.output_tokens);
            entry.3 = entry.3.saturating_add(cost);
        }

        let has_cost_data = priced_sample_count > 0;
        let all_samples_priced =
            total_sample_count > 0 && priced_sample_count == total_sample_count;
        let active_agent_count = by_agent.len();
        let actual_prompt = u128::from(actual_input_tokens) + u128::from(actual_cached_tokens);
        let actual_total_tokens = actual_input_tokens
            .saturating_add(actual_cached_tokens)
            .saturating_add(actual_output_tokens);

        let (
            estimated_single_thread_tokens,
            estimated_single_thread_cost_micros,
            input_token_savings_pct,
        ) = if active_agent_count <= 1 || actual_prompt == 0 {
            (
                actual_total_tokens,
                if all_samples_priced {
                    actual_cost_micros
                } else {
                    0
                },
                0u8,
            )
        } else {
            let mut total_context = 0u128;
            let mut agents: Vec<(u128, u128)> = Vec::with_capacity(active_agent_count);
            for &(input, cached, output, _) in by_agent.values() {
                let prompt = u128::from(input) + u128::from(cached);
                let delta = u128::from(input) + u128::from(output);
                let context = if delta > 0 { delta } else { prompt };
                let turns = (2 * prompt)
                    .checked_div(delta)
                    .map_or(1, |q| q.saturating_sub(1).max(1));
                total_context += context;
                agents.push((turns, context));
            }
            let mut extra_prompt_twice = 0u128;
            for (turns, context) in agents {
                let other_context = total_context.saturating_sub(context);
                extra_prompt_twice += turns.saturating_mul(other_context);
            }
            let extra_prompt = extra_prompt_twice / 2;
            let single_prompt = actual_prompt + extra_prompt;
            let single_total =
                (u128::from(actual_total_tokens) + extra_prompt).min(u128::from(u64::MAX)) as u64;
            let savings_pct = (extra_prompt * 100 + single_prompt / 2)
                .checked_div(single_prompt)
                .map_or(0, |v| v.min(99) as u8);
            let single_cost = if actual_cost_micros == 0 || !all_samples_priced {
                0
            } else {
                let actual_in = u128::from(actual_input_tokens);
                let actual_cache = u128::from(actual_cached_tokens);
                let actual_out = u128::from(actual_output_tokens);
                let actual_input_units = actual_in * 10 + actual_cache;
                let actual_units = actual_input_units + actual_out * 50;
                let extra_cached = (extra_prompt * actual_cache) / actual_prompt;
                let extra_uncached = extra_prompt - extra_cached;
                let single_input_units =
                    (actual_in + extra_uncached) * 10 + (actual_cache + extra_cached);
                let surcharge_units = if total_context > LONG_CONTEXT_CLIFF_TOKENS {
                    let c2 = total_context.saturating_mul(total_context);
                    let cliff2 = LONG_CONTEXT_CLIFF_TOKENS * LONG_CONTEXT_CLIFF_TOKENS;
                    single_input_units.saturating_mul(c2 - cliff2) / c2.max(1)
                } else {
                    0
                };
                let single_units = single_input_units + surcharge_units + actual_out * 50;
                u128::from(actual_cost_micros)
                    .saturating_mul(single_units)
                    .saturating_add(actual_units / 2)
                    .checked_div(actual_units)
                    .map_or(actual_cost_micros, |scaled| {
                        scaled
                            .max(u128::from(actual_cost_micros))
                            .min(u128::from(u64::MAX)) as u64
                    })
            };
            (single_total, single_cost, savings_pct)
        };

        let node_in_scope = |node: &v1::PlanNode| -> bool {
            if let Some(aid) = agent_id
                && node.owner != aid
            {
                return false;
            }
            if let Some(mid) = mission_id
                && !self
                    .agent_mission_entry(&node.owner)
                    .is_some_and(|(id, _)| id == mid)
            {
                return false;
            }
            if let Some(akey) = account_key
                && !self
                    .pins
                    .get(&node.owner)
                    .is_some_and(|p| p.account_key == akey)
            {
                return false;
            }
            if let Some(hkey) = harness_key {
                let node_harness = self.pins.get(&node.owner).and_then(|p| {
                    p.route
                        .as_ref()
                        .map(|r| r.harness_key.as_str())
                        .filter(|h| !h.is_empty())
                        .or_else(|| {
                            self.accounts
                                .get(&p.account_key)
                                .map(|a| a.harness_key.as_str())
                                .filter(|h| !h.is_empty())
                        })
                });
                if node_harness != Some(hkey) {
                    return false;
                }
            }
            true
        };

        let mut planned_lane_count = 0usize;
        let mut planned_reviewed = 0u64;
        let mut planned_first_pass = 0u64;
        let mut planned_rounds = 0u64;
        let mut adhoc_lane_count = 0usize;
        let mut adhoc_reviewed = 0u64;
        let mut adhoc_first_pass = 0u64;
        let mut adhoc_rounds = 0u64;
        let mut resolved_spec_decisions = 0usize;
        let mut open_spec_decisions = 0usize;
        let mut precode_spec_catches = 0usize;
        let mut delta_review_saves = 0usize;
        let mut in_scope_nodes: BTreeSet<&str> = BTreeSet::new();

        for node in self.plan_nodes.values().filter(|n| node_in_scope(n)) {
            in_scope_nodes.insert(node.id.as_str());
            let gate = self.lane_gates.get(&node.id);
            let verified_done = node.verdict == Some(v1::Verdict::Approve as i32)
                && node.reviewed_sha.as_deref().is_some_and(|s| !s.is_empty())
                && gate.is_some_and(|g| {
                    g.eligible
                        && g.blocker_count == 0
                        && (g.head_sha.is_empty()
                            || node.reviewed_sha.as_deref() == Some(g.head_sha.as_str()))
                });
            if verified_done {
                delta_review_saves += 1;
            }
            let kind = node
                .kind
                .and_then(|raw| v1::PlanNodeKind::try_from(raw).ok());
            if kind == Some(v1::PlanNodeKind::Decision) {
                if node.verdict == Some(v1::Verdict::Approve as i32) {
                    resolved_spec_decisions += 1;
                    precode_spec_catches += 1;
                } else {
                    open_spec_decisions += 1;
                }
                continue;
            }
            let reviewed = node.review_count > 0 || node.verdict.is_some();
            let rounds = if reviewed {
                node.review_count.max(1)
            } else {
                0
            };
            let first_pass = node.verdict == Some(v1::Verdict::Approve as i32) && rounds == 1;
            match kind {
                Some(
                    v1::PlanNodeKind::Seam
                    | v1::PlanNodeKind::Lane
                    | v1::PlanNodeKind::Build
                    | v1::PlanNodeKind::Review,
                ) => {
                    planned_lane_count += 1;
                    if reviewed {
                        planned_reviewed += 1;
                        planned_rounds = planned_rounds.saturating_add(rounds);
                        if first_pass {
                            planned_first_pass += 1;
                        }
                    }
                }
                Some(v1::PlanNodeKind::Hotfix) | None => {
                    adhoc_lane_count += 1;
                    if reviewed {
                        adhoc_reviewed += 1;
                        adhoc_rounds = adhoc_rounds.saturating_add(rounds);
                        if first_pass {
                            adhoc_first_pass += 1;
                        }
                    }
                }
                Some(v1::PlanNodeKind::Decision) => {}
            }
        }

        let pct = |num: u64, den: u64| -> u8 {
            (num * 100 + den / 2)
                .checked_div(den)
                .map_or(0, |v| v.min(100) as u8)
        };
        let avg_tenths = |sum: u64, den: u64| -> u16 {
            (sum * 10 + den / 2)
                .checked_div(den)
                .map_or(0, |v| v.min(u64::from(u16::MAX)) as u16)
        };

        for finding in self.findings.values() {
            if scoped && !in_scope_nodes.contains(finding.lane_id.as_str()) {
                continue;
            }
            let deferred = finding.disposition == Some(v1::TriageDisposition::Deferred as i32)
                || finding.state == Some(v1::FindingState::Deferred as i32);
            if !deferred {
                let on_spec_node = self
                    .plan_nodes
                    .get(&finding.lane_id)
                    .and_then(|n| n.kind)
                    .and_then(|raw| v1::PlanNodeKind::try_from(raw).ok())
                    .is_some_and(|k| {
                        matches!(k, v1::PlanNodeKind::Decision | v1::PlanNodeKind::Seam)
                    });
                if on_spec_node
                    || finding.disposition == Some(v1::TriageDisposition::BoundLane as i32)
                    || finding.prerequisite.is_some()
                {
                    precode_spec_catches += 1;
                }
            }
        }

        let mut lock_holders: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
        for lock in self.file_locks.values() {
            if lock.canonical_path.is_empty() || lock.holder_lane_id.is_empty() {
                continue;
            }
            if scoped && !in_scope_nodes.contains(lock.holder_lane_id.as_str()) {
                continue;
            }
            let inactive = self
                .plan_nodes
                .get(&lock.holder_lane_id)
                .and_then(|node| self.agents.get(&node.owner))
                .and_then(|agent| agent.state)
                .and_then(|s| v1::AgentState::try_from(s).ok())
                .is_some_and(|state| {
                    matches!(
                        state,
                        v1::AgentState::Done | v1::AgentState::Failed | v1::AgentState::Stopped
                    )
                });
            if inactive {
                continue;
            }
            lock_holders
                .entry((lock.repo_id.as_str(), lock.canonical_path.as_str()))
                .or_default()
                .insert(lock.holder_lane_id.as_str());
        }
        let file_lock_collisions: usize = lock_holders
            .values()
            .map(|holders| holders.len().saturating_sub(1))
            .sum();

        DelegationEfficiency {
            actual_total_tokens,
            actual_input_tokens,
            actual_cached_tokens,
            actual_cost_micros,
            has_cost_data,
            priced_sample_count,
            total_sample_count,
            all_samples_priced,
            usage_pages_complete: self.usage_pages_complete,
            active_agent_count,
            estimated_single_thread_tokens,
            estimated_single_thread_cost_micros,
            input_token_savings_pct,
            planned_lane_count,
            planned_reviewed_count: planned_reviewed as usize,
            planned_first_pass_count: planned_first_pass as usize,
            planned_first_pass_pct: pct(planned_first_pass, planned_reviewed),
            planned_avg_rounds_tenths: avg_tenths(planned_rounds, planned_reviewed),
            adhoc_lane_count,
            adhoc_reviewed_count: adhoc_reviewed as usize,
            adhoc_first_pass_count: adhoc_first_pass as usize,
            adhoc_first_pass_pct: pct(adhoc_first_pass, adhoc_reviewed),
            adhoc_avg_rounds_tenths: avg_tenths(adhoc_rounds, adhoc_reviewed),
            resolved_spec_decisions,
            open_spec_decisions,
            precode_spec_catches,
            delta_review_saves,
            file_lock_collisions,
        }
    }

    /// Applies one change; a refused malformed row is already counted and marked stale, so the error is dropped.
    pub fn apply_change(&mut self, change: Change) {
        let _ = self.try_apply_change(change);
    }

    pub fn try_apply_change(&mut self, change: Change) -> Result<(), ClientError> {
        let mut seen = BTreeSet::new();
        self.apply_change_with_seen(change, &mut seen)
    }

    fn mark_stale(&mut self, kind: &str) {
        if !self.stale.contains(kind) {
            Arc::make_mut(&mut self.stale).insert(kind.to_owned());
        }
    }

    fn note_rejection<T>(&mut self, result: Result<T, ClientError>) -> Result<T, ClientError> {
        if result.is_err() {
            self.rejected_malformed_events = self.rejected_malformed_events.saturating_add(1);
        }
        result
    }

    fn apply_change_with_seen(
        &mut self,
        change: Change,
        seen: &mut BTreeSet<String>,
    ) -> Result<(), ClientError> {
        match change {
            Change::Agent(a) => {
                let (id, rev) = (rid(&a.r#ref).to_owned(), rrev(&a.r#ref));
                upsert(&mut self.agents, &id, rev, a, |x| rrev(&x.r#ref));
            }
            Change::Mission(m) => {
                let (id, rev) = (rid(&m.r#ref).to_owned(), rrev(&m.r#ref));
                upsert(&mut self.missions, &id, rev, m, |x| rrev(&x.r#ref));
            }
            Change::Wave(w) => {
                let (id, rev) = (rid(&w.r#ref).to_owned(), rrev(&w.r#ref));
                upsert(&mut self.waves, &id, rev, w, |x| rrev(&x.r#ref));
            }
            Change::QueueItem(q) => {
                let (id, rev) = (rid(&q.r#ref).to_owned(), rrev(&q.r#ref));
                upsert(&mut self.queue, &id, rev, q, |x| rrev(&x.r#ref));
            }
            Change::TranscriptItem(t) => {
                if let Err(error) = crate::sync::validate_transcript_attachments(&t.attachments) {
                    self.rejected_malformed_events =
                        self.rejected_malformed_events.saturating_add(1);
                    self.mark_stale("transcript");
                    return Err(error);
                }
                let (id, rev) = (rid(&t.r#ref).to_owned(), rrev(&t.r#ref));
                upsert(&mut self.transcript, &id, rev, t, |x| rrev(&x.r#ref));
            }
            Change::OwnerRequest(r) => {
                let (id, rev) = (rid(&r.r#ref).to_owned(), rrev(&r.r#ref));
                upsert(&mut self.requests, &id, rev, r, |x| rrev(&x.r#ref));
            }
            Change::PlanNode(n) => {
                remove_row(&mut self.lane_gates, n.id.as_str());
                let (id, rev) = (n.id.clone(), n.revision);
                upsert(&mut self.plan_nodes, &id, rev, n, |x| x.revision);
            }
            Change::Edge(e) => {
                let (id, rev) = (rid(&e.r#ref).to_owned(), rrev(&e.r#ref));
                upsert(&mut self.plan_edges, &id, rev, e, |x| rrev(&x.r#ref));
            }
            Change::Finding(f) => {
                remove_row(&mut self.lane_gates, f.lane_id.as_str());
                let (id, rev) = (rid(&f.r#ref).to_owned(), rrev(&f.r#ref));
                upsert(&mut self.findings, &id, rev, f, |x| rrev(&x.r#ref));
            }
            Change::Pin(p) => {
                let (id, rev) = (p.agent_id.clone(), p.generation);
                upsert(&mut self.pins, &id, rev, p, |x| x.generation);
            }
            Change::Account(a) => {
                let (id, rev) = (rid(&a.r#ref).to_owned(), rrev(&a.r#ref));
                upsert(&mut self.accounts, &id, rev, a, |x| rrev(&x.r#ref));
            }
            Change::QuotaWindow(q) => {
                let (id, rev) = (rid(&q.r#ref).to_owned(), rrev(&q.r#ref));
                upsert(&mut self.quotas, &id, rev, q, |x| rrev(&x.r#ref));
            }
            Change::RouteEvent(e) => {
                let (id, rev) = (rid(&e.r#ref).to_owned(), rrev(&e.r#ref));
                upsert(&mut self.route_events, &id, rev, e, |x| rrev(&x.r#ref));
                if self.route_events.len() > ROUTE_EVENT_RESIDENCY {
                    let events = Arc::make_mut(&mut self.route_events);
                    while events.len() > ROUTE_EVENT_RESIDENCY {
                        events.pop_first();
                    }
                }
            }
            Change::Environment(e) => {
                let (id, rev) = (rid(&e.r#ref).to_owned(), rrev(&e.r#ref));
                upsert(&mut self.environments, &id, rev, e, |x| rrev(&x.r#ref));
            }
            Change::ConnectionRoute(r) => {
                let (id, rev) = (rid(&r.r#ref).to_owned(), rrev(&r.r#ref));
                upsert(&mut self.connection_routes, &id, rev, r, |x| rrev(&x.r#ref));
            }
            Change::PullRequest(pr) => {
                remove_row(&mut self.lane_gates, pr.lane_id.as_str());
                let (id, rev) = (rid(&pr.r#ref).to_owned(), rrev(&pr.r#ref));
                upsert(&mut self.prs, &id, rev, pr, |x| rrev(&x.r#ref));
            }
            Change::Receipt(r) => self.reduce_receipt(r, seen),
            Change::RecoveryBatch(b) => self.apply_recovery_batch(b),
            Change::RecoveryLead(l) => {
                Arc::make_mut(&mut self.recovery_leads)
                    .insert((l.recovery_id.clone(), l.lead_id.clone()), l);
            }
            Change::Deleted(r) => self.delete(&r),
            Change::Invalidated(r) => {
                self.mark_stale(&r.kind);
                if !self.lane_gates.is_empty()
                    && matches!(
                        r.kind.as_str(),
                        "pull_request"
                            | "prs"
                            | "landing_stage"
                            | "landing_stages"
                            | "file_lock"
                            | "file_locks"
                            | "lane_gate"
                            | "lane_gates"
                    )
                {
                    Arc::make_mut(&mut self.lane_gates).clear();
                }
            }
        }
        Ok(())
    }

    /// Accepts a batch only when its revision does not go backwards.
    fn apply_recovery_batch(&mut self, batch: v1::RecoveryBatch) {
        if self
            .recovery_batches
            .get(&batch.recovery_id)
            .is_some_and(|current| current.revision > batch.revision)
        {
            return;
        }
        Arc::make_mut(&mut self.recovery_batches).insert(batch.recovery_id.clone(), batch);
    }

    fn delete(&mut self, r: &v1::Ref) {
        fn remove<T: Clone>(map: &mut Arc<BTreeMap<String, T>>, id: &str) {
            remove_row(map, id);
        }
        match r.kind.as_str() {
            "agent" | "agents" => remove(&mut self.agents, &r.id),
            "mission" | "missions" => remove(&mut self.missions, &r.id),
            "wave" | "waves" => remove(&mut self.waves, &r.id),
            "queue_item" | "queue" => remove(&mut self.queue, &r.id),
            "transcript_item" | "transcript" => remove(&mut self.transcript, &r.id),
            "owner_request" | "requests" => remove(&mut self.requests, &r.id),
            "plan_node" | "plan_nodes" => {
                remove(&mut self.plan_nodes, &r.id);
                remove(&mut self.lane_gates, &r.id);
                remove(&mut self.plan_adoptions, &r.id);
                remove(&mut self.design_gates, &r.id);
            }
            "edge" | "edges" => remove(&mut self.plan_edges, &r.id),
            "finding" | "findings" => {
                if let Some(lane_id) = self.findings.get(&r.id).map(|f| f.lane_id.clone()) {
                    remove(&mut self.lane_gates, &lane_id);
                }
                remove(&mut self.findings, &r.id);
            }
            "lane_gate" | "lane_gates" => remove(&mut self.lane_gates, &r.id),
            "file_lock" | "file_locks" => remove(&mut self.file_locks, &r.id),
            "pull_request" | "prs" => {
                if let Some(lane_id) = self.prs.get(&r.id).map(|pr| pr.lane_id.clone()) {
                    remove(&mut self.lane_gates, &lane_id);
                }
                remove(&mut self.prs, &r.id);
            }
            "pin" | "pins" => {
                let agent = r.id.trim_start_matches("pin-").to_owned();
                if self
                    .pins
                    .get(&agent)
                    .is_some_and(|p| r.revision == 0 || p.generation < r.revision)
                {
                    Arc::make_mut(&mut self.pins).remove(&agent);
                }
            }
            "account" | "accounts" => remove(&mut self.accounts, &r.id),
            "quota" | "quota_window" | "quotas" => remove(&mut self.quotas, &r.id),
            "harness" | "harnesses" => remove(&mut self.harnesses, &r.id),
            "model" | "models" => remove(&mut self.models, &r.id),
            "pool" | "pools" => remove(&mut self.pools, &r.id),
            "route_event" | "route_events" => remove(&mut self.route_events, &r.id),
            "policy" | "policies" => remove(&mut self.policies, &r.id),
            "usage" | "usage_sample" | "usage_samples" => remove(&mut self.usage_samples, &r.id),
            "environment" | "environments" => remove(&mut self.environments, &r.id),
            "connection_route" | "routes" => remove(&mut self.connection_routes, &r.id),
            "account_source" | "account_sources" => remove(&mut self.account_sources, &r.id),
            "model_approval_policy" | "model_approval_policies" => {
                let key = [':', '/']
                    .into_iter()
                    .filter_map(|sep| r.id.split_once(sep))
                    .map(|(role, model)| (role.to_owned(), model.to_owned()))
                    .find(|key| self.model_approval_policies.contains_key(key));
                if let Some(key) = key {
                    Arc::make_mut(&mut self.model_approval_policies).remove(&key);
                }
            }
            "tab_binding" | "tab_bindings" | "browser_tab_binding" => {
                remove(&mut self.tab_bindings, &r.id)
            }
            "thread_read_grant" | "thread_read_grants" => {
                remove(&mut self.thread_read_grants, &r.id)
            }
            "plan_adoption" | "plan_adoptions" | "adoption" => {
                remove(&mut self.plan_adoptions, &r.id)
            }
            "design_gate" | "design_gates" => remove(&mut self.design_gates, &r.id),
            "design_artifact" | "design_artifacts" => remove(&mut self.design_artifacts, &r.id),
            "import_manifest" | "import_manifests" | "import" | "imports" => {
                remove(&mut self.import_manifests, &r.id);
                if self.import_items.values().any(|i| i.manifest_id == r.id) {
                    Arc::make_mut(&mut self.import_items).retain(|_, i| i.manifest_id != r.id);
                }
            }
            "import_item" | "import_items" => remove(&mut self.import_items, &r.id),
            "guide" | "guides" | "guide_entry" | "guide_entries" => {
                remove(&mut self.pr_guides, &r.id)
            }
            "update_status" | "update" => {
                if self.update_status.is_some() {
                    self.update_status = None;
                }
            }
            other => self.mark_stale(other),
        }
    }

    /// A later acceptance never regresses a terminal phase; rejection removes only that intent.
    fn reduce_receipt(&mut self, receipt: v1::Receipt, seen: &mut BTreeSet<String>) {
        let id = receipt.client_request_id.clone();
        let phase = receipt
            .phase
            .and_then(|p| v1::ReceiptPhase::try_from(p).ok());
        let terminal = |p: Option<v1::ReceiptPhase>| {
            matches!(
                p,
                Some(
                    v1::ReceiptPhase::Completed
                        | v1::ReceiptPhase::Rejected
                        | v1::ReceiptPhase::Failed
                )
            )
        };
        let regresses = self.receipts.get(&id).is_some_and(|current| {
            terminal(
                current
                    .phase
                    .and_then(|p| v1::ReceiptPhase::try_from(p).ok()),
            ) && !terminal(phase)
        });
        if !regresses {
            Arc::make_mut(&mut self.receipts).insert(id.clone(), receipt.clone());
        }
        if !self.pending.contains_key(&id) {
            return;
        }
        let settled = match phase {
            Some(v1::ReceiptPhase::Rejected | v1::ReceiptPhase::Failed) => true,
            Some(v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed) => {
                seen.contains(&id) || self.confirmed(receipt.result.as_ref())
            }
            None => false,
        };
        if settled {
            Arc::make_mut(&mut self.pending).remove(&id);
        } else if let Some(p) = Arc::make_mut(&mut self.pending).get_mut(&id) {
            p.phase = PendingPhase::Accepted;
        }
    }

    /// Whether the receipt's result is already visible in confirmed state (or is not a tracked entity).
    fn confirmed(&self, result: Option<&v1::Ref>) -> bool {
        let Some(r) = result else { return true };
        let at_least = |rev: Option<u64>| rev.is_some_and(|rev| rev >= r.revision);
        match r.kind.as_str() {
            "agent" | "agents" => at_least(self.agents.get(&r.id).map(|x| rrev(&x.r#ref))),
            "mission" | "missions" => at_least(self.missions.get(&r.id).map(|x| rrev(&x.r#ref))),
            "wave" | "waves" => at_least(self.waves.get(&r.id).map(|x| rrev(&x.r#ref))),
            "queue_item" | "queue" => {
                at_least(self.queue.get(&r.id).map(|x| rrev(&x.r#ref)))
                    || !self.queue.contains_key(&r.id)
            }
            "transcript_item" | "transcript" => {
                at_least(self.transcript.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "owner_request" | "requests" => {
                at_least(self.requests.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "plan_node" | "plan_nodes" => at_least(self.plan_nodes.get(&r.id).map(|x| x.revision)),
            "edge" | "edges" => at_least(self.plan_edges.get(&r.id).map(|x| rrev(&x.r#ref))),
            "finding" | "findings" => at_least(self.findings.get(&r.id).map(|x| rrev(&x.r#ref))),
            "lane_gate" | "lane_gates" => {
                at_least(self.lane_gates.get(&r.id).map(|x| x.target_revision))
            }
            "pull_request" | "prs" => at_least(self.prs.get(&r.id).map(|x| rrev(&x.r#ref))),
            "pin" | "pins" => {
                let agent = r.id.trim_start_matches("pin-");
                at_least(self.pins.get(agent).map(|x| x.generation))
            }
            "account" | "accounts" => at_least(self.accounts.get(&r.id).map(|x| rrev(&x.r#ref))),
            "quota" | "quota_window" | "quotas" => {
                at_least(self.quotas.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "harness" | "harnesses" => at_least(self.harnesses.get(&r.id).map(|x| rrev(&x.r#ref))),
            "model" | "models" => at_least(self.models.get(&r.id).map(|x| rrev(&x.r#ref))),
            "pool" | "pools" => at_least(self.pools.get(&r.id).map(|x| rrev(&x.r#ref))),
            "route_event" | "route_events" => {
                at_least(self.route_events.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "policy" | "policies" => at_least(self.policies.get(&r.id).map(|x| rrev(&x.r#ref))),
            "usage" | "usage_sample" | "usage_samples" => {
                at_least(self.usage_samples.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "environment" | "environments" => {
                at_least(self.environments.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            "connection_route" | "routes" => {
                at_least(self.connection_routes.get(&r.id).map(|x| rrev(&x.r#ref)))
            }
            // SQL-only Wave 4 entities (account sources, read grants, design gates/artifacts, tab bindings, update status,
            // imports, guides, model approval policies) emit no SyncEvents delta, so they settle on Completed here.
            _ => true,
        }
    }

    pub fn apply_account_source(&mut self, source: v1::AccountSource) -> Result<(), ClientError> {
        upsert_bounded(&mut self.account_sources, source)
    }

    pub fn replace_account_sources(
        &mut self,
        rows: Vec<v1::AccountSource>,
    ) -> Result<(), ClientError> {
        rows.iter().try_for_each(check_row)?;
        replace_admitted(&mut self.account_sources, rows);
        Ok(())
    }

    /// Sets priorities `0..n` for this harness's listed sources, touching only rows whose priority moves.
    pub fn apply_account_source_order(&mut self, harness_key: &str, source_ids: &[String]) {
        let moves: Vec<(&String, u32)> = source_ids
            .iter()
            .enumerate()
            .filter_map(|(index, id)| {
                let priority = u32::try_from(index).ok()?;
                self.account_sources
                    .get(id)
                    .filter(|s| s.harness_key == harness_key && s.priority != priority)
                    .map(|_| (id, priority))
            })
            .collect();
        if moves.is_empty() {
            return;
        }
        let sources = Arc::make_mut(&mut self.account_sources);
        for (id, priority) in moves {
            if let Some(source) = sources.get_mut(id) {
                source.priority = priority;
            }
        }
    }

    pub fn apply_model_approval_policy(
        &mut self,
        policy: v1::ModelApprovalPolicy,
    ) -> Result<(), ClientError> {
        upsert_bounded(&mut self.model_approval_policies, policy)
    }

    pub fn apply_tab_binding(&mut self, binding: v1::BrowserTabBinding) -> Result<(), ClientError> {
        upsert_bounded(&mut self.tab_bindings, binding)
    }

    pub fn replace_tab_bindings(
        &mut self,
        rows: Vec<v1::BrowserTabBinding>,
    ) -> Result<(), ClientError> {
        rows.iter().try_for_each(check_row)?;
        replace_admitted(&mut self.tab_bindings, rows);
        Ok(())
    }

    pub fn apply_thread_read_grant(
        &mut self,
        grant: v1::ThreadReadGrant,
    ) -> Result<(), ClientError> {
        upsert_bounded(&mut self.thread_read_grants, grant)
    }

    pub fn replace_thread_read_grants(
        &mut self,
        rows: Vec<v1::ThreadReadGrant>,
    ) -> Result<(), ClientError> {
        rows.iter().try_for_each(check_row)?;
        replace_admitted(&mut self.thread_read_grants, rows);
        Ok(())
    }

    pub fn apply_plan_adoption(&mut self, adoption: v1::PlanAdoption) -> Result<(), ClientError> {
        upsert_bounded(&mut self.plan_adoptions, adoption)
    }

    pub fn apply_design_artifact(
        &mut self,
        artifact: v1::DesignArtifact,
    ) -> Result<(), ClientError> {
        upsert_bounded(&mut self.design_artifacts, artifact)
    }

    /// Caches the gate by node and its embedded artifact metadata by artifact id.
    pub fn apply_design_gate(&mut self, gate: v1::DesignGate) -> Result<(), ClientError> {
        check_row(&gate)?;
        if let Some(artifact) = gate.artifact.clone() {
            upsert_admitted(&mut self.design_artifacts, artifact);
        }
        upsert_admitted(&mut self.design_gates, gate);
        Ok(())
    }

    pub fn apply_update_status(&mut self, status: v1::UpdateStatus) -> Result<(), ClientError> {
        let bytes = estimate_update_status_row_bytes(&status);
        if bytes > MAX_UPDATE_STATUS_ROW_BYTES {
            return Err(ClientError::InvalidArgument(format!(
                "update_status row is {bytes} bytes; maximum is {MAX_UPDATE_STATUS_ROW_BYTES}"
            )));
        }
        if self.update_status.as_deref() != Some(&status) {
            self.update_status = Some(Arc::new(status));
        }
        Ok(())
    }

    pub fn apply_import_manifest(
        &mut self,
        manifest: v1::ImportManifest,
    ) -> Result<(), ClientError> {
        upsert_bounded(&mut self.import_manifests, manifest)
    }

    pub fn replace_import_manifests(
        &mut self,
        rows: Vec<v1::ImportManifest>,
    ) -> Result<(), ClientError> {
        rows.iter().try_for_each(check_row)?;
        replace_admitted(&mut self.import_manifests, rows);
        Ok(())
    }

    pub fn apply_import_item(&mut self, item: v1::ImportItem) -> Result<(), ClientError> {
        upsert_bounded(&mut self.import_items, item)
    }

    pub fn replace_import_items_for_manifest(
        &mut self,
        manifest_id: &str,
        rows: Vec<v1::ImportItem>,
    ) -> Result<(), ClientError> {
        require_text("manifest_id", manifest_id)?;
        for row in &rows {
            check_row(row)?;
            if row.manifest_id != manifest_id {
                return Err(ClientError::InvalidArgument(format!(
                    "import item belongs to manifest {}, not {manifest_id}",
                    row.manifest_id
                )));
            }
        }
        replace_subset_admitted(
            &mut self.import_items,
            |item| item.manifest_id == manifest_id,
            rows,
        );
        Ok(())
    }

    pub fn apply_pr_guide_entry(&mut self, entry: v1::GuideEntry) -> Result<(), ClientError> {
        upsert_bounded(&mut self.pr_guides, entry)
    }

    pub fn replace_pr_guide(
        &mut self,
        pr_id: &str,
        rows: Vec<v1::GuideEntry>,
    ) -> Result<(), ClientError> {
        require_text("pr_id", pr_id)?;
        for row in &rows {
            check_row(row)?;
            if row.pr_id != pr_id {
                return Err(ClientError::InvalidArgument(format!(
                    "guide entry belongs to PR {}, not {pr_id}",
                    row.pr_id
                )));
            }
        }
        replace_subset_admitted(&mut self.pr_guides, |entry| entry.pr_id == pr_id, rows);
        if self.stale.contains("guides") {
            Arc::make_mut(&mut self.stale).remove("guides");
        }
        Ok(())
    }

    /// Hydrates one listed Wave 4 collection, counting and skipping rows that fail admission.
    fn hydrate<T: BoundedRow>(&mut self, select: SelectRows<T>, rows: Vec<T>, replace: bool) {
        let admitted = admit_rows(rows, &mut self.rejected_malformed_events);
        install_rows(select(self), admitted, replace);
    }

    pub fn account_sources_for_harness(&self, harness_key: &str) -> Vec<&v1::AccountSource> {
        let mut sources: Vec<&v1::AccountSource> = self
            .account_sources
            .values()
            .filter(|s| s.harness_key == harness_key)
            .collect();
        sources.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        sources
    }

    pub fn account_source_status(&self, source_id: &str) -> Option<AccountSourceStatus<'_>> {
        let source = self.account_sources.get(source_id)?;
        let scoped = format!("{}:{}", source.harness_key, source.upstream_identity);
        let (account_key, account) = [source_id, scoped.as_str(), &source.upstream_identity]
            .into_iter()
            .filter(|key| !key.is_empty())
            .find_map(|key| self.accounts.get_key_value(key))
            .map_or((source_id, None), |(key, account)| {
                (key.as_str(), Some(account))
            });
        let cooldown = Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32);
        let in_cooldown =
            account.is_some_and(|a| a.status == cooldown || a.pending_status == cooldown);
        let mut quotas: Vec<&v1::QuotaWindow> = self
            .quotas
            .values()
            .filter(|q| q.account_key == account_key)
            .collect();
        quotas.sort_by(|a, b| {
            a.window_key
                .cmp(&b.window_key)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        let window_5h = quotas.iter().copied().find(|q| is_5h_window(&q.window_key));
        let window_7d = quotas.iter().copied().find(|q| is_7d_window(&q.window_key));
        Some(AccountSourceStatus {
            source,
            account,
            in_cooldown,
            window_5h,
            window_7d,
            quotas,
        })
    }

    pub fn needs_you_kind(req: &v1::OwnerRequest) -> NeedsYouKind {
        use v1::owner_request::Body;
        match &req.body {
            Some(Body::ModelApproval(_)) => NeedsYouKind::ModelApproval,
            Some(Body::BrowserOrigin(_)) => NeedsYouKind::BrowserOrigin,
            Some(Body::Decision(_)) => NeedsYouKind::Decision,
            Some(Body::Approval(_)) => NeedsYouKind::Approval,
            Some(Body::Escalation(_)) => NeedsYouKind::Escalation,
            Some(Body::Grant(_)) => NeedsYouKind::Grant,
            Some(Body::FailedCi(_)) => NeedsYouKind::FailedCi,
            None => NeedsYouKind::Other,
        }
    }

    pub fn open_model_approvals(&self) -> Vec<(&v1::OwnerRequest, &v1::ModelApprovalBody)> {
        self.open_requests()
            .into_iter()
            .filter_map(|req| match &req.body {
                Some(v1::owner_request::Body::ModelApproval(body)) => Some((req, body)),
                _ => None,
            })
            .collect()
    }

    pub fn open_browser_origin_approvals(
        &self,
    ) -> Vec<(&v1::OwnerRequest, &v1::BrowserOriginApprovalBody)> {
        self.open_requests()
            .into_iter()
            .filter_map(|req| match &req.body {
                Some(v1::owner_request::Body::BrowserOrigin(body)) => Some((req, body)),
                _ => None,
            })
            .collect()
    }

    pub fn active_thread_read_grants(&self, thread_id: &str) -> Vec<&v1::ThreadReadGrant> {
        self.thread_read_grants
            .values()
            .filter(|g| g.thread_id == thread_id && g.revoked_at.is_none())
            .collect()
    }

    pub fn thread_read_grants_for_grantee(&self, grantee_id: &str) -> Vec<&v1::ThreadReadGrant> {
        self.thread_read_grants
            .values()
            .filter(|g| g.grantee_id == grantee_id)
            .collect()
    }

    pub fn plan_adoption(&self, node_id: &str) -> Option<&v1::PlanAdoption> {
        self.plan_adoptions.get(node_id)
    }

    pub fn adoptions_for_agent(&self, agent_id: &str) -> Vec<&v1::PlanAdoption> {
        self.plan_adoptions
            .values()
            .filter(|a| a.agent_id == agent_id)
            .collect()
    }

    pub fn design_gate(&self, node_id: &str) -> Option<&v1::DesignGate> {
        self.design_gates.get(node_id)
    }

    pub fn design_artifact(&self, artifact_id: &str) -> Option<&v1::DesignArtifact> {
        self.design_artifacts.get(artifact_id)
    }

    pub fn design_artifacts_for_node(&self, node_id: &str) -> Vec<&v1::DesignArtifact> {
        let mut artifacts: Vec<&v1::DesignArtifact> = self
            .design_artifacts
            .values()
            .filter(|a| a.node_id == node_id)
            .collect();
        artifacts.sort_by(|a, b| {
            a.revision
                .cmp(&b.revision)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        artifacts
    }

    pub fn update_status(&self) -> Option<&v1::UpdateStatus> {
        self.update_status.as_deref()
    }

    pub fn update_phase(&self) -> Option<v1::UpdatePhase> {
        self.update_status()?
            .phase
            .and_then(|p| v1::UpdatePhase::try_from(p).ok())
    }

    pub fn has_available_update(&self) -> bool {
        self.update_status()
            .and_then(|s| s.available.as_ref())
            .is_some_and(|c| !c.version.is_empty())
    }

    pub fn has_staged_update(&self) -> bool {
        self.update_status()
            .and_then(|s| s.staged.as_ref())
            .is_some_and(|c| !c.version.is_empty())
    }

    pub fn import_items_for_manifest(&self, manifest_id: &str) -> Vec<&v1::ImportItem> {
        self.import_items
            .values()
            .filter(|i| i.manifest_id == manifest_id)
            .collect()
    }

    pub fn pr_guide(&self, pr_id: &str) -> Vec<&v1::GuideEntry> {
        let mut entries: Vec<&v1::GuideEntry> = self
            .pr_guides
            .values()
            .filter(|e| e.pr_id == pr_id)
            .collect();
        entries.sort_by(|a, b| {
            a.ordinal
                .cmp(&b.ordinal)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        entries
    }

    pub fn tab_bindings_for_mission(&self, mission_id: &str) -> Vec<&v1::BrowserTabBinding> {
        self.tab_bindings
            .values()
            .filter(|b| b.mission_id == mission_id)
            .collect()
    }

    pub fn tab_bindings_for_actor(&self, actor_id: &str) -> Vec<&v1::BrowserTabBinding> {
        self.tab_bindings
            .values()
            .filter(|b| b.actor_id == actor_id)
            .collect()
    }
}

/// Rows of one snapshot page set, applied atomically with the buffered deltas.
#[allow(clippy::large_enum_variant)]
enum Loaded {
    Change(Change),
    Policy(v1::FallbackPolicy),
    Harness(v1::Harness),
    Model(v1::Model),
    Pool(v1::Pool),
    FileLock(v1::FileLock),
    UsageSample(v1::UsageSample),
    UsagePagesComplete(bool),
    AccountSources(Vec<v1::AccountSource>, bool),
    ImportManifests(Vec<v1::ImportManifest>, bool),
    ThreadReadGrants(Vec<v1::ThreadReadGrant>, bool),
    TabBindings(Vec<v1::BrowserTabBinding>, bool),
    UpdateStatus(v1::UpdateStatus),
}

struct State {
    view: StoreSnapshot,
    table: InterestTable,
    commands: BTreeMap<String, Command>,
    seen: BTreeSet<String>,
    seen_order: VecDeque<String>,
    roi_requests: u64,
    roi_applied: BTreeMap<String, u64>,
}

impl State {
    fn begin_roi_request(&mut self) -> u64 {
        self.roi_requests += 1;
        self.roi_requests
    }

    /// Stores `summary` unless a later-issued request for the mission already landed; returns whether it did.
    fn apply_roi_summary(
        &mut self,
        mission_id: &str,
        generation: u64,
        summary: v1::MissionRoiSummary,
    ) -> bool {
        if self
            .roi_applied
            .get(mission_id)
            .is_some_and(|&stored| generation < stored)
        {
            return false;
        }
        self.roi_applied.insert(mission_id.to_owned(), generation);
        Arc::make_mut(&mut self.view.roi_summaries).insert(mission_id.to_owned(), summary);
        true
    }

    fn note_request_event(&mut self, id: &str) {
        if self.seen.insert(id.to_owned()) {
            self.seen_order.push_back(id.to_owned());
            while self.seen_order.len() > SEEN_EVENT_IDS {
                if let Some(old) = self.seen_order.pop_front() {
                    self.seen.remove(&old);
                }
            }
        }
    }

    fn apply_event(&mut self, event: v1::Event) {
        let Some(change) = event.change else { return };
        if let Some(id) = event.client_request_id.as_deref()
            && !matches!(change, Change::Receipt(_))
        {
            self.note_request_event(id);
            if self.view.pending.contains_key(id) {
                Arc::make_mut(&mut self.view.pending).remove(id);
            }
        }
        // A refused row is counted and marked stale on the view; the stream keeps applying.
        let _ = self.view.apply_change_with_seen(change, &mut self.seen);
    }
}

struct Link {
    session: u64,
    outbound: Option<mpsc::Sender<v1::ClientFrame>>,
    closed: bool,
    supervising: bool,
}

struct Inner {
    client: Arc<dyn AkortClient>,
    scope: DeviceScope,
    storage: Arc<dyn DeviceStorage>,
    state: Mutex<State>,
    published: RwLock<Arc<StoreSnapshot>>,
    revision: watch::Sender<u64>,
    link: Mutex<Link>,
    wake: Notify,
}

/// Reactive snapshot + event-delta reducer over any `AkortClient`; one per paired environment, shared by every window.
#[derive(Clone)]
pub struct AkortStore {
    inner: Arc<Inner>,
}

impl AkortStore {
    pub fn new(client: Arc<dyn AkortClient>, scope: DeviceScope) -> Self {
        Self::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()))
    }

    pub fn with_storage(
        client: Arc<dyn AkortClient>,
        scope: DeviceScope,
        storage: Arc<dyn DeviceStorage>,
    ) -> Self {
        let view = StoreSnapshot {
            environment_id: scope.environment_id.clone(),
            ..Default::default()
        };
        let (revision, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                client,
                storage,
                state: Mutex::new(State {
                    table: InterestTable::new(scope.environment_id.clone()),
                    view: view.clone(),
                    commands: BTreeMap::new(),
                    seen: BTreeSet::new(),
                    seen_order: VecDeque::new(),
                    roi_requests: 0,
                    roi_applied: BTreeMap::new(),
                }),
                scope,
                published: RwLock::new(Arc::new(view)),
                revision,
                link: Mutex::new(Link {
                    session: 0,
                    outbound: None,
                    closed: false,
                    supervising: false,
                }),
                wake: Notify::new(),
            }),
        }
    }

    pub fn client(&self) -> Arc<dyn AkortClient> {
        self.inner.client.clone()
    }

    pub fn scope(&self) -> &DeviceScope {
        &self.inner.scope
    }

    /// The latest complete projection; cheap to clone and safe to hold across frames.
    pub fn snapshot(&self) -> Arc<StoreSnapshot> {
        self.inner.published.read().clone()
    }

    /// Revision notifications for GPUI `Entity<AkortStore>` or UniFFI observers; no polling or idle repaint.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.inner.revision.subscribe()
    }

    /// Resolves with the first snapshot satisfying `pred`, waiting on change notifications only.
    pub fn wait_for(
        &self,
        pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
    ) -> Rpc<Arc<StoreSnapshot>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let mut rx = inner.revision.subscribe();
            loop {
                let snapshot = inner.published.read().clone();
                if pred(&snapshot) {
                    return Ok(snapshot);
                }
                rx.changed().await.map_err(|_| ClientError::Closed)?;
            }
        })
    }

    /// Starts the per-environment transport supervisor; reconnects with jittered capped backoff.
    pub fn start(&self) {
        {
            let mut link = self.inner.link.lock();
            link.closed = false;
            if std::mem::replace(&mut link.supervising, true) {
                return;
            }
        }
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            supervise(weak.clone()).await;
            if let Some(inner) = weak.upgrade() {
                inner.link.lock().supervising = false;
            }
        });
    }

    /// Closes the environment stream. Agents keep running on their host.
    pub fn close(&self) {
        let mut link = self.inner.link.lock();
        link.closed = true;
        link.outbound = None;
        drop(link);
        self.inner.set_connection(ConnectionState::Closed);
        self.inner.wake.notify_one();
    }

    /// Explicit Retry, network-up or foreground: drop the current stream and reconnect immediately.
    pub fn reconnect_now(&self) {
        self.inner.link.lock().outbound = None;
        self.inner.wake.notify_one();
    }

    /// Registers (or replaces) an interest; its snapshot loads at the server's cut and later deltas apply in order.
    pub fn open_interest(&self, spec: InterestSpec) {
        let frame = {
            let mut state = self.inner.state.lock();
            let frame = state.table.subscribe(spec);
            self.inner.publish(&mut state);
            frame
        };
        self.inner.send(frame);
    }

    pub fn close_interest(&self, interest_id: &str) {
        let frame = {
            let mut state = self.inner.state.lock();
            let frame = state.table.close(interest_id);
            self.inner.publish(&mut state);
            frame
        };
        if let Some(frame) = frame {
            self.inner.send(frame);
        }
    }

    /// Opens the environment-wide interest covering missions, waves, requests, plan, PRs, routing, machines and recovery.
    pub fn open_environment_interest(&self) {
        self.open_interest(InterestSpec {
            interest_id: "environment".to_owned(),
            collection: Collection::All,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        });
    }

    pub fn set_draft(&self, thread_id: &str, text: &str) {
        let mut state = self.inner.state.lock();
        let drafts = Arc::make_mut(&mut state.view.drafts);
        if text.is_empty() {
            drafts.remove(thread_id);
        } else {
            drafts.insert(thread_id.to_owned(), text.to_owned());
        }
        self.inner.publish(&mut state);
    }

    /// Hides the banner without authorizing execution; the batch stays accessible.
    pub fn dismiss_recovery(&self, recovery_id: &str) {
        let mut state = self.inner.state.lock();
        Arc::make_mut(&mut state.view.dismissed_recoveries).insert(recovery_id.to_owned());
        self.inner.publish(&mut state);
    }

    /// Merges attempt outcomes per lead only; never touches the confirmed `RecoveryBatch` or banner count.
    pub fn merge_resume_outcomes(&self, response: &v1::ResumeAllResponse) {
        let mut state = self.inner.state.lock();
        let outcomes = Arc::make_mut(&mut state.view.recovery_outcomes);
        for outcome in &response.outcomes {
            outcomes.insert(
                (response.recovery_id.clone(), outcome.lead_id.clone()),
                outcome.clone(),
            );
        }
        self.inner.publish(&mut state);
    }

    pub fn receipt(&self, query: v1::ReceiptQuery) -> Rpc<v1::ReceiptLookup> {
        self.inner.client.get_receipt(query)
    }

    /// Submits any receipt-returning write through the outbox.
    pub fn submit(&self, command: Command) -> Rpc<v1::Receipt> {
        Inner::submit(self.inner.clone(), command, PendingPreview::None)
    }

    /// Reconciles every intent whose outcome is unknown via `GetReceipt` on the same environment and device.
    pub fn reconcile_pending(&self) -> Rpc<Vec<v1::Receipt>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let ids: Vec<String> = {
                let state = inner.state.lock();
                state
                    .view
                    .pending
                    .values()
                    .filter(|p| p.phase == PendingPhase::Unknown)
                    .map(|p| p.client_request_id.clone())
                    .collect()
            };
            let mut out = Vec::new();
            for id in ids {
                out.push(Inner::reconcile(inner.clone(), id).await?);
            }
            Ok(out)
        })
    }

    /// Restores persisted intents after restart and reconciles each one by receipt before any resend.
    pub fn restore_outbox(&self) -> Rpc<Vec<v1::Receipt>> {
        let inner = self.inner.clone();
        let store = self.clone();
        Box::pin(async move {
            let local = inner.storage.load(inner.scope.clone()).await?;
            {
                let mut state = inner.state.lock();
                for intent in local.intents.values() {
                    let Some(command) = Command::decode(&intent.method, &intent.payload) else {
                        continue;
                    };
                    let pending = PendingCommand {
                        client_request_id: intent.client_request_id.clone(),
                        method: command.method(),
                        target: command.meta().and_then(|m| m.target.clone()),
                        phase: PendingPhase::Unknown,
                        preview: PendingPreview::None,
                    };
                    Arc::make_mut(&mut state.view.pending)
                        .insert(intent.client_request_id.clone(), pending);
                    state
                        .commands
                        .insert(intent.client_request_id.clone(), command);
                }
                inner.publish(&mut state);
            }
            store.reconcile_pending().await
        })
    }

    fn target(&self) -> v1::Target {
        v1::Target {
            environment_id: self.inner.scope.environment_id.clone(),
            ..Default::default()
        }
    }

    fn meta(&self, target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: String::new(),
            target: Some(target),
            expected_revision,
            device_id: self.inner.scope.device_id.clone(),
        })
    }

    /// Seals bytes environment-wide; prefer `stage_for` with the consuming command's target.
    pub fn stage(&self, purpose: v1::StagePurpose, bytes: Vec<u8>) -> Rpc<v1::Ref> {
        self.stage_for(purpose, self.target(), bytes)
    }

    /// Seals bytes through `StageBatch` chunks consumable only by this principal's commands for `target`.
    pub fn stage_for(
        &self,
        purpose: v1::StagePurpose,
        target: v1::Target,
        bytes: Vec<u8>,
    ) -> Rpc<v1::Ref> {
        let store = self.clone();
        Box::pin(async move {
            let batch_id = akort_proto::new_request_id();
            let digest = staging::digest(&bytes);
            let chunks: Vec<&[u8]> = if bytes.is_empty() {
                vec![&[][..]]
            } else {
                bytes.chunks(MAX_STAGE_CHUNK).collect()
            };
            let last = chunks.len() - 1;
            let mut sealed = None;
            for (ordinal, chunk) in chunks.into_iter().enumerate() {
                let request = v1::StageBatchRequest {
                    meta: store.meta(target.clone(), 0),
                    batch_id: batch_id.clone(),
                    purpose: Some(purpose as i32),
                    ordinal: ordinal as u64,
                    digest: digest.clone(),
                    chunk: chunk.to_vec(),
                    final_chunk: ordinal == last,
                };
                let receipt = store.submit(Command::StageBatch(request)).await?;
                if receipt.phase == Some(v1::ReceiptPhase::Rejected as i32) {
                    return Err(ClientError::InvalidArgument(format!(
                        "staging rejected: {:?}",
                        receipt.issue
                    )));
                }
                sealed = receipt.result;
            }
            sealed
                .ok_or_else(|| ClientError::InvalidArgument("staging returned no reference".into()))
        })
    }

    fn thread_target(&self, thread_id: &str) -> v1::Target {
        let snapshot = self.snapshot();
        let entity_id = snapshot
            .agent_by_thread(thread_id)
            .map(|a| rid(&a.r#ref).to_owned());
        let mission_id = entity_id
            .as_deref()
            .and_then(|id| snapshot.agent_mission(id));
        v1::Target {
            mission_id,
            thread_id: Some(thread_id.to_owned()),
            entity_id,
            ..self.target()
        }
    }

    pub fn queue_message(&self, thread_id: &str, text: &str) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let (thread_id, text) = (thread_id.to_owned(), text.to_owned());
        Box::pin(async move {
            let target = store.thread_target(&thread_id);
            let stage_target = if target.mission_id.is_some() && target.entity_id.is_some() {
                target.clone()
            } else {
                store.target()
            };
            let message_ref = store
                .stage_for(
                    v1::StagePurpose::MessageBody,
                    stage_target,
                    text.clone().into_bytes(),
                )
                .await?;
            let request = v1::QueueRequest {
                meta: store.meta(target, 0),
                message_ref: Some(message_ref),
            };
            Inner::submit(
                store.inner.clone(),
                Command::Queue(request),
                PendingPreview::Queue { thread_id, text },
            )
            .await
        })
    }

    pub fn send_message(&self, thread_id: &str, text: &str) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let (thread_id, text) = (thread_id.to_owned(), text.to_owned());
        Box::pin(async move {
            let target = store.thread_target(&thread_id);
            let stage_target = if target.mission_id.is_some() && target.entity_id.is_some() {
                target.clone()
            } else {
                store.target()
            };
            let message_ref = store
                .stage_for(
                    v1::StagePurpose::MessageBody,
                    stage_target,
                    text.into_bytes(),
                )
                .await?;
            let request = v1::SendRequest {
                meta: store.meta(target, 0),
                message_ref: Some(message_ref),
            };
            store.submit(Command::Send(request)).await
        })
    }

    /// Enter: sends when the agent is idle (or waiting without an armed barrier) and has no backlog.
    pub fn enter_message(&self, thread_id: &str, text: &str) -> Rpc<v1::Receipt> {
        let snapshot = self.snapshot();
        let idle = snapshot.agent_by_thread(thread_id).is_some_and(|a| {
            let agent_id = rid(&a.r#ref);
            match a.state.and_then(|s| v1::AgentState::try_from(s).ok()) {
                Some(v1::AgentState::Done | v1::AgentState::Stopped | v1::AgentState::Failed) => {
                    true
                }
                Some(v1::AgentState::Waiting) => !snapshot
                    .waves
                    .values()
                    .any(|w| w.parent_id == agent_id && w.wake_receipt.is_none()),
                _ => false,
            }
        });
        if idle && snapshot.queue_view(thread_id).is_empty() {
            self.send_message(thread_id, text)
        } else {
            self.queue_message(thread_id, text)
        }
    }

    pub fn edit_queue(&self, item_id: &str, edit: QueueEdit) -> Rpc<v1::Receipt> {
        use v1::edit_queue_request::Edit;
        let store = self.clone();
        let item_id = item_id.to_owned();
        Box::pin(async move {
            let snapshot = store.snapshot();
            let item = snapshot
                .queue
                .get(&item_id)
                .cloned()
                .ok_or_else(|| ClientError::NotFound(format!("queue item {item_id}")))?;
            let mission_id = snapshot
                .agent_by_thread(&item.thread_id)
                .and_then(|a| snapshot.agent_mission(rid(&a.r#ref)));
            let target = v1::Target {
                mission_id,
                thread_id: Some(item.thread_id.clone()),
                entity_id: Some(item_id.clone()),
                ..store.target()
            };
            let (edit, before, preview) = match edit {
                QueueEdit::Replace(text) => {
                    let r = store
                        .stage_for(
                            v1::StagePurpose::MessageBody,
                            target.clone(),
                            text.clone().into_bytes(),
                        )
                        .await?;
                    (
                        Edit::ReplaceMessageRef(r),
                        None,
                        PendingPreview::QueueEdit {
                            item_id: item_id.clone(),
                            held: None,
                            removed: false,
                            text: Some(text),
                            before_id: None,
                        },
                    )
                }
                QueueEdit::SetHeld(held) => (
                    Edit::SetHeld(held),
                    None,
                    PendingPreview::QueueEdit {
                        item_id: item_id.clone(),
                        held: Some(held),
                        removed: false,
                        text: None,
                        before_id: None,
                    },
                ),
                QueueEdit::Remove => (
                    Edit::Remove(v1::QueueRemove {}),
                    None,
                    PendingPreview::QueueEdit {
                        item_id: item_id.clone(),
                        held: None,
                        removed: true,
                        text: None,
                        before_id: None,
                    },
                ),
                QueueEdit::MoveBefore(before) => (
                    Edit::Move(v1::QueueMove {}),
                    before.clone(),
                    PendingPreview::QueueEdit {
                        item_id: item_id.clone(),
                        held: None,
                        removed: false,
                        text: None,
                        before_id: Some(before),
                    },
                ),
            };
            let request = v1::EditQueueRequest {
                meta: store.meta(target, rrev(&item.r#ref)),
                item_id,
                edit: Some(edit),
                before_id: before,
            };
            Inner::submit(store.inner.clone(), Command::EditQueue(request), preview).await
        })
    }

    /// Steers the named active turn; a stale turn is rejected and the caller keeps its draft.
    pub fn steer_agent(
        &self,
        agent_id: &str,
        turn_id: &str,
        method: v1::SteerMethod,
        text: Option<String>,
        promote_item_id: Option<String>,
    ) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let (agent_id, turn_id) = (agent_id.to_owned(), turn_id.to_owned());
        Box::pin(async move {
            let target = store.agent_target(&agent_id);
            let message_ref = match text {
                Some(text) => Some(
                    store
                        .stage_for(
                            v1::StagePurpose::MessageBody,
                            target.clone(),
                            text.into_bytes(),
                        )
                        .await?,
                ),
                None => None,
            };
            let request = v1::SteerRequest {
                meta: store.meta(target, 0),
                turn_id,
                method: Some(method as i32),
                message_ref,
                promote_item_id,
            };
            store.submit(Command::Steer(request)).await
        })
    }

    fn agent_target(&self, agent_id: &str) -> v1::Target {
        let snapshot = self.snapshot();
        v1::Target {
            entity_id: Some(agent_id.to_owned()),
            thread_id: snapshot.agents.get(agent_id).map(|a| a.thread_id.clone()),
            ..self.target()
        }
    }

    pub fn stop_agent(&self, agent_id: &str, turn_id: &str) -> Rpc<v1::Receipt> {
        let request = v1::StopAgentRequest {
            meta: self.meta(self.agent_target(agent_id), 0),
            turn_id: turn_id.to_owned(),
        };
        self.submit(Command::StopAgent(request))
    }

    fn mission_target(&self, mission_id: &str) -> v1::Target {
        v1::Target {
            mission_id: Some(mission_id.to_owned()),
            ..self.target()
        }
    }

    fn mission_revision(&self, mission_id: &str) -> u64 {
        self.snapshot()
            .missions
            .get(mission_id)
            .map_or(0, |m| rrev(&m.r#ref))
    }

    pub fn pause_tree(&self, mission_id: &str) -> Rpc<v1::Receipt> {
        let request = v1::PauseTreeRequest {
            meta: self.meta(
                self.mission_target(mission_id),
                self.mission_revision(mission_id),
            ),
        };
        self.submit(Command::PauseTree(request))
    }

    pub fn resume_tree(&self, mission_id: &str) -> Rpc<v1::Receipt> {
        let request = v1::ResumeTreeRequest {
            meta: self.meta(
                self.mission_target(mission_id),
                self.mission_revision(mission_id),
            ),
        };
        self.submit(Command::ResumeTree(request))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_mission(
        &self,
        project_id: &str,
        goal: &str,
        title: Option<String>,
        runtime_mode: v1::RuntimeMode,
        interaction_mode: v1::InteractionMode,
        worktree_policy: v1::WorktreePolicy,
        initial_route: Option<v1::RouteTarget>,
    ) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            project_id: Some(project_id.to_owned()),
            ..self.target()
        };
        let request = v1::CreateMissionRequest {
            meta: self.meta(target, 0),
            goal: goal.to_owned(),
            stages_ref: None,
            runtime_mode: Some(runtime_mode as i32),
            interaction_mode: Some(interaction_mode as i32),
            worktree_policy: Some(worktree_policy as i32),
            title,
            initial_route,
        };
        self.submit(Command::CreateMission(request))
    }

    pub fn create_thread(
        &self,
        parent_agent_id: &str,
        role_key: &str,
        route_ref: Option<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        self.spawn(parent_agent_id, role_key, route_ref)
    }

    pub fn restart_agent(&self, agent_id: &str, policy: v1::ContextPolicy) -> Rpc<v1::Receipt> {
        let request = v1::RestartAgentRequest {
            meta: self.meta(self.agent_target(agent_id), 0),
            context_policy: Some(policy as i32),
        };
        self.submit(Command::RestartAgent(request))
    }

    pub fn set_watcher(
        &self,
        watcher_or_agent_id: &str,
        action: v1::WatcherAction,
    ) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            entity_id: Some(watcher_or_agent_id.to_owned()),
            ..self.target()
        };
        let request = v1::SetWatcherRequest {
            meta: self.meta(target, 0),
            rule_ref: Some(v1::Ref {
                kind: "watcher".to_owned(),
                id: watcher_or_agent_id.to_owned(),
                revision: 0,
                environment_id: self.inner.scope.environment_id.clone(),
            }),
            action: Some(action as i32),
        };
        self.submit(Command::SetWatcher(request))
    }

    pub fn stop_all(&self, mission_id: &str) -> Rpc<v1::Receipt> {
        let revision = self.mission_revision(mission_id);
        let request = v1::StopAllRequest {
            meta: self.meta(self.mission_target(mission_id), revision),
            scope_ref: Some(v1::Ref {
                kind: "mission".to_owned(),
                id: mission_id.to_owned(),
                revision,
                environment_id: self.inner.scope.environment_id.clone(),
            }),
        };
        self.submit(Command::StopAll(request))
    }

    pub fn resume_agent(&self, agent_id: &str) -> Rpc<v1::Receipt> {
        let request = v1::ResumeAgentRequest {
            meta: self.meta(self.agent_target(agent_id), 0),
            checkpoint_ref: None,
        };
        self.submit(Command::ResumeAgent(request))
    }

    pub fn watch_pr(&self, pr_id: &str, enabled: bool) -> Rpc<v1::Receipt> {
        let revision = self
            .snapshot()
            .prs
            .get(pr_id)
            .map_or(0, |pr| rrev(&pr.r#ref));
        let target = v1::Target {
            entity_id: Some(pr_id.to_owned()),
            ..self.target()
        };
        let request = v1::WatchPrRequest {
            meta: self.meta(target, revision),
            enabled,
        };
        self.submit(Command::WatchPr(request))
    }

    pub fn approve_pr(&self, pr_id: &str, head_sha: &str) -> Rpc<v1::Receipt> {
        let revision = self
            .snapshot()
            .prs
            .get(pr_id)
            .map_or(0, |pr| rrev(&pr.r#ref));
        let target = v1::Target {
            entity_id: Some(pr_id.to_owned()),
            ..self.target()
        };
        let request = v1::ApprovePrRequest {
            meta: self.meta(target, revision),
            head_sha: head_sha.to_owned(),
        };
        self.submit(Command::ApprovePr(request))
    }

    pub fn run_ready(&self, mission_id: &str, node_ids: Vec<String>) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let mission_id = mission_id.to_owned();
        Box::pin(async move {
            let target = store.mission_target(&mission_id);
            let selection_ref = if node_ids.is_empty() {
                None
            } else {
                let snapshot = store.snapshot();
                let selection: Vec<v1::NodeRevisionPrecondition> = node_ids
                    .into_iter()
                    .map(|node_id| {
                        let expected_revision =
                            snapshot.plan_nodes.get(&node_id).map_or(0, |n| n.revision);
                        v1::NodeRevisionPrecondition {
                            node_id,
                            expected_revision,
                        }
                    })
                    .collect();
                Some(
                    store
                        .stage_for(
                            v1::StagePurpose::RunSelection,
                            target.clone(),
                            staging::encode_rows(&selection),
                        )
                        .await?,
                )
            };
            let request = v1::RunReadyRequest {
                meta: store.meta(target, store.mission_revision(&mission_id)),
                selection_ref,
            };
            store.submit(Command::RunReady(request)).await
        })
    }

    pub fn connect_account(
        &self,
        harness_key: &str,
        account_id: &str,
        pool_key: Option<&str>,
    ) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            entity_id: pool_key.map(str::to_owned),
            ..self.target()
        };
        let request = v1::ConnectAccountRequest {
            meta: self.meta(target, 0),
            host_profile_ref: Some(v1::Ref {
                kind: harness_key.to_owned(),
                id: account_id.to_owned(),
                revision: 0,
                environment_id: self.inner.scope.environment_id.clone(),
            }),
        };
        self.submit(Command::ConnectAccount(request))
    }

    pub fn set_agent_route(
        &self,
        agent_id: &str,
        target_route: v1::RouteTarget,
        context_policy: v1::ContextPolicy,
        apply_timing: v1::RouteApplyTiming,
        target_account_key: Option<String>,
    ) -> Rpc<v1::Receipt> {
        let expected_generation = self
            .snapshot()
            .pins
            .get(agent_id)
            .map_or(0, |p| p.generation);
        let request = v1::SetAgentRouteRequest {
            meta: self.meta(self.agent_target(agent_id), 0),
            agent_id: agent_id.to_owned(),
            target_route: Some(target_route),
            context_policy: Some(context_policy as i32),
            apply_timing: Some(apply_timing as i32),
            expected_generation,
            target_account_key,
        };
        self.submit(Command::SetAgentRoute(request))
    }

    pub fn answer_request(&self, request_id: &str, answer: v1::RequestAnswer) -> Rpc<v1::Receipt> {
        let revision = self
            .snapshot()
            .requests
            .get(request_id)
            .map_or(0, |r| rrev(&r.r#ref));
        let target = v1::Target {
            entity_id: Some(request_id.to_owned()),
            ..self.target()
        };
        let request = v1::AnswerRequestRequest {
            meta: self.meta(target, revision),
            request_id: request_id.to_owned(),
            answer: Some(answer),
        };
        self.submit(Command::AnswerRequest(request))
    }

    pub fn triage_finding(
        &self,
        finding_id: &str,
        disposition: v1::TriageDisposition,
        reason: Option<String>,
        prerequisite: Option<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        let snapshot = self.snapshot();
        let finding = snapshot.findings.get(finding_id);
        let target = v1::Target {
            entity_id: Some(finding_id.to_owned()),
            node_id: finding.map(|f| f.lane_id.clone()),
            ..self.target()
        };
        let request = v1::TriageFindingRequest {
            meta: self.meta(target, finding.map_or(0, |f| rrev(&f.r#ref))),
            disposition: Some(disposition as i32),
            reason,
            revisit_when: None,
            assignee: None,
            prerequisite,
        };
        let preview = PendingPreview::Triage {
            finding_id: finding_id.to_owned(),
            disposition,
        };
        Inner::submit(self.inner.clone(), Command::TriageFinding(request), preview)
    }

    fn node_target(&self, node_id: &str) -> (v1::Target, u64) {
        let revision = self
            .snapshot()
            .plan_nodes
            .get(node_id)
            .map_or(0, |n| n.revision);
        (
            v1::Target {
                node_id: Some(node_id.to_owned()),
                ..self.target()
            },
            revision,
        )
    }

    pub fn review_submit(
        &self,
        node_id: &str,
        reviewed_sha: &str,
        review_slot_id: &str,
        verdict: v1::ReviewVerdict,
    ) -> Rpc<v1::Receipt> {
        let generation = self
            .snapshot()
            .plan_nodes
            .get(node_id)
            .map_or(0, |n| n.review_generation);
        let (target, revision) = self.node_target(node_id);
        let request = v1::ReviewSubmitRequest {
            meta: self.meta(target, revision),
            reviewed_sha: reviewed_sha.to_owned(),
            review_slot_id: review_slot_id.to_owned(),
            review_generation: generation,
            review_round: 0,
            verdict: Some(verdict),
        };
        self.submit(Command::ReviewSubmit(request))
    }

    pub fn mark_done(&self, node_id: &str) -> Rpc<v1::Receipt> {
        let (target, revision) = self.node_target(node_id);
        self.submit(Command::MarkDone(v1::MarkDoneRequest {
            meta: self.meta(target, revision),
            attestation: None,
        }))
    }

    pub fn land_lane(&self, node_id: &str, head_sha: &str) -> Rpc<v1::Receipt> {
        let (target, revision) = self.node_target(node_id);
        let request = v1::LandLaneRequest {
            meta: self.meta(target, revision),
            head_sha: head_sha.to_owned(),
            attestation_ref: None,
        };
        self.submit(Command::LandLane(request))
    }

    /// Compacts `selection`; more than `INLINE_COMPACT_SELECTION` rows go through a staged manifest.
    pub fn compact_plan(
        &self,
        milestone_id: &str,
        selection: Vec<v1::NodeRevisionPrecondition>,
    ) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let milestone_id = milestone_id.to_owned();
        Box::pin(async move {
            let target = v1::Target {
                entity_id: Some(milestone_id.clone()),
                ..store.target()
            };
            let (selection, selection_ref) = if selection.len() > INLINE_COMPACT_SELECTION {
                let staged = store
                    .stage_for(
                        v1::StagePurpose::PlanCompactSelection,
                        target.clone(),
                        staging::encode_rows(&selection),
                    )
                    .await?;
                (Vec::new(), Some(staged))
            } else {
                (selection, None)
            };
            let request = v1::CompactPlanRequest {
                meta: store.meta(target, 0),
                milestone_id,
                selection,
                selection_ref,
            };
            store.submit(Command::CompactPlan(request)).await
        })
    }

    /// Fetches the lane gate and caches it until a plan, finding or PR change invalidates it.
    pub fn lane_gate(&self, node_id: &str) -> Rpc<v1::LaneGate> {
        let inner = self.inner.clone();
        let (target, _) = self.node_target(node_id);
        let node_id = node_id.to_owned();
        Box::pin(async move {
            let gate = inner.client.get_lane_gate(target).await?;
            let mut state = inner.state.lock();
            Arc::make_mut(&mut state.view.lane_gates).insert(node_id, gate.clone());
            inner.publish(&mut state);
            Ok(gate)
        })
    }

    /// Fetches a mission's observed ROI summary and caches it until a usage change invalidates it.
    pub fn mission_roi_summary(&self, mission_id: &str) -> Rpc<v1::MissionRoiSummary> {
        let inner = self.inner.clone();
        let target = self.mission_target(mission_id);
        let mission_id = mission_id.to_owned();
        Box::pin(async move {
            let generation = inner.state.lock().begin_roi_request();
            let summary = inner.client.get_mission_roi_summary(target).await?;
            let mut state = inner.state.lock();
            if state.apply_roi_summary(&mission_id, generation, summary.clone()) {
                inner.publish(&mut state);
            }
            Ok(summary)
        })
    }

    pub fn spawn(
        &self,
        parent_id: &str,
        role_key: &str,
        route_ref: Option<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        let request = v1::SpawnRequest {
            meta: self.meta(self.agent_target(parent_id), 0),
            parent_id: parent_id.to_owned(),
            role_key: role_key.to_owned(),
            stages_ref: None,
            route_ref,
            wave_id: None,
            expected_wave_generation: None,
            stages: Vec::new(),
            ..Default::default()
        };
        self.submit(Command::Spawn(request))
    }

    pub fn set_account_status(
        &self,
        harness_id: &str,
        account_id: &str,
        status: v1::AccountLifecycleStatus,
        drain_policy: v1::AccountDrainPolicy,
    ) -> Rpc<v1::Receipt> {
        self.submit(Command::SetAccountStatus(v1::SetAccountStatusRequest {
            harness_id: harness_id.to_owned(),
            account_id: account_id.to_owned(),
            status: Some(status as i32),
            drain_policy: Some(drain_policy as i32),
            idempotency_key: String::new(),
        }))
    }

    /// Stages the ordered chain and stores the policy; the reducer never chooses an account.
    pub fn set_fallback_policy(
        &self,
        policy: v1::FallbackPolicy,
        entries: Vec<v1::FallbackEntry>,
    ) -> Rpc<v1::Receipt> {
        let store = self.clone();
        Box::pin(async move {
            let revision = policy.r#ref.as_ref().map_or(0, |r| r.revision);
            let entries_ref = if entries.is_empty() {
                None
            } else {
                Some(
                    store
                        .stage(
                            v1::StagePurpose::FallbackChain,
                            staging::encode_rows(&entries),
                        )
                        .await?,
                )
            };
            let request = v1::SetFallbackPolicyRequest {
                meta: store.meta(store.target(), revision),
                policy: Some(policy),
                entries_ref,
            };
            store.submit(Command::SetFallbackPolicy(request)).await
        })
    }

    pub fn failback(&self, agent_id: &str, pin_generation: u64) -> Rpc<v1::Receipt> {
        let request = v1::FailbackRequest {
            meta: self.meta(self.agent_target(agent_id), 0),
            pin_generation,
        };
        self.submit(Command::Failback(request))
    }

    pub fn handoff_mission(
        &self,
        mission_id: &str,
        destination_id: &str,
        checkpoint_ref: Option<v1::Ref>,
        handoff_fence: u64,
    ) -> Rpc<v1::Receipt> {
        let request = v1::HandoffMissionRequest {
            meta: self.meta(self.mission_target(mission_id), 0),
            destination_id: destination_id.to_owned(),
            checkpoint_ref,
            handoff_fence,
        };
        self.submit(Command::HandoffMission(request))
    }

    pub fn list_recovery_leads(
        &self,
        request: v1::ListRecoveryLeadsRequest,
    ) -> Rpc<v1::ListRecoveryLeadsResponse> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let response = inner.client.list_recovery_leads(request).await?;
            let mut state = inner.state.lock();
            let leads = Arc::make_mut(&mut state.view.recovery_leads);
            for lead in &response.leads {
                leads.insert(
                    (lead.recovery_id.clone(), lead.lead_id.clone()),
                    lead.clone(),
                );
            }
            inner.publish(&mut state);
            Ok(response)
        })
    }

    /// Submits one bounded group under one key; a lost reply replays the same key to read the durable result.
    pub fn resume_all(
        &self,
        recovery_id: &str,
        lead_ids: Vec<String>,
    ) -> Rpc<v1::ResumeAllResponse> {
        let request = v1::ResumeAllRequest {
            recovery_id: recovery_id.to_owned(),
            lead_ids,
            idempotency_key: akort_proto::new_request_id(),
        };
        self.resume_all_with(request)
    }

    pub fn resume_all_with(&self, request: v1::ResumeAllRequest) -> Rpc<v1::ResumeAllResponse> {
        let store = self.clone();
        Box::pin(async move {
            let intent = PendingIntent {
                client_request_id: request.idempotency_key.clone(),
                method: "resume_all".to_owned(),
                payload: prost::Message::encode_to_vec(&request),
            };
            let mut batch = LocalBatch::new(store.inner.scope.clone());
            batch.put_intents.push(intent);
            store.inner.storage.commit(batch).await?;
            let response = match store.inner.client.resume_all(request.clone()).await {
                Err(error) if error.is_transport() => {
                    store.inner.client.resume_all(request.clone()).await?
                }
                other => other?,
            };
            let mut batch = LocalBatch::new(store.inner.scope.clone());
            batch.remove_intents.push(request.idempotency_key.clone());
            store.inner.storage.commit(batch).await?;
            store.merge_resume_outcomes(&response);
            store.refresh_recovery().await?;
            Ok(response)
        })
    }

    pub fn list_recovery_outcomes(
        &self,
        request: v1::ListRecoveryOutcomesRequest,
    ) -> Rpc<v1::ResumeAllResponse> {
        let store = self.clone();
        Box::pin(async move {
            let response = store.inner.client.list_recovery_outcomes(request).await?;
            store.merge_resume_outcomes(&response);
            Ok(response)
        })
    }

    /// Explicit Retry: refresh membership and resume only unresolved leads with fresh keys.
    pub fn retry_unresolved(&self, recovery_id: &str) -> Rpc<Vec<v1::ResumeAllResponse>> {
        let store = self.clone();
        let recovery_id = recovery_id.to_owned();
        Box::pin(async move {
            let mut unresolved = Vec::new();
            let mut token = String::new();
            loop {
                let page = store
                    .list_recovery_leads(v1::ListRecoveryLeadsRequest {
                        recovery_id: recovery_id.clone(),
                        page: Some(v1::PageRequest {
                            page_size: 0,
                            page_token: token,
                        }),
                    })
                    .await?;
                unresolved.extend(
                    page.leads
                        .into_iter()
                        .filter(|l| l.unresolved)
                        .map(|l| l.lead_id),
                );
                let info = page.page_info.unwrap_or_default();
                if !info.has_more {
                    break;
                }
                token = info.next_page_token;
            }
            let mut out = Vec::new();
            for group in unresolved.chunks(RESUME_GROUP) {
                out.push(store.resume_all(&recovery_id, group.to_vec()).await?);
            }
            Ok(out)
        })
    }

    /// Re-reads the confirmed recovery batches; stale revisions never overwrite newer ones.
    pub fn refresh_recovery(&self) -> Rpc<()> {
        let inner = self.inner.clone();
        let target = self.target();
        Box::pin(async move {
            let response = inner
                .client
                .list_recovery_batches(v1::ListRecoveryBatchesRequest {
                    window: Some(v1::Window {
                        target: Some(target),
                        ..Default::default()
                    }),
                })
                .await?;
            let mut state = inner.state.lock();
            for batch in response.rows {
                state.view.apply_recovery_batch(batch);
            }
            inner.publish(&mut state);
            Ok(())
        })
    }

    /// ⌘K: resolves the scope prefix client-side and pages hits by cursor.
    pub fn search(&self, raw_query: &str, page: v1::PageRequest) -> Rpc<v1::SearchResponse> {
        let (query, kinds) = crate::search::parse_query(raw_query);
        let request = v1::SearchRequest {
            window: Some(v1::Window {
                target: Some(self.target()),
                page: Some(page),
                ..Default::default()
            }),
            query,
            kinds: kinds.into_iter().map(|k| k as i32).collect(),
            context: Some(self.target()),
        };
        self.inner.client.search(request)
    }

    fn window(&self) -> v1::Window {
        v1::Window {
            target: Some(self.target()),
            ..Default::default()
        }
    }

    /// Submits a validated command; a builder error fails the RPC before anything reaches the outbox.
    fn submit_built(&self, built: Result<Command, ClientError>) -> Rpc<v1::Receipt> {
        match built {
            Ok(command) => self.submit(command),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    fn request_target(&self, request_id: &str) -> (v1::Target, u64) {
        let revision = self
            .snapshot()
            .requests
            .get(request_id)
            .map_or(0, |r| rrev(&r.r#ref));
        let target = v1::Target {
            entity_id: Some(request_id.to_owned()),
            ..self.target()
        };
        (target, revision)
    }

    /// Design RPCs need `node_id` and an agreeing `entity_id`.
    fn design_target(&self, node_id: &str) -> (v1::Target, u64) {
        let (target, revision) = self.node_target(node_id);
        let target = v1::Target {
            entity_id: Some(node_id.to_owned()),
            ..target
        };
        (target, revision)
    }

    pub fn refresh_account_sources(&self) -> Rpc<Vec<v1::AccountSource>> {
        let inner = self.inner.clone();
        let request = list_account_sources_request(self.window());
        Box::pin(async move {
            let r = inner.client.list_account_sources(request).await?;
            Ok(inner.install_listed(|v| &mut v.account_sources, r.rows, &r.page))
        })
    }

    pub fn model_approval_policy(
        &self,
        role_key: &str,
        model_key: &str,
    ) -> Rpc<v1::ModelApprovalPolicy> {
        let inner = self.inner.clone();
        let request = get_model_approval_policy_request(self.target(), role_key, model_key);
        Box::pin(async move {
            let policy = inner.client.get_model_approval_policy(request?).await?;
            inner.reduce(|view| view.apply_model_approval_policy(policy.clone()))?;
            Ok(policy)
        })
    }

    pub fn refresh_thread_read_grants(&self) -> Rpc<Vec<v1::ThreadReadGrant>> {
        let inner = self.inner.clone();
        let request = list_thread_read_grants_request(self.window());
        Box::pin(async move {
            let r = inner.client.list_thread_read_grants(request).await?;
            Ok(inner.install_listed(|v| &mut v.thread_read_grants, r.rows, &r.page))
        })
    }

    /// Fetches a lane inspection and caches its gate and adoption.
    pub fn lane_inspection(&self, node_id: &str) -> Rpc<v1::LaneInspection> {
        let inner = self.inner.clone();
        let (target, _) = self.node_target(node_id);
        let node_id = node_id.to_owned();
        Box::pin(async move {
            let inspection = inner.client.lane_inspect(target).await?;
            inner.reduce(|view| {
                if let Some(adoption) = inspection.adoption.clone() {
                    view.apply_plan_adoption(adoption)?;
                }
                if let Some(gate) = inspection.gate.clone() {
                    Arc::make_mut(&mut view.lane_gates).insert(node_id, gate);
                }
                Ok(())
            })?;
            Ok(inspection)
        })
    }

    /// Fetches a node's design gate and caches it with its lightweight artifact metadata.
    pub fn design_gate(&self, node_id: &str) -> Rpc<v1::DesignGate> {
        let inner = self.inner.clone();
        let (target, _) = self.design_target(node_id);
        Box::pin(async move {
            let gate = inner.client.get_design_gate(target).await?;
            inner.reduce(|view| view.apply_design_gate(gate.clone()))?;
            Ok(gate)
        })
    }

    pub fn refresh_update_status(&self) -> Rpc<v1::UpdateStatus> {
        let inner = self.inner.clone();
        let request = get_update_status_request(self.target());
        Box::pin(async move {
            let status = inner.client.get_update_status(request).await?;
            inner.reduce(|view| view.apply_update_status(status.clone()))?;
            Ok(status)
        })
    }

    pub fn refresh_imports(&self) -> Rpc<Vec<v1::ImportManifest>> {
        let inner = self.inner.clone();
        let request = v1::ListImportsRequest {
            window: Some(self.window()),
        };
        Box::pin(async move {
            let r = inner.client.list_imports(request).await?;
            Ok(inner.install_listed(|v| &mut v.import_manifests, r.rows, &r.page))
        })
    }

    /// Lists one manifest's items; a complete listing replaces that manifest's cached items.
    pub fn import_items(&self, manifest_ref: v1::Ref) -> Rpc<Vec<v1::ImportItem>> {
        let inner = self.inner.clone();
        let manifest_id = manifest_ref.id.clone();
        let request = list_import_items_request(self.window(), manifest_ref);
        Box::pin(async move {
            let r = inner.client.list_import_items(request?).await?;
            let complete = page_complete(&r.page);
            let mut state = inner.state.lock();
            let view = &mut state.view;
            let mut rows = admit_rows(r.rows, &mut view.rejected_malformed_events);
            let before = rows.len();
            rows.retain(|item| item.manifest_id == manifest_id);
            view.rejected_malformed_events = view
                .rejected_malformed_events
                .saturating_add((before - rows.len()) as u64);
            if complete {
                replace_subset_admitted(
                    &mut view.import_items,
                    |item| item.manifest_id == manifest_id,
                    rows.clone(),
                );
            } else {
                install_rows(&mut view.import_items, rows.clone(), false);
            }
            inner.publish(&mut state);
            Ok(rows)
        })
    }

    /// Lists a PR's review guide; a complete listing replaces that PR's cached entries.
    pub fn review_guide(&self, pr_id: &str) -> Rpc<Vec<v1::GuideEntry>> {
        let inner = self.inner.clone();
        let window = v1::Window {
            target: Some(v1::Target {
                entity_id: Some(pr_id.to_owned()),
                ..self.target()
            }),
            ..Default::default()
        };
        let request = list_review_guide_request(window, pr_id);
        let pr_id = pr_id.to_owned();
        Box::pin(async move {
            let r = inner.client.list_review_guide(request?).await?;
            let complete = page_complete(&r.page);
            let mut state = inner.state.lock();
            let view = &mut state.view;
            let mut rows = admit_rows(r.rows, &mut view.rejected_malformed_events);
            let before = rows.len();
            rows.retain(|entry| entry.pr_id == pr_id);
            view.rejected_malformed_events = view
                .rejected_malformed_events
                .saturating_add((before - rows.len()) as u64);
            if complete {
                view.replace_pr_guide(&pr_id, rows.clone())?;
            } else {
                install_rows(&mut view.pr_guides, rows.clone(), false);
            }
            inner.publish(&mut state);
            Ok(rows)
        })
    }

    pub fn refresh_tab_bindings(&self) -> Rpc<Vec<v1::BrowserTabBinding>> {
        let inner = self.inner.clone();
        let request = list_tab_bindings_request(self.window());
        Box::pin(async move {
            let r = inner.client.list_tab_bindings(request).await?;
            Ok(inner.install_listed(|v| &mut v.tab_bindings, r.rows, &r.page))
        })
    }

    /// A bounded transcript read for agents; refused whole if any item breaks the attachment caps. Never cached.
    pub fn list_transcript_bounded(
        &self,
        target: v1::Target,
        bounds: v1::TranscriptReadBounds,
    ) -> Rpc<v1::ListTranscriptResponse> {
        let inner = self.inner.clone();
        let window = v1::Window {
            target: Some(target),
            ..Default::default()
        };
        let request = list_transcript_bounded_request(window, bounds);
        Box::pin(async move {
            let response = inner.client.list_transcript(request?).await?;
            inner.reduce(|_| {
                response.rows.iter().try_for_each(|item| {
                    crate::sync::validate_transcript_attachments(&item.attachments)
                })
            })?;
            Ok(response)
        })
    }

    /// Streams artifact bytes straight from the peer; the snapshot never holds them.
    pub fn fetch_artifact(
        &self,
        target: v1::Target,
        artifact_id: &str,
        expected_sha256: &str,
        offset: u64,
    ) -> Rpc<ArtifactStream> {
        match fetch_artifact_request(target, artifact_id, expected_sha256, offset) {
            Ok(request) => self.inner.client.fetch_artifact(request),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    pub fn add_account_source(&self, source: v1::AccountSource) -> Rpc<v1::Receipt> {
        self.submit_built(Command::add_account_source(
            self.meta(self.target(), 0),
            source,
        ))
    }

    pub fn update_account_source(&self, source: v1::AccountSource) -> Rpc<v1::Receipt> {
        self.submit_built(Command::update_account_source(
            self.meta(self.target(), 0),
            source,
        ))
    }

    pub fn remove_account_source(&self, source_id: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::remove_account_source(
            self.meta(self.target(), 0),
            source_id,
        ))
    }

    pub fn reorder_account_sources(
        &self,
        harness_key: &str,
        source_ids: Vec<String>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::reorder_account_sources(
            self.meta(self.target(), 0),
            harness_key,
            source_ids,
        ))
    }

    pub fn set_model_approval_policy(&self, policy: v1::ModelApprovalPolicy) -> Rpc<v1::Receipt> {
        self.submit_built(Command::set_model_approval_policy(
            self.meta(self.target(), 0),
            policy,
        ))
    }

    pub fn approve_model(
        &self,
        request_id: &str,
        binding: v1::ModelApprovalBinding,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.request_target(request_id);
        self.submit_built(Command::approve_model(
            self.meta(target, revision),
            request_id,
            binding,
        ))
    }

    pub fn deny_model(&self, request_id: &str) -> Rpc<v1::Receipt> {
        let (target, revision) = self.request_target(request_id);
        self.submit_built(Command::deny_model(self.meta(target, revision), request_id))
    }

    pub fn answer_browser_origin_approval(
        &self,
        request_id: &str,
        decision: v1::ApprovalDecision,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.request_target(request_id);
        self.submit_built(Command::answer_browser_origin_approval(
            self.meta(target, revision),
            request_id,
            decision,
        ))
    }

    pub fn create_thread_read_grant(
        &self,
        thread_id: &str,
        grantee_id: &str,
        grantee_kind: v1::ThreadReadGranteeKind,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::create_thread_read_grant(
            self.meta(self.thread_target(thread_id), 0),
            thread_id,
            grantee_id,
            grantee_kind,
        ))
    }

    pub fn revoke_thread_read_grant(&self, grant_id: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::revoke_thread_read_grant(
            self.meta(self.target(), 0),
            grant_id,
        ))
    }

    pub fn adopt_agent(&self, node_id: &str, agent_id: &str) -> Rpc<v1::Receipt> {
        let (target, revision) = self.node_target(node_id);
        self.submit_built(Command::adopt_agent(self.meta(target, revision), agent_id))
    }

    /// Patches a lead's scope ledger, addressed by mission and agent.
    pub fn update_scope(
        &self,
        agent_id: &str,
        expected_revision: u64,
        patch: v1::LeadScopePatch,
    ) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            mission_id: self.snapshot().agent_mission(agent_id),
            ..self.agent_target(agent_id)
        };
        self.submit_built(Command::update_scope(
            self.meta(target, expected_revision),
            expected_revision,
            patch,
        ))
    }

    pub fn open_wave(
        &self,
        parent_id: &str,
        wave_id: &str,
        rule: Option<v1::WaveRule>,
        expected_count: Option<u64>,
        failure_policy: Option<v1::WaveFailurePolicy>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::open_wave(
            self.meta(self.agent_target(parent_id), 0),
            wave_id,
            parent_id,
            rule,
            expected_count,
            failure_policy,
        ))
    }

    pub fn seal_wave(&self, wave_id: &str, expected_generation: u64) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            entity_id: Some(wave_id.to_owned()),
            ..self.target()
        };
        self.submit_built(Command::seal_wave(
            self.meta(target, 0),
            wave_id,
            expected_generation,
        ))
    }

    pub fn notify_watcher_parent(
        &self,
        watcher_id: &str,
        watcher_generation: u64,
        trigger_key: &str,
        notification_idempotency_key: &str,
        result_ref: Option<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::notify_watcher_parent(
            self.meta(self.target(), 0),
            watcher_id,
            watcher_generation,
            trigger_key,
            notification_idempotency_key,
            result_ref,
        ))
    }

    pub fn declare_resource(&self, resource_key: &str, capacity: u32) -> Rpc<v1::Receipt> {
        self.submit_built(Command::declare_resource(
            self.meta(self.target(), 0),
            resource_key,
            capacity,
        ))
    }

    pub fn mark_done_with_attestation(
        &self,
        node_id: &str,
        attestation: v1::LaneAttestation,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.node_target(node_id);
        self.submit_built(Command::mark_done_with_attestation(
            self.meta(target, revision),
            attestation,
        ))
    }

    pub fn attach_design_path(
        &self,
        node_id: &str,
        path: &str,
        content_digest: &str,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.design_target(node_id);
        self.submit_built(Command::attach_design_path(
            self.meta(target, revision),
            path,
            content_digest,
        ))
    }

    pub fn attach_design_external(
        &self,
        node_id: &str,
        external_ref: &str,
        content_digest: &str,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.design_target(node_id);
        self.submit_built(Command::attach_design_external(
            self.meta(target, revision),
            external_ref,
            content_digest,
        ))
    }

    pub fn approve_design(
        &self,
        node_id: &str,
        artifact_revision: u64,
        content_digest: &str,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.design_target(node_id);
        self.submit_built(Command::approve_design(
            self.meta(target, revision),
            artifact_revision,
            content_digest,
        ))
    }

    pub fn revise_design(
        &self,
        node_id: &str,
        artifact_revision: u64,
        feedback: &str,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.design_target(node_id);
        self.submit_built(Command::revise_design(
            self.meta(target, revision),
            artifact_revision,
            feedback,
        ))
    }

    pub fn waive_design_gate(&self, node_id: &str, reason: &str) -> Rpc<v1::Receipt> {
        let (target, revision) = self.design_target(node_id);
        self.submit_built(Command::waive_design_gate(
            self.meta(target, revision),
            reason,
        ))
    }

    pub fn bind_tab(&self, binding: v1::BrowserTabBinding) -> Rpc<v1::Receipt> {
        let target = match binding.mission_id.as_str() {
            "" => self.target(),
            mission_id => self.mission_target(mission_id),
        };
        self.submit_built(Command::bind_tab(self.meta(target, 0), binding))
    }

    pub fn unbind_tab(&self, binding_id: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::unbind_tab(self.meta(self.target(), 0), binding_id))
    }

    pub fn revoke_bridge_token(&self, token_id: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::revoke_bridge_token(
            self.meta(self.target(), 0),
            token_id,
        ))
    }

    pub fn check_for_update(&self, manifest_url: Option<String>) -> Rpc<v1::Receipt> {
        self.submit_built(Command::check_for_update(
            self.meta(self.target(), 0),
            manifest_url,
        ))
    }

    pub fn stage_update(&self, version: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::stage_update(self.meta(self.target(), 0), version))
    }

    pub fn apply_update(
        &self,
        version: &str,
        apply_target: Option<v1::UpdateApplyTarget>,
        drain_mode: Option<v1::UpdateDrainMode>,
        grace_secs: Option<u32>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::apply_update(
            self.meta(self.target(), 0),
            version,
            apply_target,
            drain_mode,
            grace_secs,
        ))
    }

    pub fn cancel_update(&self, version: Option<String>) -> Rpc<v1::Receipt> {
        self.submit(Command::cancel_update(self.meta(self.target(), 0), version))
    }

    pub fn set_update_policy(&self, policy: v1::UpdatePolicy) -> Rpc<v1::Receipt> {
        self.submit(Command::set_update_policy(
            self.meta(self.target(), 0),
            policy,
        ))
    }

    pub fn preview_import(&self, source_ref: v1::Ref) -> Rpc<v1::Receipt> {
        self.submit_built(Command::preview_import(
            self.meta(self.target(), 0),
            source_ref,
        ))
    }

    pub fn stage_import(
        &self,
        manifest_ref: v1::Ref,
        duplicate_policy: v1::DuplicatePolicy,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::stage_import(
            self.meta(self.target(), 0),
            manifest_ref,
            duplicate_policy,
        ))
    }

    pub fn commit_import(&self, manifest_ref: v1::Ref) -> Rpc<v1::Receipt> {
        self.submit_built(Command::commit_import(
            self.meta(self.target(), 0),
            manifest_ref,
        ))
    }

    pub fn cancel_import(&self, manifest_ref: v1::Ref) -> Rpc<v1::Receipt> {
        self.submit_built(Command::cancel_import(
            self.meta(self.target(), 0),
            manifest_ref,
        ))
    }

    pub fn remove_import(&self, copy_ref: v1::Ref) -> Rpc<v1::Receipt> {
        self.submit_built(Command::remove_import(
            self.meta(self.target(), 0),
            copy_ref,
        ))
    }

    pub fn generate_guide(&self, pr_id: &str, head_sha: &str) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            entity_id: Some(pr_id.to_owned()),
            ..self.target()
        };
        self.submit_built(Command::generate_guide(self.meta(target, 0), head_sha))
    }
}

impl Inner {
    fn set_connection(&self, connection: ConnectionState) {
        let mut state = self.state.lock();
        if state.view.connection != connection {
            state.view.connection = connection;
            self.publish(&mut state);
        }
    }

    /// Runs a fallible snapshot reduction, counting a refusal, then publishes either way.
    fn reduce<T>(
        &self,
        f: impl FnOnce(&mut StoreSnapshot) -> Result<T, ClientError>,
    ) -> Result<T, ClientError> {
        let mut state = self.state.lock();
        let result = f(&mut state.view);
        let result = state.view.note_rejection(result);
        self.publish(&mut state);
        result
    }

    /// Installs one listed Wave 4 collection, replacing it when the listing is complete; returns the admitted rows.
    fn install_listed<T: BoundedRow>(
        &self,
        select: SelectRows<T>,
        rows: Vec<T>,
        page: &Option<v1::PageInfo>,
    ) -> Vec<T> {
        let mut state = self.state.lock();
        let view = &mut state.view;
        let rows = admit_rows(rows, &mut view.rejected_malformed_events);
        install_rows(select(view), rows.clone(), page_complete(page));
        self.publish(&mut state);
        rows
    }

    /// Publishes under the state lock so revisions never go backwards.
    fn publish(&self, state: &mut State) {
        state.view.revision += 1;
        state.view.interests = Arc::new(state.table.statuses());
        let snapshot = Arc::new(state.view.clone());
        let revision = snapshot.revision;
        *self.published.write() = snapshot;
        self.revision.send_replace(revision);
    }

    fn send(&self, frame: v1::ClientFrame) {
        let link = self.link.lock();
        if let Some(outbound) = &link.outbound
            && outbound.try_send(frame).is_err()
        {
            drop(link);
            self.link.lock().outbound = None;
            self.wake.notify_one();
        }
    }

    fn submit(inner: Arc<Self>, command: Command, preview: PendingPreview) -> Rpc<v1::Receipt> {
        Box::pin(async move {
            let mut command = command;
            let id = command.bind(&inner.scope.environment_id, &inner.scope.device_id);
            let mut batch = LocalBatch::new(inner.scope.clone());
            batch.put_intents.push(PendingIntent {
                client_request_id: id.clone(),
                method: command.method().to_owned(),
                payload: command.encode(),
            });
            inner.storage.commit(batch).await?;
            {
                let mut state = inner.state.lock();
                let pending = PendingCommand {
                    client_request_id: id.clone(),
                    method: command.method(),
                    target: command.meta().and_then(|m| m.target.clone()),
                    phase: PendingPhase::Sending,
                    preview,
                };
                Arc::make_mut(&mut state.view.pending).insert(id.clone(), pending);
                state.commands.insert(id.clone(), command.clone());
                inner.publish(&mut state);
            }
            match command.dispatch(inner.client.as_ref()).await {
                Ok(receipt) => {
                    inner.settle(receipt.clone()).await?;
                    Ok(receipt)
                }
                Err(error) if error.is_transport() => {
                    inner.mark_unknown(&id);
                    Inner::reconcile(inner.clone(), id).await
                }
                Err(error) => {
                    inner.forget(&id).await?;
                    Err(error)
                }
            }
        })
    }

    fn mark_unknown(&self, id: &str) {
        let mut state = self.state.lock();
        if let Some(p) = Arc::make_mut(&mut state.view.pending).get_mut(id) {
            p.phase = PendingPhase::Unknown;
        }
        self.publish(&mut state);
    }

    async fn settle(&self, receipt: v1::Receipt) -> Result<(), ClientError> {
        let id = receipt.client_request_id.clone();
        {
            let mut state = self.state.lock();
            let State { view, seen, .. } = &mut *state;
            view.reduce_receipt(receipt, seen);
            state.commands.remove(&id);
            self.publish(&mut state);
        }
        let mut batch = LocalBatch::new(self.scope.clone());
        batch.remove_intents.push(id);
        self.storage.commit(batch).await
    }

    async fn forget(&self, id: &str) -> Result<(), ClientError> {
        {
            let mut state = self.state.lock();
            Arc::make_mut(&mut state.view.pending).remove(id);
            state.commands.remove(id);
            self.publish(&mut state);
        }
        let mut batch = LocalBatch::new(self.scope.clone());
        batch.remove_intents.push(id.to_owned());
        self.storage.commit(batch).await
    }

    /// Follows a committed outcome; only explicit absence permits resending an eligible identical intent.
    fn reconcile(inner: Arc<Self>, id: String) -> Rpc<v1::Receipt> {
        Box::pin(async move {
            let lookup = inner
                .client
                .get_receipt(v1::ReceiptQuery {
                    environment_id: inner.scope.environment_id.clone(),
                    device_id: inner.scope.device_id.clone(),
                    client_request_id: id.clone(),
                })
                .await?;
            match lookup.lookup {
                Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => {
                    inner.settle(receipt.clone()).await?;
                    Ok(receipt)
                }
                Some(v1::receipt_lookup::Lookup::Absent(_)) => {
                    let command = inner.state.lock().commands.get(&id).cloned();
                    match command {
                        Some(command) if command.resend_eligible() => {
                            let receipt = command.dispatch(inner.client.as_ref()).await?;
                            inner.settle(receipt.clone()).await?;
                            Ok(receipt)
                        }
                        _ => Err(ClientError::Transport(format!(
                            "outcome of {id} unknown; held for validation"
                        ))),
                    }
                }
                None => Err(ClientError::IncompatibleProtocol(
                    "empty receipt lookup".into(),
                )),
            }
        })
    }

    async fn open_stream(self: &Arc<Self>) -> Result<(u64, Inbound), ClientError> {
        let (tx, rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (tx, inbound) = match self.client.sync_events(ReceiverStream::new(rx)).await {
            Ok(inbound) => (tx, inbound),
            Err(ClientError::Unauthorized(_)) => {
                let (retry_tx, retry_rx) = mpsc::channel(OUTBOUND_CAPACITY);
                let inbound = self
                    .client
                    .sync_events(ReceiverStream::new(retry_rx))
                    .await?;
                (retry_tx, inbound)
            }
            Err(error) => return Err(error),
        };
        let session = {
            let mut link = self.link.lock();
            if link.closed {
                return Err(ClientError::Closed);
            }
            link.session += 1;
            link.outbound = Some(tx);
            link.session
        };
        let frames = {
            let mut state = self.state.lock();
            let frames = state.table.reconnect();
            state.view.connection = ConnectionState::Live;
            self.publish(&mut state);
            frames
        };
        for frame in frames {
            self.send(frame);
        }
        Ok((session, inbound))
    }

    async fn handle_frame(self: &Arc<Self>, frame: v1::ServerFrame) {
        let actions = {
            let mut state = self.state.lock();
            let actions = state.table.on_frame(frame);
            if actions.is_empty() {
                self.publish(&mut state);
            }
            actions
        };
        for action in actions {
            self.run_action(action).await;
        }
    }

    async fn run_action(self: &Arc<Self>, action: SyncAction) {
        match action {
            SyncAction::LoadSnapshot {
                interest_id,
                generation,
                cut,
            } => {
                let inner = self.clone();
                tokio::spawn(
                    async move { inner.load_snapshot(interest_id, generation, cut).await },
                );
            }
            SyncAction::Apply {
                interest_id,
                generation,
                cursor,
                events,
            } => {
                {
                    let mut state = self.state.lock();
                    if !state.table.is_current(&interest_id, generation) {
                        return;
                    }
                    for event in events {
                        state.apply_event(event);
                    }
                    self.publish(&mut state);
                }
                self.commit_cursor(&interest_id, generation, cursor).await;
            }
            SyncAction::Send(frame) => self.send(*frame),
        }
    }

    /// Persists the applied cursor, then acknowledges if the generation is still current.
    async fn commit_cursor(&self, interest_id: &str, generation: u64, cursor: u64) {
        let epoch = self
            .state
            .lock()
            .table
            .epoch()
            .unwrap_or_default()
            .to_owned();
        let mut batch = LocalBatch::new(self.scope.clone());
        batch.put_cursors.push(AppliedCursor {
            interest_id: interest_id.to_owned(),
            stream_epoch: epoch,
            cursor,
        });
        if self.storage.commit(batch).await.is_err() {
            return;
        }
        let ack = {
            let mut state = self.state.lock();
            let ack = state.table.committed(interest_id, generation, cursor);
            self.publish(&mut state);
            ack
        };
        if let Some(ack) = ack {
            self.send(ack);
        }
    }

    async fn load_snapshot(self: Arc<Self>, interest_id: String, generation: u64, cut: u64) {
        let Some(spec) = self.state.lock().table.spec(&interest_id).cloned() else {
            return;
        };
        let epoch = self.state.lock().table.epoch().map(str::to_owned);
        let authoritative = spec.filter.is_empty() && spec.target.entity_id.is_none();
        let loaded = match self.fetch(&spec, cut, epoch).await {
            Ok(loaded) => loaded,
            Err(_) => {
                let frame = self.state.lock().table.rebase(&interest_id);
                if let Some(frame) = frame {
                    self.send(frame);
                }
                return;
            }
        };
        let cursor = {
            let mut state = self.state.lock();
            let (rows, at) = loaded;
            if let Some(epoch) = at.as_ref().map(|c| c.stream_epoch.clone()) {
                state.table.observe_epoch(&epoch);
            }
            let Some(SyncAction::Apply { cursor, events, .. }) =
                state.table.snapshot_installed(&interest_id, generation)
            else {
                return;
            };
            for row in rows {
                match row {
                    Loaded::Change(change) => {
                        let State { view, seen, .. } = &mut *state;
                        let _ = view.apply_change_with_seen(change, seen);
                    }
                    Loaded::Policy(policy) => {
                        let (id, rev) = (rid(&policy.r#ref).to_owned(), rrev(&policy.r#ref));
                        upsert(&mut state.view.policies, &id, rev, policy, |x| {
                            rrev(&x.r#ref)
                        });
                    }
                    Loaded::Harness(harness) => {
                        let id = if rid(&harness.r#ref).is_empty() {
                            harness.harness_key.clone()
                        } else {
                            rid(&harness.r#ref).to_owned()
                        };
                        let rev = rrev(&harness.r#ref);
                        upsert(&mut state.view.harnesses, &id, rev, harness, |x| {
                            rrev(&x.r#ref)
                        });
                    }
                    Loaded::Model(model) => {
                        let id = if rid(&model.r#ref).is_empty() {
                            format!("{}/{}", model.harness_key, model.model_key)
                        } else {
                            rid(&model.r#ref).to_owned()
                        };
                        let rev = rrev(&model.r#ref);
                        upsert(&mut state.view.models, &id, rev, model, |x| rrev(&x.r#ref));
                    }
                    Loaded::Pool(pool) => {
                        let id = if rid(&pool.r#ref).is_empty() {
                            pool.pool_key.clone()
                        } else {
                            rid(&pool.r#ref).to_owned()
                        };
                        let rev = rrev(&pool.r#ref);
                        upsert(&mut state.view.pools, &id, rev, pool, |x| rrev(&x.r#ref));
                    }
                    Loaded::FileLock(lock) => {
                        let id = if rid(&lock.r#ref).is_empty() {
                            format!("{}:{}", lock.repo_id, lock.canonical_path)
                        } else {
                            rid(&lock.r#ref).to_owned()
                        };
                        let rev = rrev(&lock.r#ref);
                        upsert(&mut state.view.file_locks, &id, rev, lock, |x| {
                            rrev(&x.r#ref)
                        });
                    }
                    Loaded::UsageSample(sample) => {
                        let id = if rid(&sample.r#ref).is_empty() {
                            sample.event_id.clone()
                        } else {
                            rid(&sample.r#ref).to_owned()
                        };
                        let rev = rrev(&sample.r#ref);
                        upsert(&mut state.view.usage_samples, &id, rev, sample, |x| {
                            rrev(&x.r#ref)
                        });
                    }
                    Loaded::UsagePagesComplete(complete) => {
                        state.view.usage_pages_complete = complete;
                    }
                    Loaded::AccountSources(rows, complete) => state.view.hydrate(
                        |v| &mut v.account_sources,
                        rows,
                        complete && authoritative,
                    ),
                    Loaded::ImportManifests(rows, complete) => state.view.hydrate(
                        |v| &mut v.import_manifests,
                        rows,
                        complete && authoritative,
                    ),
                    Loaded::ThreadReadGrants(rows, complete) => state.view.hydrate(
                        |v| &mut v.thread_read_grants,
                        rows,
                        complete && authoritative,
                    ),
                    Loaded::TabBindings(rows, complete) => {
                        state
                            .view
                            .hydrate(|v| &mut v.tab_bindings, rows, complete && authoritative)
                    }
                    Loaded::UpdateStatus(status) => {
                        let applied = state.view.apply_update_status(status);
                        let _ = state.view.note_rejection(applied);
                    }
                }
            }
            for event in events {
                state.apply_event(event);
            }
            self.publish(&mut state);
            cursor
        };
        self.commit_cursor(&interest_id, generation, cursor).await;
    }

    async fn fetch(
        &self,
        spec: &InterestSpec,
        cut: u64,
        epoch: Option<String>,
    ) -> Result<(Vec<Loaded>, Option<v1::Cursor>), ClientError> {
        let mut target = spec.target.clone();
        if target.environment_id.is_empty() {
            target.environment_id = self.scope.environment_id.clone();
        }
        let window = |direction: v1::Direction| {
            Some(v1::Window {
                target: Some(target.clone()),
                page: Some(v1::PageRequest {
                    page_size: spec.page_size,
                    page_token: String::new(),
                }),
                at: Some(v1::Cursor {
                    environment_id: target.environment_id.clone(),
                    stream_epoch: epoch.clone().unwrap_or_default(),
                    cursor: cut,
                }),
                anchor_id: None,
                direction: Some(direction as i32),
                filter: spec.filter.clone(),
            })
        };
        let fwd = || window(v1::Direction::Forward);
        let client = &self.client;
        let mut rows = Vec::new();
        let mut at = None;
        let collections: Vec<Collection> = match spec.collection {
            Collection::All => vec![
                Collection::Missions,
                Collection::Waves,
                Collection::Requests,
                Collection::Plan,
                Collection::Prs,
                Collection::Routing,
                Collection::Environments,
                Collection::Recovery,
            ],
            other => vec![other],
        };
        for collection in collections {
            match collection {
                Collection::Missions => {
                    let r = client
                        .list_missions(v1::ListMissionsRequest { window: fwd() })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::Mission(x))),
                    );
                    if let Some(r) = optional(
                        client
                            .list_imports(v1::ListImportsRequest { window: fwd() })
                            .await,
                    )? {
                        rows.push(Loaded::ImportManifests(r.rows, page_complete(&r.page)));
                    }
                    if let Some(window) = fwd()
                        && let Some(r) = optional(
                            client
                                .list_thread_read_grants(list_thread_read_grants_request(window))
                                .await,
                        )?
                    {
                        rows.push(Loaded::ThreadReadGrants(r.rows, page_complete(&r.page)));
                    }
                }
                Collection::Agents => {
                    let root = target.entity_id.clone().unwrap_or_default();
                    let r = client
                        .list_subtree(v1::ListSubtreeRequest {
                            window: fwd(),
                            root_id: root,
                            min_depth: 0,
                            max_depth: 0,
                        })
                        .await?;
                    at = r.at;
                    rows.extend(r.rows.into_iter().map(|x| Loaded::Change(Change::Agent(x))));
                }
                Collection::Waves => {
                    let r = client
                        .list_waves(v1::ListWavesRequest { window: fwd() })
                        .await?;
                    at = r.at;
                    rows.extend(r.rows.into_iter().map(|x| Loaded::Change(Change::Wave(x))));
                }
                Collection::Queue => {
                    let r = client
                        .list_queue(v1::ListQueueRequest { window: fwd() })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::QueueItem(x))),
                    );
                }
                Collection::Transcript => {
                    let r = client
                        .list_transcript(v1::ListTranscriptRequest {
                            window: window(v1::Direction::Backward),
                            bounds: None,
                        })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::TranscriptItem(x))),
                    );
                }
                Collection::Requests => {
                    let r = client
                        .list_requests(v1::ListRequestsRequest { window: fwd() })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::OwnerRequest(x))),
                    );
                }
                Collection::Plan => {
                    let r = client
                        .list_nodes(v1::ListNodesRequest { window: fwd() })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::PlanNode(x))),
                    );
                    let r = client
                        .list_edges(v1::ListEdgesRequest { window: fwd() })
                        .await?;
                    rows.extend(r.rows.into_iter().map(|x| Loaded::Change(Change::Edge(x))));
                    let r = client
                        .list_findings(v1::ListFindingsRequest { window: fwd() })
                        .await?;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::Finding(x))),
                    );
                    let r = client
                        .list_file_locks(v1::ListFileLocksRequest {
                            window: fwd(),
                            repo_id: String::new(),
                        })
                        .await?;
                    rows.extend(r.rows.into_iter().map(Loaded::FileLock));
                }
                Collection::Prs => {
                    let r = client
                        .list_prs(v1::ListPrsRequest { window: fwd() })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::PullRequest(x))),
                    );
                }
                Collection::Routing => {
                    let r = client
                        .list_accounts(v1::ListAccountsRequest {
                            window: fwd(),
                            harness_key: None,
                            pool_key: None,
                        })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::Account(x))),
                    );
                    let r = client
                        .list_pins(v1::ListPinsRequest {
                            window: fwd(),
                            account_key: None,
                            agent_id: None,
                        })
                        .await?;
                    rows.extend(r.rows.into_iter().map(|x| Loaded::Change(Change::Pin(x))));
                    let r = client
                        .list_policies(v1::ListPoliciesRequest { window: fwd() })
                        .await?;
                    rows.extend(r.rows.into_iter().map(Loaded::Policy));
                    let r = client
                        .list_route_history(v1::ListRouteHistoryRequest {
                            window: fwd(),
                            agent_id: None,
                        })
                        .await?;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::RouteEvent(x))),
                    );
                    let r = client
                        .list_quotas(v1::ListQuotasRequest {
                            window: fwd(),
                            account_key: String::new(),
                        })
                        .await?;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::QuotaWindow(x))),
                    );
                    let r = client
                        .list_harnesses(v1::ListHarnessesRequest { window: fwd() })
                        .await?;
                    rows.extend(r.rows.into_iter().map(Loaded::Harness));
                    let r = client
                        .list_models(v1::ListModelsRequest {
                            window: fwd(),
                            harness_key: None,
                        })
                        .await?;
                    rows.extend(r.rows.into_iter().map(Loaded::Model));
                    let r = client
                        .list_pools(v1::ListPoolsRequest {
                            window: fwd(),
                            harness_key: None,
                        })
                        .await?;
                    rows.extend(r.rows.into_iter().map(Loaded::Pool));
                    const MAX_USAGE_PAGES: usize = 256;
                    let mut page_token = String::new();
                    let mut pages_fetched = 0usize;
                    let mut usage_complete = false;
                    while pages_fetched < MAX_USAGE_PAGES {
                        let mut usage_window = fwd();
                        if !page_token.is_empty()
                            && let Some(page) = usage_window.as_mut().and_then(|w| w.page.as_mut())
                        {
                            page.page_token = page_token.clone();
                        }
                        let r = client
                            .list_usage(v1::ListUsageRequest {
                                window: usage_window,
                                account_key: None,
                            })
                            .await?;
                        rows.extend(r.rows.into_iter().map(Loaded::UsageSample));
                        pages_fetched += 1;
                        match r.page {
                            Some(info) if info.has_more && !info.next_page_token.is_empty() => {
                                if info.next_page_token == page_token {
                                    break;
                                }
                                page_token = info.next_page_token;
                            }
                            Some(info) if info.has_more => break,
                            _ => {
                                usage_complete = true;
                                break;
                            }
                        }
                    }
                    rows.push(Loaded::UsagePagesComplete(usage_complete));
                    if let Some(window) = fwd()
                        && let Some(r) = optional(
                            client
                                .list_account_sources(list_account_sources_request(window))
                                .await,
                        )?
                    {
                        rows.push(Loaded::AccountSources(r.rows, page_complete(&r.page)));
                    }
                }
                Collection::Environments => {
                    let r = client
                        .list_environments(v1::ListEnvironmentsRequest { window: fwd() })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::Environment(x))),
                    );
                    let r = client
                        .list_routes(v1::ListRoutesRequest { window: fwd() })
                        .await?;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::ConnectionRoute(x))),
                    );
                    if let Some(status) = optional(
                        client
                            .get_update_status(get_update_status_request(target.clone()))
                            .await,
                    )? {
                        rows.push(Loaded::UpdateStatus(status));
                    }
                    if let Some(window) = fwd()
                        && let Some(r) = optional(
                            client
                                .list_tab_bindings(list_tab_bindings_request(window))
                                .await,
                        )?
                    {
                        rows.push(Loaded::TabBindings(r.rows, page_complete(&r.page)));
                    }
                }
                Collection::Recovery => {
                    let r = client
                        .list_recovery_batches(v1::ListRecoveryBatchesRequest { window: fwd() })
                        .await?;
                    at = r.at;
                    rows.extend(
                        r.rows
                            .into_iter()
                            .map(|x| Loaded::Change(Change::RecoveryBatch(x))),
                    );
                }
                Collection::Receipts | Collection::All => {}
            }
        }
        Ok((rows, at))
    }
}

fn backoff(attempt: u32) -> Duration {
    if attempt <= 1 {
        return Duration::ZERO;
    }
    let base = 250u64
        .saturating_mul(1 << attempt.min(8))
        .min(MAX_BACKOFF_MS);
    let jitter = u64::from(attempt).wrapping_mul(7919) % (base / 4 + 1);
    Duration::from_millis(base / 2 + jitter)
}

/// One supervisor per environment: owns retries and immediate wake on explicit Retry or network-up.
async fn supervise(weak: Weak<Inner>) {
    let mut attempt = 0u32;
    loop {
        let Some(inner) = weak.upgrade() else { return };
        if inner.link.lock().closed {
            return;
        }
        inner.set_connection(if attempt == 0 {
            ConnectionState::Connecting
        } else {
            ConnectionState::Reconnecting { attempt }
        });
        match inner.open_stream().await {
            Ok((session, inbound)) => {
                drop(inner);
                read_stream(weak.clone(), session, inbound).await;
                attempt = 1;
            }
            Err(ClientError::Closed) => return,
            Err(_) => attempt += 1,
        }
        let Some(inner) = weak.upgrade() else { return };
        if inner.link.lock().closed {
            return;
        }
        inner.set_connection(ConnectionState::Reconnecting { attempt });
        let delay = backoff(attempt);
        if !delay.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = inner.wake.notified() => {}
            }
        }
    }
}

/// Dropping the outbound sender (close, Retry) ends the inbound stream, which ends this reader.
async fn read_stream(weak: Weak<Inner>, session: u64, mut inbound: Inbound) {
    while let Some(Ok(frame)) = inbound.next().await {
        let Some(inner) = weak.upgrade() else { return };
        if inner.link.lock().session != session {
            break;
        }
        inner.handle_frame(frame).await;
    }
    if let Some(inner) = weak.upgrade() {
        let mut link = inner.link.lock();
        if link.session == session {
            link.outbound = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_roi_response_never_overwrites_a_newer_one() {
        let mut state = State {
            view: StoreSnapshot::default(),
            table: InterestTable::new(String::from("env-local")),
            commands: BTreeMap::new(),
            seen: BTreeSet::new(),
            seen_order: VecDeque::new(),
            roi_requests: 0,
            roi_applied: BTreeMap::new(),
        };
        let summary = |cost| v1::MissionRoiSummary {
            observed_cost_micros: cost,
            ..Default::default()
        };
        let older = state.begin_roi_request();
        let newer = state.begin_roi_request();
        let other = state.begin_roi_request();
        assert!(state.apply_roi_summary("m1", newer, summary(2)));
        assert!(!state.apply_roi_summary("m1", older, summary(1)));
        assert_eq!(state.view.roi_summaries["m1"].observed_cost_micros, 2);
        assert!(
            state.apply_roi_summary("m2", older, summary(7)),
            "generations are compared per mission"
        );
        assert!(state.apply_roi_summary("m1", other, summary(3)));
        assert_eq!(state.view.roi_summaries["m1"].observed_cost_micros, 3);
    }

    #[test]
    fn host_badges_and_stale_counts_derive_from_peer_environments() {
        let agent = |env: &str| v1::Agent {
            execution_environment_id: env.into(),
            ..Default::default()
        };
        let env = |name: &str, stale: bool| v1::Environment {
            name: name.into(),
            stale_since: stale.then(prost_types::Timestamp::default),
            ..Default::default()
        };
        let snap = StoreSnapshot {
            environment_id: "env-local".into(),
            agents: Arc::new(BTreeMap::from([
                ("local".to_owned(), agent("env-local")),
                ("studio-1".to_owned(), agent("env-studio")),
                ("studio-2".to_owned(), agent("env-studio")),
                ("vps".to_owned(), agent("env-vps")),
                ("unknown".to_owned(), agent("env-ghost")),
            ])),
            environments: Arc::new(BTreeMap::from([
                ("env-local".to_owned(), env("Laptop", false)),
                ("env-studio".to_owned(), env("Studio", true)),
                ("env-vps".to_owned(), env("", false)),
            ])),
            ..Default::default()
        };
        assert_eq!(snap.host_badge("local"), None);
        assert_eq!(snap.host_badge("studio-1"), Some("Studio"));
        assert_eq!(snap.host_badge("vps"), Some("env-vps"));
        assert_eq!(snap.host_badge("unknown"), Some("env-ghost"));
        assert_eq!(snap.host_badge("missing"), None);
        assert_eq!(
            snap.stale_agent_counts(),
            BTreeMap::from([("env-studio", 2)])
        );
    }

    fn sample(
        id: &str,
        agent: &str,
        input: u64,
        cached: u64,
        output: u64,
        cost_micros: u64,
    ) -> v1::UsageSample {
        v1::UsageSample {
            r#ref: Some(v1::Ref {
                kind: "usage".into(),
                id: id.into(),
                revision: 1,
                environment_id: "env-local".into(),
            }),
            event_id: format!("evt-{id}"),
            account_key: "acct".into(),
            agent_id: agent.into(),
            model_key: "model".into(),
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
            cost_micros: Some(cost_micros),
            occurred_at: None,
            cache_write_5m_tokens: 0,
            cache_write_1h_tokens: 0,
            reasoning_tokens: 0,
            context_window_tokens: None,
            long_context_tier_hit: false,
            compaction_occurred: false,
            role_key: String::new(),
            is_coordinator: false,
            root_model_cost_micros: None,
        }
    }

    #[test]
    fn delegation_efficiency_empty_snapshot_returns_all_zeros() {
        let snap = StoreSnapshot::default();
        assert_eq!(
            snap.delegation_efficiency(),
            DelegationEfficiency::default()
        );
    }

    #[test]
    fn delegation_efficiency_single_agent_has_zero_savings() {
        let mut snap = StoreSnapshot::default();
        Arc::make_mut(&mut snap.usage_samples).insert(
            "u1".into(),
            sample("u1", "agent-a", 20_000, 180_000, 30_000, 2_000_000),
        );
        let eff = snap.delegation_efficiency();
        assert_eq!(eff.active_agent_count, 1);
        assert_eq!(eff.actual_total_tokens, 230_000);
        assert_eq!(eff.estimated_single_thread_tokens, 230_000);
        assert_eq!(eff.estimated_single_thread_cost_micros, 2_000_000);
        assert_eq!(eff.input_token_savings_pct, 0);
    }

    #[test]
    fn delegation_efficiency_crosses_200k_surcharge_cliff_and_derives_plan_metrics() {
        let mut below = StoreSnapshot::default();
        for (id, agent) in [("u1", "a1"), ("u2", "a2"), ("u3", "a3"), ("u4", "a4")] {
            Arc::make_mut(&mut below.usage_samples).insert(
                id.into(),
                sample(id, agent, 10_000, 100_000, 10_000, 1_000_000),
            );
        }
        let eff_below = below.delegation_efficiency();
        assert_eq!(eff_below.active_agent_count, 4);
        assert!(eff_below.input_token_savings_pct > 50);
        assert!(eff_below.estimated_single_thread_cost_micros > eff_below.actual_cost_micros);

        // Scale each agent's tokens & cost by 4x so summed context crosses 200k (320k > 200k).
        let mut above = StoreSnapshot::default();
        for (id, agent) in [("u1", "a1"), ("u2", "a2"), ("u3", "a3"), ("u4", "a4")] {
            Arc::make_mut(&mut above.usage_samples).insert(
                id.into(),
                sample(id, agent, 40_000, 400_000, 40_000, 4_000_000),
            );
        }
        let eff_above = above.delegation_efficiency();
        assert_eq!(
            eff_above.input_token_savings_pct,
            eff_below.input_token_savings_pct
        );
        assert!(
            eff_above.estimated_single_thread_cost_micros
                > eff_below.estimated_single_thread_cost_micros * 4,
            "crossing the 200k cliff must add a long-context surcharge beyond linear scaling"
        );

        let nodes = Arc::make_mut(&mut above.plan_nodes);
        nodes.insert(
            "n-plan-1".into(),
            v1::PlanNode {
                id: "n-plan-1".into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                review_count: 1,
                verdict: Some(v1::Verdict::Approve as i32),
                exclusive_resource: Some("ios-01".into()),
                ..Default::default()
            },
        );
        nodes.insert(
            "n-plan-2".into(),
            v1::PlanNode {
                id: "n-plan-2".into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                review_count: 2,
                verdict: Some(v1::Verdict::Approve as i32),
                exclusive_resource: Some("ios-01".into()),
                ..Default::default()
            },
        );
        nodes.insert(
            "n-hotfix".into(),
            v1::PlanNode {
                id: "n-hotfix".into(),
                kind: Some(v1::PlanNodeKind::Hotfix as i32),
                review_count: 3,
                verdict: Some(v1::Verdict::RequestChanges as i32),
                ..Default::default()
            },
        );
        nodes.insert(
            "n-decision".into(),
            v1::PlanNode {
                id: "n-decision".into(),
                kind: Some(v1::PlanNodeKind::Decision as i32),
                ..Default::default()
            },
        );
        nodes.insert(
            "n-decision-resolved".into(),
            v1::PlanNode {
                id: "n-decision-resolved".into(),
                kind: Some(v1::PlanNodeKind::Decision as i32),
                verdict: Some(v1::Verdict::Approve as i32),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut above.findings).insert(
            "f-conflict".into(),
            v1::Finding {
                r#ref: Some(v1::Ref {
                    kind: "finding".into(),
                    id: "f-conflict".into(),
                    revision: 1,
                    environment_id: "env-local".into(),
                }),
                lane_id: "n-plan-2".into(),
                summary: "Stream file conflict".into(),
                state: Some(v1::FindingState::Open as i32),
                disposition: Some(v1::TriageDisposition::BoundLane as i32),
                ..Default::default()
            },
        );
        let eff_plan = above.delegation_efficiency();
        assert!(eff_plan.has_cost_data);
        assert_eq!(eff_plan.priced_sample_count, 4);
        assert_eq!(eff_plan.total_sample_count, 4);
        assert!(eff_plan.all_samples_priced);
        assert!(!eff_plan.usage_pages_complete);
        assert_eq!(eff_plan.planned_lane_count, 2);
        assert_eq!(eff_plan.planned_reviewed_count, 2);
        assert_eq!(eff_plan.planned_first_pass_count, 1);
        assert_eq!(eff_plan.planned_first_pass_pct, 50);
        assert_eq!(eff_plan.planned_avg_rounds_tenths, 15);
        assert_eq!(eff_plan.adhoc_lane_count, 1);
        assert_eq!(eff_plan.adhoc_reviewed_count, 1);
        assert_eq!(eff_plan.adhoc_first_pass_count, 0);
        assert_eq!(eff_plan.adhoc_first_pass_pct, 0);
        assert_eq!(eff_plan.adhoc_avg_rounds_tenths, 30);
        assert_eq!(eff_plan.resolved_spec_decisions, 1);
        assert_eq!(eff_plan.open_spec_decisions, 1);
        assert_eq!(eff_plan.precode_spec_catches, 2);
        assert_eq!(eff_plan.delta_review_saves, 0);
        assert_eq!(eff_plan.file_lock_collisions, 0);

        Arc::make_mut(&mut above.plan_nodes)
            .get_mut("n-plan-1")
            .unwrap()
            .reviewed_sha = Some("abc1234".into());
        Arc::make_mut(&mut above.lane_gates).insert(
            "n-plan-1".into(),
            v1::LaneGate {
                eligible: true,
                head_sha: "abc1234".into(),
                blocker_count: 0,
                ..Default::default()
            },
        );
        Arc::make_mut(&mut above.file_locks).insert(
            "lock-1".into(),
            v1::FileLock {
                repo_id: "atlas-app".into(),
                canonical_path: "src/shared.rs".into(),
                holder_lane_id: "n-plan-1".into(),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut above.file_locks).insert(
            "lock-2".into(),
            v1::FileLock {
                repo_id: "atlas-app".into(),
                canonical_path: "src/shared.rs".into(),
                holder_lane_id: "n-plan-2".into(),
                ..Default::default()
            },
        );
        let eff_verified = above.delegation_efficiency();
        assert_eq!(eff_verified.delta_review_saves, 1);
        assert_eq!(eff_verified.file_lock_collisions, 1);
    }

    #[test]
    fn delegation_efficiency_scoped_filters_and_honest_zero_reviews_and_missing_cost() {
        let mut snap = StoreSnapshot {
            usage_pages_complete: true,
            ..Default::default()
        };
        Arc::make_mut(&mut snap.accounts).insert(
            "acct-codex".into(),
            v1::Account {
                harness_key: "codex".into(),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut snap.accounts).insert(
            "acct-claude".into(),
            v1::Account {
                harness_key: "claude".into(),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut snap.missions).insert(
            "m1".into(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "mission".into(),
                    id: "m1".into(),
                    revision: 1,
                    environment_id: "env-local".into(),
                }),
                root_id: "a1".into(),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut snap.agents).insert(
            "a1".into(),
            v1::Agent {
                r#ref: Some(v1::Ref {
                    kind: "agent".into(),
                    id: "a1".into(),
                    revision: 1,
                    environment_id: "env-local".into(),
                }),
                ..Default::default()
            },
        );
        let mut no_cost = sample("u1", "a1", 10_000, 5_000, 20_000, 0);
        no_cost.account_key = "acct-codex".into();
        no_cost.cost_micros = None;
        let mut with_cost = sample("u2", "a2", 20_000, 10_000, 40_000, 900_000);
        with_cost.account_key = "acct-claude".into();
        Arc::make_mut(&mut snap.usage_samples).insert("u1".into(), no_cost);
        Arc::make_mut(&mut snap.usage_samples).insert("u2".into(), with_cost);
        Arc::make_mut(&mut snap.plan_nodes).insert(
            "n-unreviewed".into(),
            v1::PlanNode {
                id: "n-unreviewed".into(),
                kind: Some(v1::PlanNodeKind::Hotfix as i32),
                owner: "a1".into(),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut snap.plan_nodes).insert(
            "n-adhoc-first-pass".into(),
            v1::PlanNode {
                id: "n-adhoc-first-pass".into(),
                kind: Some(v1::PlanNodeKind::Hotfix as i32),
                owner: "a2".into(),
                review_count: 1,
                verdict: Some(v1::Verdict::Approve as i32),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut snap.plan_nodes).insert(
            "n-open-decision".into(),
            v1::PlanNode {
                id: "n-open-decision".into(),
                kind: Some(v1::PlanNodeKind::Decision as i32),
                owner: "a1".into(),
                ..Default::default()
            },
        );

        let codex = snap.delegation_efficiency_scoped(Some("m1"), None, None, Some("codex"));
        assert!(!codex.has_cost_data);
        assert_eq!(codex.priced_sample_count, 0);
        assert_eq!(codex.total_sample_count, 1);
        assert!(!codex.all_samples_priced);
        assert!(codex.usage_pages_complete);
        assert_eq!(codex.actual_total_tokens, 35_000);
        assert_eq!(codex.actual_cost_micros, 0);
        assert_eq!(codex.estimated_single_thread_cost_micros, 0);
        assert_eq!(codex.adhoc_lane_count, 0);
        assert_eq!(codex.adhoc_reviewed_count, 0);
        assert_eq!(codex.adhoc_first_pass_count, 0);
        assert_eq!(codex.adhoc_first_pass_pct, 0);

        let by_account = snap.delegation_efficiency_scoped(None, None, Some("acct-claude"), None);
        assert!(by_account.has_cost_data);
        assert_eq!(by_account.priced_sample_count, 1);
        assert_eq!(by_account.total_sample_count, 1);
        assert!(by_account.all_samples_priced);
        assert_eq!(by_account.actual_cost_micros, 900_000);
        assert_eq!(by_account.estimated_single_thread_cost_micros, 900_000);
        assert_eq!(by_account.active_agent_count, 1);

        let all = snap.delegation_efficiency();
        assert!(all.has_cost_data);
        assert_eq!(all.priced_sample_count, 1);
        assert_eq!(all.total_sample_count, 2);
        assert!(!all.all_samples_priced);
        assert_eq!(all.estimated_single_thread_cost_micros, 0);
        assert_eq!(all.adhoc_lane_count, 2);
        assert_eq!(all.adhoc_reviewed_count, 1);
        assert_eq!(all.adhoc_first_pass_count, 1);
        assert_eq!(all.adhoc_first_pass_pct, 100);
        assert_eq!(all.resolved_spec_decisions, 0);
        assert_eq!(all.open_spec_decisions, 1);
        assert_eq!(all.precode_spec_catches, 0);
    }

    fn reference(kind: &str, id: &str, revision: u64) -> Option<v1::Ref> {
        Some(v1::Ref {
            kind: kind.into(),
            id: id.into(),
            revision,
            environment_id: String::new(),
        })
    }

    fn account_source(id: &str, generation: u64, priority: u32) -> v1::AccountSource {
        v1::AccountSource {
            r#ref: reference("account_source", id, generation),
            kind: Some(v1::AccountSourceKind::Custom as i32),
            refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
            harness_key: "claude".into(),
            upstream_identity: format!("upstream-{id}"),
            base_url: Some("https://api.example.com".into()),
            generation,
            priority,
            ..Default::default()
        }
    }

    fn tab_binding(id: &str, mission_id: &str) -> v1::BrowserTabBinding {
        v1::BrowserTabBinding {
            r#ref: reference("tab_binding", id, 1),
            mission_id: mission_id.into(),
            actor_id: "actor".into(),
            attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
            external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
            ..Default::default()
        }
    }

    fn attachment(id: &str) -> v1::Attachment {
        v1::Attachment {
            id: id.into(),
            media_type: "image/png".into(),
            byte_size: 10,
            sha256: "a".repeat(64),
            artifact: reference("artifact", id, 1),
            ..Default::default()
        }
    }

    fn guide(id: &str, pr_id: &str, ordinal: u64) -> v1::GuideEntry {
        v1::GuideEntry {
            r#ref: reference("guide_entry", id, 1),
            pr_id: pr_id.into(),
            ordinal,
            ..Default::default()
        }
    }

    #[test]
    fn wave4_row_estimates_fit_their_budgets_at_wire_limits() {
        let mut source = account_source("s", 1, 0);
        source.base_url = Some(format!(
            "https://{}.example.com",
            "a".repeat(akort_proto::MAX_ACCOUNT_BASE_URL_BYTES - 32)
        ));
        source.secret_ref = Some(format!(
            "vault:{}",
            "k".repeat(akort_proto::MAX_SECRET_REF_BYTES - 6)
        ));
        source.upstream_identity = "u".repeat(akort_proto::MAX_PROVIDER_ACCOUNT_ID_BYTES);
        assert!(estimate_account_source_row_bytes(&source) <= MAX_ACCOUNT_SOURCE_ROW_BYTES);

        let witness = v1::RedBeforeGreen {
            test_command: "c".repeat(akort_proto::MAX_TEST_COMMAND_BYTES),
            test_ids: vec!["t".repeat(akort_proto::MAX_TEST_IDS_JSON_BYTES - 4)],
            red_at_sha: "a".repeat(40),
            red_exit_code: 1,
            red_output_digest: "d".repeat(64),
            red_excerpt: "r".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES),
            green_at_sha: "b".repeat(40),
            green_exit_code: 0,
            green_output_digest: "d".repeat(64),
            green_excerpt: "g".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES),
        };
        akort_proto::validate_red_before_green(&witness).expect("witness at the wire limits");
        let entry = v1::GuideEntry {
            red_before_green: Some(witness),
            title: "t".repeat(512),
            summary: "s".repeat(2048),
            ..guide("g", "pr", 0)
        };
        assert!(estimate_pr_guide_entry_row_bytes(&entry) <= MAX_PR_GUIDE_ENTRY_ROW_BYTES);
        let mut view = StoreSnapshot::default();
        view.apply_pr_guide_entry(entry)
            .expect("fits the guide budget");

        assert!(
            estimate_design_gate_row_bytes(&v1::DesignGate {
                reason: Some("r".repeat(akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES)),
                ..Default::default()
            }) <= MAX_DESIGN_GATE_ROW_BYTES
        );
        for bytes in [
            estimate_model_approval_policy_row_bytes(&Default::default()),
            estimate_plan_adoption_row_bytes(&Default::default()),
            estimate_import_manifest_row_bytes(&Default::default()),
        ] {
            assert!(bytes <= 1024, "{bytes}");
        }
    }

    #[test]
    fn bounded_upsert_skips_stale_and_oversized_rows_without_cloning_the_map() {
        let mut view = StoreSnapshot::default();
        view.apply_account_source(account_source("a", 2, 0))
            .unwrap();
        let before = view.account_sources.clone();

        view.apply_account_source(account_source("a", 1, 5))
            .unwrap();
        assert!(Arc::ptr_eq(&before, &view.account_sources), "stale row");
        view.apply_account_source(account_source("a", 2, 0))
            .unwrap();
        assert!(Arc::ptr_eq(&before, &view.account_sources), "unchanged row");

        let mut oversized = account_source("b", 1, 0);
        oversized.label = "x".repeat(MAX_ACCOUNT_SOURCE_ROW_BYTES);
        assert!(matches!(
            view.apply_account_source(oversized),
            Err(ClientError::InvalidArgument(_))
        ));
        let mut invalid = account_source("c", 1, 0);
        invalid.harness_key = "nope".into();
        assert!(view.apply_account_source(invalid).is_err());
        assert!(Arc::ptr_eq(&before, &view.account_sources), "refused rows");
    }

    #[test]
    fn bounded_upsert_evicts_deterministically_at_the_residency_cap() {
        let mut view = StoreSnapshot::default();
        for i in 0..MAX_TAB_BINDINGS {
            view.apply_tab_binding(tab_binding(&format!("t{i:04}"), "m"))
                .unwrap();
        }
        assert_eq!(view.tab_bindings.len(), MAX_TAB_BINDINGS);
        view.apply_tab_binding(tab_binding("t0000", "m2")).unwrap();
        assert_eq!(
            view.tab_bindings.len(),
            MAX_TAB_BINDINGS,
            "update keeps rows"
        );
        view.apply_tab_binding(tab_binding("z", "m")).unwrap();
        assert_eq!(view.tab_bindings.len(), MAX_TAB_BINDINGS);
        assert!(!view.tab_bindings.contains_key("t0000"));
        assert!(view.tab_bindings.contains_key("z"));
    }

    #[test]
    fn malformed_transcript_attachments_are_refused_counted_and_marked_stale() {
        let mut view = StoreSnapshot::default();
        let item = |attachments| v1::TranscriptItem {
            r#ref: reference("transcript_item", "t1", 1),
            thread_id: "th".into(),
            attachments,
            ..Default::default()
        };
        let too_many = (0..=crate::sync::MAX_ATTACHMENTS_PER_ITEM)
            .map(|i| attachment(&format!("a{i}")))
            .collect();
        let before = view.transcript.clone();
        assert!(
            view.try_apply_change(Change::TranscriptItem(item(too_many)))
                .is_err()
        );
        assert!(Arc::ptr_eq(&before, &view.transcript));
        assert_eq!(view.rejected_malformed_events, 1);
        assert!(view.stale.contains("transcript"));

        let stale = view.stale.clone();
        view.apply_change(Change::TranscriptItem(item(vec![
            attachment("x"),
            attachment("x"),
        ])));
        assert_eq!(view.rejected_malformed_events, 2);
        assert!(Arc::ptr_eq(&stale, &view.stale), "already stale");

        view.try_apply_change(Change::TranscriptItem(item(vec![attachment("ok")])))
            .unwrap();
        assert_eq!(view.thread_transcript("th").len(), 1);
    }

    #[test]
    fn unrelated_changes_leave_lane_gates_stale_and_route_events_shared() {
        let mut view = StoreSnapshot::default();
        view.mark_stale("prs");
        let (gates, stale, events) = (
            view.lane_gates.clone(),
            view.stale.clone(),
            view.route_events.clone(),
        );
        view.apply_change(Change::PlanNode(v1::PlanNode {
            id: "n".into(),
            revision: 1,
            ..Default::default()
        }));
        view.apply_change(Change::Invalidated(v1::Ref {
            kind: "prs".into(),
            ..Default::default()
        }));
        view.apply_change(Change::RouteEvent(v1::RouteEvent {
            r#ref: reference("route_event", "e", 1),
            ..Default::default()
        }));
        assert!(Arc::ptr_eq(&gates, &view.lane_gates));
        assert!(Arc::ptr_eq(&stale, &view.stale));
        assert_eq!(view.route_events.len(), 1);
        assert!(!Arc::ptr_eq(&events, &view.route_events));
    }

    #[test]
    fn deletes_reach_every_wave4_collection() {
        let mut view = StoreSnapshot::default();
        view.apply_account_source(account_source("a", 1, 0))
            .unwrap();
        view.apply_model_approval_policy(v1::ModelApprovalPolicy {
            role_key: "role".into(),
            model_key: "model".into(),
            policy_revision: 1,
            ..Default::default()
        })
        .unwrap();
        view.apply_plan_adoption(v1::PlanAdoption {
            node_id: "n".into(),
            agent_id: "agent".into(),
            ..Default::default()
        })
        .unwrap();
        view.apply_design_gate(v1::DesignGate {
            target: Some(v1::Target {
                entity_id: Some("n".into()),
                ..Default::default()
            }),
            artifact: Some(v1::DesignArtifact {
                r#ref: reference("design_artifact", "n@1", 1),
                node_id: "n".into(),
                source: Some(v1::design_artifact::Source::Path(
                    "ui/a.akort.design.json".into(),
                )),
                content_digest: "b".repeat(64),
                revision: 1,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(view.design_artifacts_for_node("n").len(), 1);
        view.apply_import_manifest(v1::ImportManifest {
            r#ref: reference("import_manifest", "im", 1),
            ..Default::default()
        })
        .unwrap();
        view.apply_import_item(v1::ImportItem {
            r#ref: reference("import_item", "ii", 1),
            manifest_id: "im".into(),
            ..Default::default()
        })
        .unwrap();
        view.apply_update_status(v1::UpdateStatus::default())
            .unwrap();

        let del = |kind: &str, id: &str| {
            Change::Deleted(v1::Ref {
                kind: kind.into(),
                id: id.into(),
                ..Default::default()
            })
        };
        view.apply_change(del("account_source", "a"));
        view.apply_change(del("model_approval_policy", "role:model"));
        view.apply_change(del("plan_node", "n"));
        view.apply_change(del("design_artifact", "n@1"));
        view.apply_change(del("imports", "im"));
        view.apply_change(del("update_status", ""));
        assert!(view.account_sources.is_empty());
        assert!(view.model_approval_policies.is_empty());
        assert!(view.plan_adoptions.is_empty());
        assert!(view.design_gates.is_empty());
        assert!(view.design_artifacts.is_empty());
        assert!(view.import_manifests.is_empty());
        assert!(view.import_items.is_empty());
        assert!(view.update_status.is_none());
        assert!(view.stale.is_empty(), "known kinds never mark stale");
    }

    #[test]
    fn replace_keeps_shared_arcs_when_unchanged_and_drops_server_deletions() {
        let mut view = StoreSnapshot::default();
        view.replace_account_sources(vec![account_source("a", 1, 0), account_source("b", 1, 1)])
            .unwrap();
        let before = view.account_sources.clone();
        view.replace_account_sources(vec![account_source("b", 1, 1), account_source("a", 1, 0)])
            .unwrap();
        assert!(Arc::ptr_eq(&before, &view.account_sources));
        let mut bad = account_source("c", 1, 0);
        bad.generation = 0;
        bad.r#ref = reference("account_source", "c", 0);
        assert!(
            view.replace_account_sources(vec![account_source("a", 1, 0), bad])
                .is_err()
        );
        assert!(
            Arc::ptr_eq(&before, &view.account_sources),
            "validated up front"
        );
        view.replace_account_sources(vec![account_source("a", 1, 0)])
            .unwrap();
        assert_eq!(view.account_sources.len(), 1);

        view.mark_stale("guides");
        view.replace_pr_guide("pr", vec![guide("g2", "pr", 2), guide("g1", "pr", 1)])
            .unwrap();
        view.apply_pr_guide_entry(guide("o", "other", 0)).unwrap();
        let ids: Vec<&str> = view.pr_guide("pr").iter().map(|e| rid(&e.r#ref)).collect();
        assert_eq!(ids, ["g1", "g2"]);
        assert!(!view.stale.contains("guides"));
        view.replace_pr_guide("pr", vec![guide("g1", "pr", 1)])
            .unwrap();
        assert_eq!(view.pr_guide("pr").len(), 1);
        assert_eq!(view.pr_guide("other").len(), 1);
        assert!(
            view.replace_pr_guide("pr", vec![guide("x", "other", 0)])
                .is_err()
        );
    }

    #[test]
    fn hydration_counts_malformed_rows_and_keeps_the_rest() {
        let mut view = StoreSnapshot::default();
        view.apply_tab_binding(tab_binding("gone", "m")).unwrap();
        let mut bad = tab_binding("bad", "m");
        bad.attachment = None;
        view.hydrate(
            |v| &mut v.tab_bindings,
            vec![tab_binding("kept", "m"), bad],
            true,
        );
        assert_eq!(view.rejected_malformed_events, 1);
        let ids: Vec<&String> = view.tab_bindings.keys().collect();
        assert_eq!(ids, ["kept"]);
        assert_eq!(view.tab_bindings_for_mission("m").len(), 1);
    }

    #[test]
    fn optional_wave4_reads_skip_only_incompatible_peers() {
        assert_eq!(
            optional::<()>(Err(ClientError::IncompatibleProtocol("x".into()))),
            Ok(None)
        );
        for error in [
            ClientError::Unauthorized("x".into()),
            ClientError::Transport("x".into()),
            ClientError::InvalidArgument("x".into()),
        ] {
            assert_eq!(optional::<()>(Err(error.clone())), Err(error));
        }
    }

    #[test]
    fn account_source_status_joins_account_cooldown_and_quota_windows() {
        let mut view = StoreSnapshot::default();
        view.apply_account_source(account_source("b", 1, 1))
            .unwrap();
        view.apply_account_source(account_source("a", 1, 1))
            .unwrap();
        view.apply_account_source(account_source("c", 1, 0))
            .unwrap();
        let order: Vec<&str> = view
            .account_sources_for_harness("claude")
            .iter()
            .map(|s| rid(&s.r#ref))
            .collect();
        assert_eq!(order, ["c", "a", "b"]);
        view.apply_account_source_order("claude", &["a".into(), "b".into(), "c".into()]);
        let order: Vec<&str> = view
            .account_sources_for_harness("claude")
            .iter()
            .map(|s| rid(&s.r#ref))
            .collect();
        assert_eq!(order, ["a", "b", "c"]);
        let before = view.account_sources.clone();
        view.apply_account_source_order("claude", &["a".into(), "b".into()]);
        assert!(Arc::ptr_eq(&before, &view.account_sources));

        view.apply_change(Change::Account(v1::Account {
            r#ref: reference("account", "claude:upstream-a", 1),
            pending_status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
            ..Default::default()
        }));
        for (id, window) in [("q1", "five_hour"), ("q2", "Weekly"), ("q3", "daily")] {
            view.apply_change(Change::QuotaWindow(v1::QuotaWindow {
                r#ref: reference("quota", id, 1),
                account_key: "claude:upstream-a".into(),
                window_key: window.into(),
                ..Default::default()
            }));
        }
        let status = view.account_source_status("a").unwrap();
        assert!(status.account.is_some());
        assert!(status.in_cooldown);
        assert_eq!(status.window_5h.map(|q| rid(&q.r#ref)), Some("q1"));
        assert_eq!(status.window_7d.map(|q| rid(&q.r#ref)), Some("q2"));
        assert_eq!(status.quotas.len(), 3);
        assert!(!view.account_source_status("b").unwrap().in_cooldown);
    }

    #[test]
    fn needs_you_selectors_split_model_and_browser_approvals() {
        let mut view = StoreSnapshot::default();
        let request = |id: &str, body| v1::OwnerRequest {
            r#ref: reference("owner_request", id, 1),
            body: Some(body),
            ..Default::default()
        };
        view.apply_change(Change::OwnerRequest(request(
            "m",
            v1::owner_request::Body::ModelApproval(Default::default()),
        )));
        view.apply_change(Change::OwnerRequest(request(
            "b",
            v1::owner_request::Body::BrowserOrigin(Default::default()),
        )));
        assert_eq!(view.open_model_approvals().len(), 1);
        assert_eq!(view.open_browser_origin_approvals().len(), 1);
        assert_eq!(
            StoreSnapshot::needs_you_kind(view.requests.get("b").unwrap()),
            NeedsYouKind::BrowserOrigin
        );
    }
}
