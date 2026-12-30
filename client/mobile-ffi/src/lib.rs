#![forbid(unsafe_code)]

pub mod actions;
pub mod docs;
pub mod drafts;
pub mod hosts;
mod keyed_file;
pub mod outbox;
pub mod records;
pub mod session;
pub mod wave4;
mod wave4_actions;

uniffi::setup_scaffolding!();

pub use actions::{
    MobileDeepLinkTarget, MobileDevicesPage, MobileMarker, MobileMarkersPage, MobileMissionsPage,
    MobilePairedDevice, MobilePushPlatform, MobilePushPrivacy, MobileRequestsPage, parse_deep_link,
};
pub use docs::{
    MobileDocContent, MobileDocKind, MobileDocMeta, MobileDocReadResult, MobileDocSectionHit,
    MobileDocTocEntry, MobileDocsForFilesResult, MobileDocsIndexPage, MobileDocsSearchPage,
};
pub use drafts::new_request_id;
pub use hosts::{
    InMemorySecretStore, MobileHost, MobileHostModes, MobileHostStatus, MobileHosts,
    MobilePendingPairing, MobileRouteHop, MobileRouteKind, MobileRouteMode, SecureSecretStore,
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
    MobileResumeAllResult, MobileSnapshot, MobileSteerMethod, project_store_snapshot,
};
pub use session::{MobileObserver, MobileSession};
pub use wave4::*;
