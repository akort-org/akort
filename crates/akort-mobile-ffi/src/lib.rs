pub mod actions;
pub mod docs;
pub mod hosts;
pub mod outbox;
pub mod records;
pub mod session;
pub mod wave4;
mod wave4_actions;

uniffi::setup_scaffolding!();

pub use docs::{
    MobileDocContent, MobileDocKind, MobileDocMeta, MobileDocReadResult, MobileDocSectionHit,
    MobileDocTocEntry, MobileDocsIndexPage, MobileDocsSearchPage,
};
pub use hosts::{
    MobileHost, MobileHostModes, MobileHostStatus, MobileHosts, MobilePendingPairing,
    MobileRouteHop, MobileRouteKind, MobileRouteMode,
};
pub use outbox::MobileDeviceStorage;
pub use records::{
    DEFAULT_MAX_ROWS, MAX_MOBILE_ARTIFACT_BYTES, MAX_MOBILE_ATTACHMENT_METADATA_BYTES,
    MAX_MOBILE_ATTACHMENTS_PER_ITEM, MAX_MOBILE_TRANSCRIPT_ATTACHMENTS_BYTES,
    MobileAccountDrainPolicy, MobileAccountLifecycleStatus, MobileAccountRow, MobileAgentRow,
    MobileAgentState, MobileApprovalDecision, MobileBackendMode, MobileConnectionState,
    MobileDecisionOption, MobileEnvironmentRow, MobileError, MobileFailbackPolicy,
    MobileFallbackEntry, MobileFallbackPolicy, MobileMission, MobileNeedsYouRequest,
    MobileOutboxEntry, MobilePairingFailure, MobileReceipt, MobileReceiptPhase,
    MobileReconnectingOverlay, MobileRecoveryBatch, MobileRecoveryLeadEntry,
    MobileRecoveryLeadOutcome, MobileRecoveryOutcomeStatus, MobileRequestAnswer,
    MobileResumeAllResult, MobileSearchHit, MobileSearchResult, MobileSnapshot, MobileSteerMethod,
    project_store_snapshot,
};
pub use session::{MobileObserver, MobileSession};
pub use wave4::*;
