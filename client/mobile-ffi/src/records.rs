use std::collections::BTreeMap;

use akort_client::{
    BackendMode, ClientError, ConnectionState, MAX_ATTACHMENT_METADATA_BYTES,
    MAX_ATTACHMENTS_PER_ITEM, MAX_TRANSCRIPT_ATTACHMENTS_BYTES, PairingFailure, StoreSnapshot, v1,
};
use serde::{Deserialize, Serialize};

use crate::session::LocalProjection;

use crate::wave4::{
    MobileAccountSourceRow, MobileBrowserOriginDetail, MobileBrowserTabBinding,
    MobileDelegationEfficiency, MobileDesignArtifact, MobileDesignGate, MobileHarnessRow,
    MobileMissionRoiSummary, MobileModelApprovalDetail, MobileModelApprovalPolicy,
    MobileNeedsYouKind, MobilePlanAdoption, MobileRouteExecutionMode, MobileThreadReadGrant,
    MobileUpdateStatus, from_wire, project_needs_you, project_wave4,
};

pub const DEFAULT_MAX_ROWS: usize = 200;
pub const MAX_MOBILE_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_MOBILE_ATTACHMENTS_PER_ITEM: usize = MAX_ATTACHMENTS_PER_ITEM;
pub const MAX_MOBILE_ATTACHMENT_METADATA_BYTES: usize = MAX_ATTACHMENT_METADATA_BYTES;
pub const MAX_MOBILE_TRANSCRIPT_ATTACHMENTS_BYTES: usize = MAX_TRANSCRIPT_ATTACHMENTS_BYTES;
const _: () = assert!(MAX_MOBILE_ATTACHMENTS_PER_ITEM == 16);
const _: () = assert!(MAX_MOBILE_ATTACHMENT_METADATA_BYTES == 1024);
const _: () = assert!(MAX_MOBILE_TRANSCRIPT_ATTACHMENTS_BYTES == 16 * 1024);

/// Unpaired backends only: paired hosts connect through `MobileHosts::connect_host`, which keeps their
/// keys, pins and bearer on the Rust side of the FFI.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileBackendMode {
    Shadow,
    Grpc { endpoint: String },
}

impl From<MobileBackendMode> for BackendMode {
    fn from(mode: MobileBackendMode) -> Self {
        match mode {
            MobileBackendMode::Shadow => Self::Shadow,
            MobileBackendMode::Grpc { endpoint } => Self::Grpc { endpoint },
        }
    }
}

/// Why pairing failed; the host answers uniformly, so a burned and an unknown offer are both `NotFound`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePairingFailure {
    WrongCode,
    Expired,
    LockedOut,
    NotFound,
    Invalid,
}

impl From<PairingFailure> for MobilePairingFailure {
    fn from(failure: PairingFailure) -> Self {
        match failure {
            PairingFailure::WrongCode => Self::WrongCode,
            PairingFailure::Expired => Self::Expired,
            PairingFailure::LockedOut => Self::LockedOut,
            PairingFailure::NotFound => Self::NotFound,
            PairingFailure::Invalid => Self::Invalid,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum MobileError {
    #[error("transport error: {message}")]
    Transport { message: String },
    #[error("unauthorized: {message}")]
    Unauthorized { message: String },
    #[error("invalid argument: {message}")]
    InvalidArgument { message: String },
    #[error("not found: {message}")]
    NotFound { message: String },
    #[error("conflict: {message}")]
    Conflict { message: String },
    #[error("storage error: {message}")]
    Storage { message: String },
    #[error("session closed")]
    Closed,
    #[error("action `{action}` is forbidden while offline")]
    OfflineActionForbidden { action: String },
    #[error("command rejected ({code}): {message}")]
    Rejected { code: String, message: String },
    #[error("internal error: {message}")]
    Internal { message: String },
    /// The host presented a TLS key no signed rotation covers; the host needs re-confirming.
    #[error("pin mismatch: {message}")]
    PinMismatch { message: String },
    #[error("pairing failed: {failure:?}")]
    Pairing { failure: MobilePairingFailure },
    /// The connected backend does not serve this feature.
    #[error("unsupported: {message}")]
    Unsupported { message: String },
}

impl From<ClientError> for MobileError {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Transport(message) => Self::Transport { message },
            ClientError::Unauthorized(message) => Self::Unauthorized { message },
            ClientError::IncompatibleProtocol(message) => Self::Unsupported { message },
            ClientError::InvalidPageCut(message) => Self::Internal { message },
            ClientError::InvalidArgument(message) => Self::InvalidArgument { message },
            ClientError::NotFound(message) => Self::NotFound { message },
            ClientError::Conflict(message) => Self::Conflict { message },
            ClientError::DeviceStorage(message) => Self::Storage { message },
            ClientError::Closed => Self::Closed,
            ClientError::SpkiPinMismatch => Self::PinMismatch {
                message: ClientError::SpkiPinMismatch.to_string(),
            },
            ClientError::Pairing(failure) => Self::Pairing {
                failure: failure.into(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileConnectionState {
    Idle,
    Connecting,
    Live,
    Reconnecting { attempt: u32 },
    Closed,
}

impl From<ConnectionState> for MobileConnectionState {
    fn from(value: ConnectionState) -> Self {
        match value {
            ConnectionState::Idle => Self::Idle,
            ConnectionState::Connecting => Self::Connecting,
            ConnectionState::Live => Self::Live,
            ConnectionState::Reconnecting { attempt } => Self::Reconnecting { attempt },
            ConnectionState::Closed => Self::Closed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAgentState {
    Running,
    Waiting,
    NeedsYou,
    Queued,
    Done,
    Failed,
    Stopped,
}

impl From<v1::AgentState> for MobileAgentState {
    fn from(value: v1::AgentState) -> Self {
        match value {
            v1::AgentState::Running => Self::Running,
            v1::AgentState::Waiting => Self::Waiting,
            v1::AgentState::NeedsYou => Self::NeedsYou,
            v1::AgentState::Queued => Self::Queued,
            v1::AgentState::Done => Self::Done,
            v1::AgentState::Failed => Self::Failed,
            v1::AgentState::Stopped => Self::Stopped,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileReconnectingOverlay {
    pub error_class: String,
    pub reason_code: String,
    pub attempt: u32,
    pub retry_after_ms: Option<u64>,
    pub since_ms: Option<i64>,
    pub next_probe_at_ms: Option<i64>,
    pub last_ok_ms: Option<i64>,
    pub recovery_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileMission {
    pub id: String,
    pub revision: u64,
    pub project_id: String,
    pub root_id: String,
    pub title: String,
    pub pause_phase: String,
    pub running_count: u64,
    pub waiting_count: u64,
    pub needs_you_count: u64,
    pub queued_count: u64,
    pub done_count: u64,
    pub failed_count: u64,
    pub stopped_count: u64,
    pub request_count: u64,
    pub stale_since_ms: Option<i64>,
    pub archived: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAgentRow {
    pub id: String,
    pub revision: u64,
    pub parent_id: Option<String>,
    pub thread_id: String,
    pub title: String,
    pub role_key: String,
    pub depth: u8,
    pub actual_depth: u32,
    pub state: MobileAgentState,
    pub overlay: Option<MobileReconnectingOverlay>,
    pub child_count: u64,
    pub wave_id: Option<String>,
    pub execution_environment_id: String,
    /// The authoritative mission of the agent's tree; filter tree views by this, never by cache relabeling.
    pub mission_id: Option<String>,
    pub plan_node_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDecisionOption {
    pub option_key: String,
    pub label: String,
    pub recommended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileNeedsYouRequest {
    pub request_id: String,
    pub revision: u64,
    pub source_id: String,
    pub origin: String,
    pub blocking: bool,
    pub created_at_ms: i64,
    pub kind: String,
    pub question: String,
    pub detail: String,
    pub options: Vec<MobileDecisionOption>,
    pub resolved: bool,
    pub typed_kind: MobileNeedsYouKind,
    pub mission_id: Option<String>,
    pub mission_title: Option<String>,
    pub agent_title: Option<String>,
    pub agent_role: Option<String>,
    pub model_approval: Option<MobileModelApprovalDetail>,
    pub browser_origin: Option<MobileBrowserOriginDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRecoveryBatch {
    pub recovery_id: String,
    pub revision: u64,
    pub created_at_ms: i64,
    pub total_leads: u64,
    pub unresolved_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRecoveryOutcomeStatus {
    Resumed,
    StillPaused,
    FailedRetryable,
    Skipped,
}

impl From<v1::RecoveryOutcomeStatus> for MobileRecoveryOutcomeStatus {
    fn from(value: v1::RecoveryOutcomeStatus) -> Self {
        match value {
            v1::RecoveryOutcomeStatus::RecoveryOutcomeResumed => Self::Resumed,
            v1::RecoveryOutcomeStatus::RecoveryOutcomeStillPaused => Self::StillPaused,
            v1::RecoveryOutcomeStatus::RecoveryOutcomeFailedRetryable => Self::FailedRetryable,
            v1::RecoveryOutcomeStatus::RecoveryOutcomeSkipped => Self::Skipped,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRecoveryLeadOutcome {
    pub lead_id: String,
    pub status: MobileRecoveryOutcomeStatus,
    pub error_class: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRecoveryLeadEntry {
    pub recovery_id: String,
    pub lead_id: String,
    pub unresolved: bool,
    pub last_outcome: Option<MobileRecoveryLeadOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRecoveryLeadsPage {
    pub leads: Vec<MobileRecoveryLeadEntry>,
    pub next_page_token: String,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileResumeAllResult {
    pub recovery_id: String,
    pub outcomes: Vec<MobileRecoveryLeadOutcome>,
    pub next_page_token: String,
    pub has_more: bool,
    pub remaining_unresolved: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAccountLifecycleStatus {
    Active,
    Draining,
    Cooldown,
    Disabled,
    Disconnected,
}

impl From<v1::AccountLifecycleStatus> for MobileAccountLifecycleStatus {
    fn from(value: v1::AccountLifecycleStatus) -> Self {
        match value {
            v1::AccountLifecycleStatus::AccountStatusActive => Self::Active,
            v1::AccountLifecycleStatus::AccountStatusDraining => Self::Draining,
            v1::AccountLifecycleStatus::AccountStatusCooldown => Self::Cooldown,
            v1::AccountLifecycleStatus::AccountStatusDisabled => Self::Disabled,
            v1::AccountLifecycleStatus::AccountStatusDisconnected => Self::Disconnected,
        }
    }
}

impl From<MobileAccountLifecycleStatus> for v1::AccountLifecycleStatus {
    fn from(value: MobileAccountLifecycleStatus) -> Self {
        match value {
            MobileAccountLifecycleStatus::Active => Self::AccountStatusActive,
            MobileAccountLifecycleStatus::Draining => Self::AccountStatusDraining,
            MobileAccountLifecycleStatus::Cooldown => Self::AccountStatusCooldown,
            MobileAccountLifecycleStatus::Disabled => Self::AccountStatusDisabled,
            MobileAccountLifecycleStatus::Disconnected => Self::AccountStatusDisconnected,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAccountDrainPolicy {
    KeepPins,
    ForceMigratePins,
}

impl From<MobileAccountDrainPolicy> for v1::AccountDrainPolicy {
    fn from(value: MobileAccountDrainPolicy) -> Self {
        match value {
            MobileAccountDrainPolicy::KeepPins => Self::AccountDrainKeepPins,
            MobileAccountDrainPolicy::ForceMigratePins => Self::AccountDrainForceMigratePins,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAccountRow {
    pub id: String,
    pub revision: u64,
    pub harness_key: String,
    pub label: String,
    pub status: MobileAccountLifecycleStatus,
    pub pending_status: Option<MobileAccountLifecycleStatus>,
    pub health: String,
    pub active_pins: u64,
    pub resets_at_ms: Option<i64>,
    pub slots_used: Option<u64>,
    pub slots_total: Option<u64>,
    pub measured_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileFailbackPolicy {
    NewAgentsImmediately,
    NextTurn,
    Manual,
}

impl From<v1::FailbackPolicy> for MobileFailbackPolicy {
    fn from(value: v1::FailbackPolicy) -> Self {
        match value {
            v1::FailbackPolicy::FailbackNewAgentsImmediately => Self::NewAgentsImmediately,
            v1::FailbackPolicy::FailbackNextTurn => Self::NextTurn,
            v1::FailbackPolicy::FailbackManual => Self::Manual,
        }
    }
}

impl From<MobileFailbackPolicy> for v1::FailbackPolicy {
    fn from(value: MobileFailbackPolicy) -> Self {
        match value {
            MobileFailbackPolicy::NewAgentsImmediately => Self::FailbackNewAgentsImmediately,
            MobileFailbackPolicy::NextTurn => Self::FailbackNextTurn,
            MobileFailbackPolicy::Manual => Self::FailbackManual,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileFallbackEntry {
    pub ordinal: u64,
    pub environment_id: String,
    pub harness_key: String,
    pub model_key: String,
    pub pool_key: String,
    pub effort_key: Option<String>,
    pub execution_mode: MobileRouteExecutionMode,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileFallbackPolicy {
    pub id: String,
    pub revision: u64,
    pub scope_kind: String,
    pub scope_value: String,
    pub primary_environment_id: String,
    pub primary_harness_key: String,
    pub primary_model_key: String,
    pub primary_pool_key: String,
    pub primary_effort_key: Option<String>,
    pub primary_execution_mode: MobileRouteExecutionMode,
    pub entries: Vec<MobileFallbackEntry>,
    pub on_macro_quota: bool,
    pub on_provider_outage_after_secs: Option<u64>,
    pub on_model_error: bool,
    pub on_offline_use_local: bool,
    pub failback: MobileFailbackPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileEnvironmentRow {
    pub id: String,
    pub revision: u64,
    pub name: String,
    pub latency_ms: Option<u32>,
    pub last_contact_ms: Option<i64>,
    pub active_roots: u64,
    pub stale_since_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct MobileOutboxEntry {
    pub client_request_id: String,
    pub thread_id: String,
    pub body: String,
    pub created_at_ms: i64,
    pub environment_id: String,
    pub device_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileReceiptPhase {
    Accepted,
    Completed,
    Rejected,
    Failed,
    PendingOffline,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileReceipt {
    pub client_request_id: String,
    pub phase: MobileReceiptPhase,
    pub revision: u64,
    pub result_id: Option<String>,
    pub issue_code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileSteerMethod {
    SendNow,
    SafeRestart,
}

impl From<MobileSteerMethod> for v1::SteerMethod {
    fn from(value: MobileSteerMethod) -> Self {
        match value {
            MobileSteerMethod::SendNow => Self::SendNow,
            MobileSteerMethod::SafeRestart => Self::SafeRestart,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileApprovalDecision {
    AllowOnce,
    AllowScope,
    Deny,
}

impl From<MobileApprovalDecision> for v1::ApprovalDecision {
    fn from(value: MobileApprovalDecision) -> Self {
        match value {
            MobileApprovalDecision::AllowOnce => Self::AllowOnce,
            MobileApprovalDecision::AllowScope => Self::AllowScope,
            MobileApprovalDecision::Deny => Self::Deny,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRequestAnswer {
    OptionKey { key: String },
    CustomText { text: String },
    Approval { decision: MobileApprovalDecision },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileSearchHit {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub breadcrumb: String,
    pub host_id: String,
    pub role_key: Option<String>,
    pub state: Option<MobileAgentState>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileSearchResult {
    pub hits: Vec<MobileSearchHit>,
    pub next_page_token: String,
    pub has_more: bool,
    pub total_count_hint: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MobileSnapshot {
    pub revision: u64,
    pub environment_id: String,
    pub connection: MobileConnectionState,
    pub is_offline: bool,
    pub missions: Vec<MobileMission>,
    pub agents: Vec<MobileAgentRow>,
    pub needs_you: Vec<MobileNeedsYouRequest>,
    pub recovery_banner: Option<MobileRecoveryBatch>,
    pub recovery_outcomes: Vec<MobileRecoveryLeadOutcome>,
    pub accounts: Vec<MobileAccountRow>,
    pub fallback_policies: Vec<MobileFallbackPolicy>,
    pub environments: Vec<MobileEnvironmentRow>,
    pub outbox: Vec<MobileOutboxEntry>,
    pub account_sources: Vec<MobileAccountSourceRow>,
    pub model_approval_policies: Vec<MobileModelApprovalPolicy>,
    pub design_gates: Vec<MobileDesignGate>,
    pub design_artifacts: Vec<MobileDesignArtifact>,
    pub plan_adoptions: Vec<MobilePlanAdoption>,
    pub thread_read_grants: Vec<MobileThreadReadGrant>,
    pub tab_bindings: Vec<MobileBrowserTabBinding>,
    pub update_status: Option<MobileUpdateStatus>,
    /// Live harnesses; capability columns stay `Unknown` until `refresh_harness_capabilities` fetches them.
    pub harnesses: Vec<MobileHarnessRow>,
    pub mission_roi_summaries: Vec<MobileMissionRoiSummary>,
    pub delegation_efficiency: MobileDelegationEfficiency,
    pub stale_collections: Vec<String>,
    pub truncated: bool,
}

pub(crate) fn ref_id(r: &Option<v1::Ref>) -> String {
    r.as_ref().map(|r| r.id.clone()).unwrap_or_default()
}

pub(crate) fn ref_rev(r: &Option<v1::Ref>) -> u64 {
    r.as_ref().map_or(0, |r| r.revision)
}

pub(crate) fn ts_ms(ts: Option<prost_types::Timestamp>) -> Option<i64> {
    ts.map(|t| {
        t.seconds
            .saturating_mul(1_000)
            .saturating_add(i64::from(t.nanos / 1_000_000))
    })
}

fn error_class_name(raw: Option<i32>) -> String {
    raw.and_then(|v| v1::ErrorClass::try_from(v).ok())
        .map_or_else(|| "UNKNOWN".to_owned(), |c| format!("{c:?}"))
}

pub(crate) fn project_receipt(receipt: &v1::Receipt) -> MobileReceipt {
    let phase = receipt
        .phase
        .and_then(|p| v1::ReceiptPhase::try_from(p).ok())
        .map_or(MobileReceiptPhase::Failed, |p| match p {
            v1::ReceiptPhase::Accepted => MobileReceiptPhase::Accepted,
            v1::ReceiptPhase::Completed => MobileReceiptPhase::Completed,
            v1::ReceiptPhase::Rejected => MobileReceiptPhase::Rejected,
            v1::ReceiptPhase::Failed => MobileReceiptPhase::Failed,
        });
    let issue_code = receipt
        .issue
        .as_ref()
        .and_then(|i| i.code)
        .and_then(|c| v1::IssueCode::try_from(c).ok())
        .map(|c| format!("{c:?}"));
    MobileReceipt {
        client_request_id: receipt.client_request_id.clone(),
        phase,
        revision: receipt.revision,
        result_id: receipt.result.as_ref().map(|r| r.id.clone()),
        issue_code,
    }
}

pub(crate) fn project_recovery_outcome(
    outcome: &v1::RecoveryLeadOutcome,
) -> MobileRecoveryLeadOutcome {
    let status = outcome
        .status
        .and_then(|s| v1::RecoveryOutcomeStatus::try_from(s).ok())
        .map_or(MobileRecoveryOutcomeStatus::Skipped, Into::into);
    let error_class = outcome
        .error_class
        .and_then(|c| v1::ErrorClass::try_from(c).ok())
        .map(|c| format!("{c:?}"));
    MobileRecoveryLeadOutcome {
        lead_id: outcome.lead_id.clone(),
        status,
        error_class,
        detail: outcome.detail.clone(),
    }
}

pub(crate) fn project_recovery_lead(entry: &v1::RecoveryLeadEntry) -> MobileRecoveryLeadEntry {
    MobileRecoveryLeadEntry {
        recovery_id: entry.recovery_id.clone(),
        lead_id: entry.lead_id.clone(),
        unresolved: entry.unresolved,
        last_outcome: entry.last_outcome.as_ref().map(project_recovery_outcome),
    }
}

pub(crate) fn project_resume_all(resp: &v1::ResumeAllResponse) -> MobileResumeAllResult {
    let page = resp.page_info.clone().unwrap_or_default();
    MobileResumeAllResult {
        recovery_id: resp.recovery_id.clone(),
        outcomes: resp.outcomes.iter().map(project_recovery_outcome).collect(),
        next_page_token: page.next_page_token,
        has_more: page.has_more,
        remaining_unresolved: resp.remaining_unresolved,
    }
}

pub(crate) fn project_search(resp: &v1::SearchResponse) -> MobileSearchResult {
    let page = resp.page.clone().unwrap_or_default();
    let hits = resp
        .rows
        .iter()
        .map(|hit| MobileSearchHit {
            id: ref_id(&hit.r#ref),
            kind: hit
                .kind
                .and_then(|k| v1::SearchKind::try_from(k).ok())
                .map_or_else(|| "Unknown".to_owned(), |k| format!("{k:?}")),
            label: hit.label.clone(),
            breadcrumb: hit.breadcrumb.clone(),
            host_id: hit.host_id.clone(),
            role_key: hit.role_key.clone(),
            state: hit
                .state
                .and_then(|s| v1::AgentState::try_from(s).ok())
                .map(Into::into),
        })
        .collect();
    MobileSearchResult {
        hits,
        next_page_token: page.next_page_token,
        has_more: page.has_more,
        total_count_hint: page.total_count_hint,
    }
}

fn agent_depth(agents: &BTreeMap<String, v1::Agent>, id: &str) -> u32 {
    let mut depth = 0u32;
    let mut cursor = agents.get(id).and_then(|a| a.parent_id.as_deref());
    while let Some(parent_id) = cursor {
        depth = depth.saturating_add(1);
        if depth >= 64 {
            break;
        }
        cursor = agents.get(parent_id).and_then(|a| a.parent_id.as_deref());
    }
    depth
}

pub(crate) fn project_owner_request(
    snap: &StoreSnapshot,
    req: &v1::OwnerRequest,
) -> MobileNeedsYouRequest {
    let (kind, question, detail, options) = match req.body.as_ref() {
        Some(v1::owner_request::Body::Decision(d)) => (
            "Decision".to_owned(),
            d.question.clone(),
            String::new(),
            d.options
                .iter()
                .map(|o| MobileDecisionOption {
                    option_key: o.option_key.clone(),
                    label: o.label.clone(),
                    recommended: o.recommended,
                })
                .collect(),
        ),
        Some(v1::owner_request::Body::Escalation(e)) => (
            "Escalation".to_owned(),
            e.question.clone(),
            e.from_agent_id.clone(),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::Grant(g)) => (
            "Grant".to_owned(),
            g.reason.clone(),
            format!("{} ({} paths)", g.repo_id, g.path_count),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::Approval(a)) => (
            "Approval".to_owned(),
            a.summary.clone(),
            a.kind
                .and_then(|k| v1::ApprovalKind::try_from(k).ok())
                .map_or_else(String::new, |k| format!("{k:?}")),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::FailedCi(f)) => (
            "FailedCi".to_owned(),
            format!("{} ({})", f.check_name, f.pr_id),
            f.head_sha.clone(),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::ModelApproval(m)) => {
            let binding = m.binding.clone().unwrap_or_default();
            (
                "ModelApproval".to_owned(),
                format!("{} ({})", binding.selected_model, binding.reasoning_effort),
                format!("{} → {}", m.role_key, m.primary_model),
                Vec::new(),
            )
        }
        Some(v1::owner_request::Body::BrowserOrigin(b)) => (
            "BrowserOrigin".to_owned(),
            b.summary.clone(),
            b.target_origin.clone(),
            Vec::new(),
        ),
        Some(v1::owner_request::Body::ActionPrompt(p)) => (
            "ActionPrompt".to_owned(),
            p.title.clone(),
            p.body.clone(),
            p.actions
                .iter()
                .filter(|a| {
                    !a.keeps_open
                        && matches!(
                            a.behavior,
                            Some(v1::prompt_action::Behavior::Resolve(true))
                        )
                })
                .map(|a| MobileDecisionOption {
                    option_key: a.action_id.clone(),
                    label: a.label.clone(),
                    recommended: a.style == Some(v1::PromptActionStyle::Primary as i32),
                })
                .collect(),
        ),
        None => (
            "Unknown".to_owned(),
            String::new(),
            String::new(),
            Vec::new(),
        ),
    };
    let wave4 = project_needs_you(snap, req);
    let origin = req
        .origin
        .and_then(|o| v1::RequestOrigin::try_from(o).ok())
        .map_or_else(|| "Unknown".to_owned(), |o| format!("{o:?}"));
    MobileNeedsYouRequest {
        request_id: ref_id(&req.r#ref),
        revision: ref_rev(&req.r#ref),
        source_id: req.source_id.clone(),
        origin,
        blocking: req.blocking,
        created_at_ms: ts_ms(req.created_at).unwrap_or(0),
        kind,
        question,
        detail,
        options,
        resolved: req.resolution.is_some(),
        typed_kind: wave4.typed_kind,
        mission_id: wave4.mission_id,
        mission_title: wave4.mission_title,
        agent_title: wave4.agent_title,
        agent_role: wave4.agent_role,
        model_approval: wave4.model_approval,
        browser_origin: wave4.browser_origin,
    }
}

pub(crate) fn project_snapshot(
    snap: &StoreSnapshot,
    is_offline: bool,
    max_rows: usize,
    outbox: Vec<MobileOutboxEntry>,
    local: &LocalProjection,
) -> MobileSnapshot {
    let limit = max_rows.max(1);
    let mut truncated = false;

    let mut missions = Vec::with_capacity(snap.missions.len().min(limit));
    for (idx, m) in snap.missions.values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        let counts = m.counts.unwrap_or_default();
        let pause_phase = m
            .pause_phase
            .and_then(|p| v1::PausePhase::try_from(p).ok())
            .map_or_else(|| "Live".to_owned(), |p| format!("{p:?}"));
        missions.push(MobileMission {
            id: ref_id(&m.r#ref),
            revision: ref_rev(&m.r#ref),
            project_id: m.project_id.clone(),
            root_id: m.root_id.clone(),
            title: m.title.clone(),
            pause_phase,
            running_count: counts.running,
            waiting_count: counts.waiting,
            needs_you_count: counts.needs_you,
            queued_count: counts.queued,
            done_count: counts.done,
            failed_count: counts.failed,
            stopped_count: counts.stopped,
            request_count: m.request_count,
            stale_since_ms: ts_ms(m.stale_since),
            archived: m.archived,
        });
    }

    let mut agent_plan_nodes: BTreeMap<&str, String> = BTreeMap::new();
    for node in snap.plan_nodes.values() {
        if !node.owner.is_empty() && !node.id.is_empty() {
            agent_plan_nodes
                .entry(node.owner.as_str())
                .or_insert(node.id.clone());
        }
    }
    for adoption in snap.live_plan_adoptions() {
        if !adoption.agent_id.is_empty() && !adoption.node_id.is_empty() {
            agent_plan_nodes
                .entry(adoption.agent_id.as_str())
                .or_insert(adoption.node_id.clone());
        }
    }

    let mut agents = Vec::with_capacity(snap.agents.len().min(limit));
    for (idx, (id, a)) in snap.agents.iter().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        let actual_depth = agent_depth(&snap.agents, id);
        let depth = u8::try_from(actual_depth.min(4)).unwrap_or(4);
        let state = a
            .state
            .and_then(|s| v1::AgentState::try_from(s).ok())
            .map_or(MobileAgentState::Queued, Into::into);
        let overlay = a.overlay.as_ref().map(|o| MobileReconnectingOverlay {
            error_class: error_class_name(o.error.as_ref().and_then(|e| e.class)),
            reason_code: o
                .error
                .as_ref()
                .map(|e| e.reason_code.clone())
                .unwrap_or_default(),
            attempt: o.attempt,
            retry_after_ms: o.error.as_ref().and_then(|e| e.retry_after_ms),
            since_ms: ts_ms(o.since),
            next_probe_at_ms: ts_ms(o.next_probe_at),
            last_ok_ms: ts_ms(o.last_ok),
            recovery_id: o.recovery_id.clone(),
        });
        agents.push(MobileAgentRow {
            id: ref_id(&a.r#ref),
            revision: ref_rev(&a.r#ref),
            parent_id: a.parent_id.clone(),
            thread_id: a.thread_id.clone(),
            title: a.title.clone(),
            role_key: a.role_key.clone(),
            depth,
            actual_depth,
            state,
            overlay,
            child_count: a.child_count,
            wave_id: a.wave_id.clone(),
            execution_environment_id: a.execution_environment_id.clone(),
            mission_id: snap.agent_mission(id),
            plan_node_id: agent_plan_nodes.get(id.as_str()).cloned(),
        });
    }

    let open = snap.open_requests();
    let mut needs_you = Vec::with_capacity(open.len().min(limit));
    for (idx, req) in open.into_iter().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        needs_you.push(project_owner_request(snap, req));
    }

    // Merge store batches with monotonic local batches; revision strictly wins.
    let mut merged_batches: BTreeMap<String, MobileRecoveryBatch> = snap
        .recovery_batches
        .values()
        .map(|b| {
            (
                b.recovery_id.clone(),
                MobileRecoveryBatch {
                    recovery_id: b.recovery_id.clone(),
                    revision: b.revision,
                    created_at_ms: ts_ms(b.created_at).unwrap_or(0),
                    total_leads: b.total_leads,
                    unresolved_count: b.unresolved_count,
                },
            )
        })
        .collect();
    for (id, batch) in &local.batches {
        let replace = merged_batches
            .get(id)
            .is_none_or(|cur| batch.revision >= cur.revision);
        if replace {
            merged_batches.insert(id.clone(), batch.clone());
        }
    }
    let recovery_banner = merged_batches
        .values()
        .filter(|b| {
            b.unresolved_count > 0
                && !snap.dismissed_recoveries.contains(&b.recovery_id)
                && !local.dismissed.contains(&b.recovery_id)
        })
        .max_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.recovery_id.cmp(&b.recovery_id))
        })
        .cloned();

    let mut merged_outcomes: BTreeMap<(String, String), MobileRecoveryLeadOutcome> = snap
        .recovery_outcomes
        .iter()
        .map(|(k, v)| (k.clone(), project_recovery_outcome(v)))
        .collect();
    for (k, v) in &local.outcomes {
        merged_outcomes.insert(k.clone(), v.clone());
    }
    let mut recovery_outcomes = Vec::with_capacity(merged_outcomes.len().min(limit));
    for (idx, outcome) in merged_outcomes.into_values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        recovery_outcomes.push(outcome);
    }

    let mut accounts = Vec::with_capacity(snap.accounts.len().min(limit));
    for (idx, acct) in snap.accounts.values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        let id = ref_id(&acct.r#ref);
        let status = acct
            .status
            .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok())
            .map_or(MobileAccountLifecycleStatus::Active, Into::into);
        let pending_status = acct
            .pending_status
            .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok())
            .map(Into::into);
        let health = acct
            .health
            .and_then(|h| v1::AccountHealth::try_from(h).ok())
            .map_or_else(|| "Unknown".to_owned(), |h| format!("{h:?}"));
        accounts.push(MobileAccountRow {
            id: id.clone(),
            revision: ref_rev(&acct.r#ref),
            harness_key: acct.harness_key.clone(),
            label: acct.label.clone(),
            status,
            pending_status,
            health,
            active_pins: snap.pins_on(&id) as u64,
            resets_at_ms: ts_ms(acct.resets_at),
            slots_used: acct.slots_used,
            slots_total: acct.slots_total,
            measured_at_ms: ts_ms(acct.measured_at),
        });
    }

    let mut fallback_policies = Vec::with_capacity(snap.policies.len().min(limit));
    for (idx, p) in snap.policies.values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        let (scope_kind, scope_value) = match p.scope.as_ref() {
            Some(v1::fallback_policy::Scope::MissionId(v)) => ("mission".to_owned(), v.clone()),
            Some(v1::fallback_policy::Scope::RoleKey(v)) => ("role".to_owned(), v.clone()),
            Some(v1::fallback_policy::Scope::PoolKey(v)) => ("pool".to_owned(), v.clone()),
            None => (String::new(), String::new()),
        };
        let primary = p.primary.clone().unwrap_or_default();
        let trigger = p.trigger.unwrap_or_default();
        let failback = p
            .failback
            .and_then(|f| v1::FailbackPolicy::try_from(f).ok())
            .map_or(MobileFailbackPolicy::NewAgentsImmediately, Into::into);
        fallback_policies.push(MobileFallbackPolicy {
            id: ref_id(&p.r#ref),
            revision: ref_rev(&p.r#ref),
            scope_kind,
            scope_value,
            primary_environment_id: primary.environment_id,
            primary_harness_key: primary.harness_key,
            primary_model_key: primary.model_key,
            primary_pool_key: primary.pool_key,
            primary_effort_key: primary.effort_key,
            primary_execution_mode: from_wire::<v1::RouteExecutionMode, _>(primary.execution_mode),
            entries: Vec::new(),
            on_macro_quota: trigger.on_macro_quota,
            on_provider_outage_after_secs: trigger.on_provider_outage_after_secs,
            on_model_error: trigger.on_model_error,
            on_offline_use_local: trigger.on_offline_use_local,
            failback,
        });
    }

    let mut environments = Vec::with_capacity(snap.environments.len().min(limit));
    for (idx, env) in snap.environments.values().enumerate() {
        if idx >= limit {
            truncated = true;
            break;
        }
        environments.push(MobileEnvironmentRow {
            id: ref_id(&env.r#ref),
            revision: ref_rev(&env.r#ref),
            name: env.name.clone(),
            latency_ms: env.latency_ms,
            last_contact_ms: ts_ms(env.last_contact),
            active_roots: env.active_roots,
            stale_since_ms: ts_ms(env.stale_since),
        });
    }

    let wave4 = project_wave4(snap, limit, &local.harness_capabilities, &mut truncated);

    let outbox_bounded = if outbox.len() > limit {
        truncated = true;
        outbox.into_iter().take(limit).collect()
    } else {
        outbox
    };

    MobileSnapshot {
        revision: snap.revision,
        environment_id: snap.environment_id.clone(),
        connection: snap.connection.into(),
        is_offline,
        missions,
        agents,
        needs_you,
        recovery_banner,
        recovery_outcomes,
        accounts,
        fallback_policies,
        environments,
        outbox: outbox_bounded,
        account_sources: wave4.account_sources,
        model_approval_policies: wave4.model_approval_policies,
        design_gates: wave4.design_gates,
        design_artifacts: wave4.design_artifacts,
        plan_adoptions: wave4.plan_adoptions,
        thread_read_grants: wave4.thread_read_grants,
        tab_bindings: wave4.tab_bindings,
        update_status: wave4.update_status,
        harnesses: wave4.harnesses,
        mission_roi_summaries: wave4.mission_roi_summaries,
        delegation_efficiency: wave4.delegation_efficiency,
        stale_collections: wave4.stale_collections,
        truncated,
    }
}

/// Projects a bare store snapshot with no local outbox or recovery state, for hosts and tests.
pub fn project_store_snapshot(
    snap: &StoreSnapshot,
    is_offline: bool,
    max_rows: usize,
) -> MobileSnapshot {
    project_snapshot(
        snap,
        is_offline,
        max_rows,
        Vec::new(),
        &LocalProjection::default(),
    )
}
