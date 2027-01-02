//! Akort client SDK: one transport-neutral `AkortClient`, the shared `AkortStore` reducer, `GrpcTransport` and the Shadow peer.

pub use akort_client_core::{identity, staging, transcripts};
pub use akort_client_grpc::mesh;
pub use akort_client_shadow as shadow;
pub use akort_proto::v1;

#[cfg(test)]
mod tests;

#[cfg(feature = "test-support")]
pub use akort_client_core::ShutdownProbe;
pub use akort_client_core::{
    AccountSourceStatus, ActivityFeed, ActivityMarks, AgentRouteState, AkortClient, AkortStore,
    AppliedCursor, ArtifactStream, ClientError, Collection, Command, ConnectionState,
    DelegationEfficiency, DesignGateNeed, DesignGatesRead, DeviceScope, DeviceSigner,
    DeviceStorage, DraftAttachment, DraftContent, DraftFence, DraftOp, HeldMessage,
    INLINE_COMPACT_SELECTION, Inbound, InterestPhase, InterestSpec, InterestStatus, InterestTable,
    LoadOlder, LocalBatch, LocalState, MAX_ACCOUNT_SOURCE_ROW_BYTES, MAX_ACCOUNT_SOURCES,
    MAX_ACTION_PROMPT_REQUEST_ROW_BYTES, MAX_ATTACHMENT_METADATA_BYTES, MAX_ATTACHMENT_ROW_BYTES,
    MAX_ATTACHMENTS_PER_ITEM, MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES, MAX_DESIGN_ARTIFACT_ROW_BYTES,
    MAX_DESIGN_ARTIFACTS, MAX_DESIGN_GATE_ROW_BYTES, MAX_DESIGN_GATES, MAX_DRAFT_BYTES,
    MAX_IMPORT_ITEM_ROW_BYTES, MAX_IMPORT_ITEMS, MAX_IMPORT_MANIFEST_ROW_BYTES,
    MAX_IMPORT_MANIFESTS, MAX_MODEL_APPROVAL_POLICIES, MAX_MODEL_APPROVAL_POLICY_ROW_BYTES,
    MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES, MAX_PLAN_ADOPTION_ROW_BYTES, MAX_PLAN_ADOPTIONS,
    MAX_PR_GUIDE_ENTRIES, MAX_PR_GUIDE_ENTRY_ROW_BYTES, MAX_PROJECT_ROW_BYTES, MAX_PROJECTS,
    MAX_REQUESTS_RESIDENCY, MAX_TAB_BINDING_ROW_BYTES, MAX_TAB_BINDINGS,
    MAX_THREAD_READ_GRANT_ROW_BYTES, MAX_THREAD_READ_GRANTS, MAX_TRANSCRIPT_ATTACHMENTS_BYTES,
    MAX_UPDATE_STATUS_ROW_BYTES, MemoryDeviceStorage, NamedLoginOutcome, NeedsYouKind,
    NeedsYouSource, OlderState, PagedList, PairingFailure, PairingInput, PendingCommand,
    PendingContext, PendingIntent, PendingPair, PendingPhase, PendingPreview, ProviderListing,
    QueueEdit, QueueEntry, RecoveryBanner, RemoteRoute, RequestRows, RouteHop, RouteKind, Rpc,
    SendOptions, SentCommand, SentPhase, StoreIndexes, StoreSnapshot, StoredDrafts, SyncAction,
    ThreadPin, ThreadSummaries, ThreadSummary, ThreadWindow, TranscriptChunk, Transcripts,
    WindowDiff, account_provider, continue_account_login_request, decode_attachment_proto,
    decode_transcript_attachments, estimate_account_source_row_bytes, estimate_attachment_bytes,
    estimate_design_artifact_row_bytes, estimate_design_gate_row_bytes,
    estimate_import_item_row_bytes, estimate_import_manifest_row_bytes,
    estimate_model_approval_policy_row_bytes, estimate_owner_request_row_bytes,
    estimate_plan_adoption_row_bytes, estimate_pr_guide_entry_row_bytes,
    estimate_project_row_bytes, estimate_tab_binding_row_bytes,
    estimate_thread_read_grant_row_bytes, estimate_update_status_row_bytes, fetch_artifact_request,
    get_model_approval_policy_request, get_project_favicon_request, get_project_request,
    get_resource_usage_request, get_update_status_request, list_account_sources_request,
    list_import_items_request, list_project_records_request, list_review_guide_request,
    list_tab_bindings_request, list_thread_read_grants_request, list_transcript_bounded_request,
    mint_bridge_token_request, named_login_outcome, next_draft_seq, parse_query,
    subscribe_request_digest, subscribe_scope_digest, validate_transcript_attachments,
};
pub use akort_client_grpc::{
    BackendMode, ConnectedClient, GrpcAuth, GrpcTransport, RelayTls, attach_desktop, connect,
    connect_with_auth, http_uri,
};
pub use shadow::{ScenarioInput, ShadowBackend, ShadowControls};
