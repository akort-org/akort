//! Client core: the transport-neutral `AkortClient` trait, commands, reactive store, sync, outbox, identity and pure pairing.

pub use akort_proto::v1;

#[doc(hidden)]
pub mod client;
#[doc(hidden)]
pub mod command;
mod error;
#[doc(hidden)]
pub mod identity;
mod outbox;
#[doc(hidden)]
pub mod pairing;
mod project_sync;
mod search;
pub mod staging;
mod store;
#[doc(hidden)]
pub mod sync;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
pub mod transcripts;

#[cfg(feature = "test-support")]
pub use client::ShutdownProbe;
pub use client::{
    AkortClient, ArtifactStream, Inbound, PairingInput, RemoteRoute, RouteHop, RouteKind, Rpc,
    continue_account_login_request, fetch_artifact_request, get_model_approval_policy_request,
    get_project_favicon_request, get_project_request, get_resource_usage_request,
    get_update_status_request, list_account_sources_request, list_import_items_request,
    list_project_records_request, list_review_guide_request, list_tab_bindings_request,
    list_thread_read_grants_request, list_transcript_bounded_request, mint_bridge_token_request,
};
pub use command::Command;
pub use error::{ClientError, PairingFailure};
pub use identity::{DeviceSigner, subscribe_request_digest, subscribe_scope_digest};
pub use outbox::{
    AppliedCursor, DeviceScope, DeviceStorage, DraftAttachment, DraftContent, DraftFence, DraftOp,
    HeldMessage, LocalBatch, LocalState, MAX_DRAFT_BYTES, MemoryDeviceStorage, PendingIntent,
};
pub use pairing::{PendingContext, PendingPair};
pub use search::parse_query;
pub use store::{
    AccountSourceStatus, ActivityFeed, ActivityMarks, AgentRouteState, AkortStore, ConnectionState,
    DelegationEfficiency, DesignGateNeed, DesignGatesRead, INLINE_COMPACT_SELECTION,
    MAX_ACCOUNT_SOURCE_ROW_BYTES, MAX_ACCOUNT_SOURCES, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES,
    MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES, MAX_DESIGN_ARTIFACT_ROW_BYTES, MAX_DESIGN_ARTIFACTS,
    MAX_DESIGN_GATE_ROW_BYTES, MAX_DESIGN_GATES, MAX_IMPORT_ITEM_ROW_BYTES, MAX_IMPORT_ITEMS,
    MAX_IMPORT_MANIFEST_ROW_BYTES, MAX_IMPORT_MANIFESTS, MAX_MODEL_APPROVAL_POLICIES,
    MAX_MODEL_APPROVAL_POLICY_ROW_BYTES, MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES,
    MAX_PLAN_ADOPTION_ROW_BYTES, MAX_PLAN_ADOPTIONS, MAX_PR_GUIDE_ENTRIES,
    MAX_PR_GUIDE_ENTRY_ROW_BYTES, MAX_PROJECT_ROW_BYTES, MAX_PROJECTS, MAX_REQUESTS_RESIDENCY,
    MAX_TAB_BINDING_ROW_BYTES, MAX_TAB_BINDINGS, MAX_THREAD_READ_GRANT_ROW_BYTES,
    MAX_THREAD_READ_GRANTS, MAX_UPDATE_STATUS_ROW_BYTES, NamedLoginOutcome, NeedsYouKind,
    NeedsYouSource, PagedList, PendingCommand, PendingPhase, PendingPreview, ProviderListing,
    QueueEdit, QueueEntry, RecoveryBanner, RequestRows, ResumedRecovery, SendOptions, SentCommand,
    SentPhase, StoreIndexes, StoreSnapshot, StoredDrafts, ThreadPin, account_provider,
    estimate_account_source_row_bytes, estimate_design_artifact_row_bytes,
    estimate_design_gate_row_bytes, estimate_import_item_row_bytes,
    estimate_import_manifest_row_bytes, estimate_model_approval_policy_row_bytes,
    estimate_owner_request_row_bytes, estimate_plan_adoption_row_bytes,
    estimate_pr_guide_entry_row_bytes, estimate_project_row_bytes, estimate_tab_binding_row_bytes,
    estimate_thread_read_grant_row_bytes, estimate_update_status_row_bytes, named_login_outcome,
    next_draft_seq,
};
pub use sync::{
    Collection, InterestPhase, InterestSpec, InterestStatus, InterestTable,
    MAX_ATTACHMENT_METADATA_BYTES, MAX_ATTACHMENT_ROW_BYTES, MAX_ATTACHMENTS_PER_ITEM,
    MAX_TRANSCRIPT_ATTACHMENTS_BYTES, SyncAction, decode_attachment_proto,
    decode_transcript_attachments, estimate_attachment_bytes, validate_transcript_attachments,
};
pub use transcripts::{
    LoadOlder, OlderState, ThreadSummaries, ThreadSummary, ThreadWindow, TranscriptChunk,
    Transcripts, WindowDiff,
};
