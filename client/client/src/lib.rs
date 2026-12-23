//! Akort client SDK: one transport-neutral `AkortClient`, the shared `AkortStore` reducer, `GrpcTransport` and the Shadow peer.

pub use akort_proto::v1;

mod client;
mod command;
mod error;
mod grpc;
mod identity;
pub mod mesh;
mod outbox;
mod pairing;
mod project_sync;
mod relay_pairing;
mod search;
pub mod shadow;
pub mod staging;
mod store;
mod sync;
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only the SDK's own tests call it")
)]
mod test_support;
#[cfg(test)]
mod tests;
pub mod transcripts;
mod transport;

#[cfg(feature = "test-support")]
pub use client::ShutdownProbe;
pub use client::{
    AkortClient, ArtifactStream, Inbound, PairingInput, RemoteRoute, RouteHop, RouteKind, Rpc,
    fetch_artifact_request, get_model_approval_policy_request, get_project_favicon_request,
    get_project_request, get_update_status_request, invoke_browser_tool_request,
    list_account_sources_request, list_import_items_request, list_project_records_request,
    list_review_guide_request, list_tab_bindings_request, list_thread_read_grants_request,
    list_transcript_bounded_request, mint_bridge_token_request,
};
pub use command::Command;
pub use error::{ClientError, PairingFailure};
pub use grpc::{GrpcAuth, GrpcTransport, http_uri};
pub use identity::{DeviceSigner, subscribe_request_digest, subscribe_scope_digest};
pub use mesh::{PendingContext, PendingPair};
pub use outbox::{
    AppliedCursor, DeviceScope, DeviceStorage, LocalBatch, LocalState, MemoryDeviceStorage,
    PendingIntent,
};
pub use search::parse_query;
pub use shadow::{ScenarioInput, ShadowBackend, ShadowControls};
pub use store::{
    AccountSourceStatus, AgentRouteState, AkortStore, ConnectionState, DelegationEfficiency,
    INLINE_COMPACT_SELECTION, MAX_ACCOUNT_SOURCE_ROW_BYTES, MAX_ACCOUNT_SOURCES,
    MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES, MAX_DESIGN_ARTIFACT_ROW_BYTES, MAX_DESIGN_ARTIFACTS,
    MAX_DESIGN_GATE_ROW_BYTES, MAX_DESIGN_GATES, MAX_IMPORT_ITEM_ROW_BYTES, MAX_IMPORT_ITEMS,
    MAX_IMPORT_MANIFEST_ROW_BYTES, MAX_IMPORT_MANIFESTS, MAX_MODEL_APPROVAL_POLICIES,
    MAX_MODEL_APPROVAL_POLICY_ROW_BYTES, MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES,
    MAX_PLAN_ADOPTION_ROW_BYTES, MAX_PLAN_ADOPTIONS, MAX_PR_GUIDE_ENTRIES,
    MAX_PR_GUIDE_ENTRY_ROW_BYTES, MAX_PROJECT_ROW_BYTES, MAX_PROJECTS, MAX_REQUESTS_RESIDENCY,
    MAX_TAB_BINDING_ROW_BYTES, MAX_TAB_BINDINGS, MAX_THREAD_READ_GRANT_ROW_BYTES,
    MAX_THREAD_READ_GRANTS, MAX_UPDATE_STATUS_ROW_BYTES, NamedLoginOutcome, NeedsYouKind,
    NeedsYouSource, PagedList, PendingCommand, PendingPhase, PendingPreview, QueueEdit, QueueEntry,
    RecoveryBanner, RequestRows, SendOptions, StoreIndexes, StoreSnapshot, ThreadPin,
    account_provider, estimate_account_source_row_bytes, estimate_design_artifact_row_bytes,
    estimate_design_gate_row_bytes, estimate_import_item_row_bytes,
    estimate_import_manifest_row_bytes, estimate_model_approval_policy_row_bytes,
    estimate_owner_request_row_bytes, estimate_plan_adoption_row_bytes,
    estimate_pr_guide_entry_row_bytes, estimate_project_row_bytes, estimate_tab_binding_row_bytes,
    estimate_thread_read_grant_row_bytes, estimate_update_status_row_bytes, named_login_outcome,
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
pub use transport::{BackendMode, ConnectedClient, RelayTls, connect, connect_with_auth};
