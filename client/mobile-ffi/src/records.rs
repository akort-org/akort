use std::collections::BTreeMap;

use akort_client::{
    AkortStore, BackendMode, ClientError, ConnectionState, MAX_ATTACHMENT_METADATA_BYTES,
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

mod projection;

pub use projection::project_store_snapshot;
pub(crate) use projection::{
    project_mission, project_owner_request, project_receipt, project_recovery_lead,
    project_resume_all, project_snapshot, ref_id, ref_rev, ts_ms,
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
            ClientError::Unauthorized(message) | ClientError::OwnerOnly(message) => {
                Self::Unauthorized { message }
            }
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
    /// Why the host refused the message; it is never sent again and waits for the user to discard it.
    pub refused_code: Option<String>,
    /// Why the last attempt did not settle the message; the next flush tries again.
    pub send_error: Option<String>,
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
    /// Why the outbox as a whole, or a request in it that is not a draft, could not be settled.
    pub outbox_error: Option<String>,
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
