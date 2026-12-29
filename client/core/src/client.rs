use std::future::Future;
use std::pin::Pin;

use tokio_stream::wrappers::ReceiverStream;
use zeroize::{Zeroize, Zeroizing};

use crate::ClientError;
use crate::v1;

/// An owned, sendable RPC future; each call clones the handles it awaits.
pub type Rpc<T> = Pin<Box<dyn Future<Output = Result<T, ClientError>> + Send + 'static>>;

/// Inbound half of `EventStreamService.SyncEvents`.
pub type Inbound = Pin<
    Box<dyn tokio_stream::Stream<Item = Result<v1::ServerFrame, ClientError>> + Send + 'static>,
>;

/// Inbound server stream of `ArtifactService.FetchArtifact`.
pub type ArtifactStream = Pin<
    Box<dyn tokio_stream::Stream<Item = Result<v1::ArtifactChunk, ClientError>> + Send + 'static>,
>;

/// What a joiner holds when it starts pairing. `Debug` redacts the QR secret and typed code, and both
/// are zeroized on drop.
#[derive(Clone, PartialEq)]
pub enum PairingInput {
    Qr(v1::PairingQr),
    /// `LLLLLLLL-SSSSSSSSSS`: a public locator and a secret.
    TypedCode {
        address: String,
        code: String,
    },
}

impl std::fmt::Debug for PairingInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Qr(qr) => f
                .debug_struct("Qr")
                .field("offer_id", &qr.offer_id)
                .field("origin_env_id", &qr.origin_env_id)
                .field("coordination_url", &qr.coordination_url)
                .field("secret", &"[REDACTED]")
                .finish_non_exhaustive(),
            Self::TypedCode { address, .. } => f
                .debug_struct("TypedCode")
                .field("address", address)
                .field("code", &"[REDACTED]")
                .finish(),
        }
    }
}

impl Drop for PairingInput {
    fn drop(&mut self) {
        match self {
            Self::Qr(qr) => qr.secret.zeroize(),
            Self::TypedCode { code, .. } => code.zeroize(),
        }
    }
}

impl PairingInput {
    /// Parses a scanned `akort-pair-v1:` QR; the Mode 2 locator it carries (iff Mode 2 is on) is kept.
    pub fn from_qr_text(text: &str) -> Result<Self, ClientError> {
        let text = text.trim();
        if text.len() > akort_mesh::pake::MAX_QR_TEXT_LEN {
            return Err(ClientError::Pairing(crate::PairingFailure::Invalid));
        }
        let qr = akort_mesh::pake::parse_qr_payload(text)
            .map_err(|error| ClientError::InvalidArgument(error.to_string()))?;
        let (coordination_url, origin_node_pub, locator) = match qr.coordination {
            Some(c) => (
                Some(c.coordination_url),
                Some(c.origin_node_pub),
                Some(c.locator),
            ),
            None => (None, None, None),
        };
        Ok(Self::Qr(v1::PairingQr {
            offer_id: qr.offer_id,
            origin_env_id: qr.origin_env_id,
            origin_ed25519_pub: qr.origin_ed25519_pub.to_vec(),
            origin_noise_x25519_pub: qr.origin_noise_x25519_pub.to_vec(),
            origin_sealing_x25519_pub: qr.origin_sealing_x25519_pub.to_vec(),
            tls_spki_sha256: qr.tls_spki_sha256.to_vec(),
            coordination_url,
            origin_node_pub,
            secret: qr.secret.to_vec(),
            locator,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    DirectTls,
    MeshNoise,
    Coord,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteHop {
    pub kind: RouteKind,
    pub endpoint: String,
}

/// An environment's routes in the operator's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRoute {
    pub env_id: String,
    pub hops: Vec<RouteHop>,
}

fn unsupported<T: Send + 'static>(method: &'static str) -> Rpc<T> {
    Box::pin(async move {
        Err(ClientError::IncompatibleProtocol(format!(
            "{method} unsupported by this backend"
        )))
    })
}

/// Calls `$callback!` with every unary RPC of the `akort.v1` services, grouped by generated client.
#[doc(hidden)]
#[macro_export]
macro_rules! for_each_unary_rpc {
    ($callback:ident) => {
        $callback! {
            mission_service_client::MissionServiceClient {
                list_projects(ListProjectsRequest) -> ListProjectsResponse;
                list_imports(ListImportsRequest) -> ListImportsResponse;
                list_import_items(ListImportItemsRequest) -> ListImportItemsResponse;
                list_missions(ListMissionsRequest) -> ListMissionsResponse;
                list_waves(ListWavesRequest) -> ListWavesResponse;
                list_transcript(ListTranscriptRequest) -> ListTranscriptResponse;
                list_markers(ListMarkersRequest) -> ListMarkersResponse;
                list_queue(ListQueueRequest) -> ListQueueResponse;
                list_stages(ListStagesRequest) -> ListStagesResponse;
                list_checks(ListChecksRequest) -> ListChecksResponse;
                list_todos(ListTodosRequest) -> ListTodosResponse;
                list_requests(ListRequestsRequest) -> ListRequestsResponse;
                list_blockers(ListBlockersRequest) -> ListBlockersResponse;
                list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse;
                list_chunks(ListChunksRequest) -> ListChunksResponse;
                list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
                stage_batch(StageBatchRequest) -> Receipt;
                get_receipt(ReceiptQuery) -> ReceiptLookup;
                create_project(CreateProjectRequest) -> Receipt;
                preview_import(PreviewImportRequest) -> Receipt;
                stage_import(StageImportRequest) -> Receipt;
                commit_import(CommitImportRequest) -> Receipt;
                cancel_import(CancelImportRequest) -> Receipt;
                remove_import(RemoveImportRequest) -> Receipt;
                create_mission(CreateMissionRequest) -> Receipt;
                archive_mission(ArchiveMissionRequest) -> Receipt;
                send(SendRequest) -> Receipt;
                queue(QueueRequest) -> Receipt;
                edit_queue(EditQueueRequest) -> Receipt;
                steer(SteerRequest) -> Receipt;
                answer_request(AnswerRequestRequest) -> Receipt;
                update_stage(UpdateStageRequest) -> Receipt;
                update_todo(UpdateTodoRequest) -> Receipt;
                ask_parent(AskParentRequest) -> Receipt;
                escalate(EscalateRequest) -> Receipt;
                set_permissions(SetPermissionsRequest) -> Receipt;
                create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt;
                revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt;
            }
            tree_service_client::TreeServiceClient {
                list_subtree(ListSubtreeRequest) -> ListSubtreeResponse;
                list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
                list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse;
                list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse;
                list_watchers(ListWatchersRequest) -> ListWatchersResponse;
                list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
                list_processes(ListProcessesRequest) -> ListProcessesResponse;
                list_logs(ListLogsRequest) -> ListLogsResponse;
                spawn(SpawnRequest) -> Receipt;
                stop_agent(StopAgentRequest) -> Receipt;
                stop_subtree(StopSubtreeRequest) -> Receipt;
                stop_all(StopAllRequest) -> Receipt;
                resume_agent(ResumeAgentRequest) -> Receipt;
                restart_agent(RestartAgentRequest) -> Receipt;
                pause_tree(PauseTreeRequest) -> Receipt;
                resume_tree(ResumeTreeRequest) -> Receipt;
                set_watcher(SetWatcherRequest) -> Receipt;
                kill_process(KillProcessRequest) -> Receipt;
                open_wave(OpenWaveRequest) -> Receipt;
                seal_wave(SealWaveRequest) -> Receipt;
                notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt;
                list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse;
                list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse;
                resume_all(ResumeAllRequest) -> ResumeAllResponse;
                list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse;
            }
            plan_service_client::PlanServiceClient {
                list_nodes(ListNodesRequest) -> ListNodesResponse;
                list_edges(ListEdgesRequest) -> ListEdgesResponse;
                list_delta(ListDeltaRequest) -> ListDeltaResponse;
                list_findings(ListFindingsRequest) -> ListFindingsResponse;
                list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
                list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse;
                list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse;
                list_contracts(ListContractsRequest) -> ListContractsResponse;
                list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse;
                get_lane_gate(Target) -> LaneGate;
                lane_inspect(Target) -> LaneInspection;
                get_scope(Target) -> LeadScope;
                check_scope_criteria(Target) -> ScopeCriteriaReport;
                edit_node(EditNodeRequest) -> Receipt;
                review_delta(ReviewDeltaRequest) -> Receipt;
                run_ready(RunReadyRequest) -> Receipt;
                grant_files(GrantFilesRequest) -> Receipt;
                release_files(ReleaseFilesRequest) -> Receipt;
                publish_contract(PublishContractRequest) -> Receipt;
                plan_verify_lane(PlanVerifyLaneRequest) -> Receipt;
                review_submit(ReviewSubmitRequest) -> Receipt;
                triage_finding(TriageFindingRequest) -> Receipt;
                update_finding(UpdateFindingRequest) -> Receipt;
                mark_done(MarkDoneRequest) -> Receipt;
                land_lane(LandLaneRequest) -> Receipt;
                retry_landing(RetryLandingRequest) -> Receipt;
                compact_plan(CompactPlanRequest) -> Receipt;
                update_scope(UpdateScopeRequest) -> Receipt;
                adopt_agent(AdoptAgentRequest) -> Receipt;
                attach_design(AttachDesignRequest) -> Receipt;
                get_design_gate(Target) -> DesignGate;
                approve_design(ApproveDesignRequest) -> Receipt;
                revise_design(ReviseDesignRequest) -> Receipt;
                waive_design_gate(WaiveDesignGateRequest) -> Receipt;
            }
            pr_service_client::PrServiceClient {
                list_prs(ListPrsRequest) -> ListPrsResponse;
                list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse;
                list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
                list_threads(ListThreadsRequest) -> ListThreadsResponse;
                list_changes(ListChangesRequest) -> ListChangesResponse;
                list_hunks(ListHunksRequest) -> ListHunksResponse;
                link_pr(LinkPrRequest) -> Receipt;
                unlink_pr(UnlinkPrRequest) -> Receipt;
                watch_pr(WatchPrRequest) -> Receipt;
                generate_guide(GenerateGuideRequest) -> Receipt;
                reply(ReplyRequest) -> Receipt;
                resolve_thread(ResolveThreadRequest) -> Receipt;
                approve_pr(ApprovePrRequest) -> Receipt;
                withdraw_merge(WithdrawMergeRequest) -> Receipt;
            }
            routing_service_client::RoutingServiceClient {
                list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse;
                list_models(ListModelsRequest) -> ListModelsResponse;
                list_pools(ListPoolsRequest) -> ListPoolsResponse;
                list_accounts(ListAccountsRequest) -> ListAccountsResponse;
                list_pins(ListPinsRequest) -> ListPinsResponse;
                list_quotas(ListQuotasRequest) -> ListQuotasResponse;
                list_usage(ListUsageRequest) -> ListUsageResponse;
                get_mission_roi_summary(Target) -> MissionRoiSummary;
                list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse;
                list_policies(ListPoliciesRequest) -> ListPoliciesResponse;
                list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse;
                list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse;
                list_roles(ListRolesRequest) -> ListRolesResponse;
                list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse;
                register_harness(RegisterHarnessRequest) -> Receipt;
                discover_models(DiscoverModelsRequest) -> Receipt;
                connect_account(ConnectAccountRequest) -> Receipt;
                set_fallback_policy(SetFallbackPolicyRequest) -> Receipt;
                failback(FailbackRequest) -> Receipt;
                update_role(UpdateRoleRequest) -> Receipt;
                set_mcp_server(SetMcpServerRequest) -> Receipt;
                set_account_status(SetAccountStatusRequest) -> Receipt;
                set_agent_route(SetAgentRouteRequest) -> Receipt;
                get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy;
                set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt;
                approve_model(ApproveModelRequest) -> Receipt;
                deny_model(DenyModelRequest) -> Receipt;
                list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse;
                add_account_source(AddAccountSourceRequest) -> Receipt;
                update_account_source(UpdateAccountSourceRequest) -> Receipt;
                remove_account_source(RemoveAccountSourceRequest) -> Receipt;
                reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt;
            }
            environment_service_client::EnvironmentServiceClient {
                list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse;
                list_routes(ListRoutesRequest) -> ListRoutesResponse;
                list_devices(ListDevicesRequest) -> ListDevicesResponse;
                list_leases(ListLeasesRequest) -> ListLeasesResponse;
                list_waiters(ListWaitersRequest) -> ListWaitersResponse;
                list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse;
                list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
                begin_pairing(BeginPairingRequest) -> Receipt;
                pair_device(PairDeviceRequest) -> Receipt;
                revoke_device(RevokeDeviceRequest) -> Receipt;
                link_environment(LinkEnvironmentRequest) -> Receipt;
                unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
                dispatch_branch(DispatchBranchRequest) -> Receipt;
                handoff_mission(HandoffMissionRequest) -> Receipt;
                prepare_transfer(PrepareTransferRequest) -> Receipt;
                deliver_peer_message(DeliverPeerMessageRequest) -> Receipt;
                acquire_lease(AcquireLeaseRequest) -> Receipt;
                release_lease(ReleaseLeaseRequest) -> Receipt;
                cancel_wait(CancelWaitRequest) -> Receipt;
                force_release(ForceReleaseRequest) -> Receipt;
                declare_resource(DeclareResourceRequest) -> Receipt;
            }
            search_service_client::SearchServiceClient {
                search(SearchRequest) -> SearchResponse;
            }
            browser_service_client::BrowserServiceClient {
                list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse;
                bind_tab(BindTabRequest) -> Receipt;
                unbind_tab(UnbindTabRequest) -> Receipt;
                invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;
                mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse;
                revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt;
            }
            update_service_client::UpdateServiceClient {
                get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
                check_for_update(CheckForUpdateRequest) -> Receipt;
                stage_update(StageUpdateRequest) -> Receipt;
                apply_update(ApplyUpdateRequest) -> Receipt;
                cancel_update(CancelUpdateRequest) -> Receipt;
                set_update_policy(SetUpdatePolicyRequest) -> Receipt;
            }
        }
    };
}
#[doc(hidden)]
pub use for_each_unary_rpc;

/// Like `for_each_unary_rpc!`, for RPCs whose trait method (`$trait_method`) differs from the generated
/// client method (`$rpc_method`) so it cannot collide with another service's RPC of the same name.
#[doc(hidden)]
#[macro_export]
macro_rules! for_each_extended_unary_rpc {
    ($callback:ident) => {
        $callback! {
            docs_service_client::DocsServiceClient {
                docs_index => index(DocsIndexRequest) -> DocsIndexResponse;
                docs_for_files => for_files(DocsForFilesRequest) -> DocsForFilesResponse;
                docs_search => search(DocsSearchRequest) -> DocsSearchResponse;
                docs_read => read(DocsReadRequest) -> DocsReadResponse;
                docs_list_stale => list_stale(DocsListStaleRequest) -> DocsListStaleResponse;
                docs_upsert => upsert(DocsUpsertRequest) -> Receipt;
                docs_mark_verified => mark_verified(DocsMarkVerifiedRequest) -> Receipt;
                docs_rebuild_index => rebuild_index(DocsRebuildIndexRequest) -> Receipt;
                set_project_repo => set_project_repo(SetProjectRepoRequest) -> Receipt;
            }
            artifact_service_client::ArtifactServiceClient {
                upload_artifact => upload_artifact(UploadArtifactRequest) -> UploadArtifactResponse;
                render_design_preview => render_design_preview(RenderDesignPreviewRequest) -> RenderDesignPreviewResponse;
            }
            mission_service_client::MissionServiceClient {
                send_with_attachments => send_with_attachments(SendWithAttachmentsRequest) -> Receipt;
                rename_mission => rename_mission(RenameMissionRequest) -> Receipt;
                regenerate_mission_title => regenerate_mission_title(RegenerateMissionTitleRequest) -> Receipt;
                clear_context => clear_context(ClearContextRequest) -> Receipt;
            }
            environment_service_client::EnvironmentServiceClient {
                register_push_token => register_push_token(RegisterPushTokenRequest) -> Receipt;
                launch_local_account_login => launch_local_account_login(LaunchLocalAccountLoginRequest) -> Receipt;
                continue_account_login => continue_account_login(ContinueAccountLoginRequest) -> ContinueAccountLoginResponse;
            }
            plan_service_client::PlanServiceClient {
                list_node_pipelining => list_node_pipelining(ListNodePipeliningRequest) -> ListNodePipeliningResponse;
                reconcile_upstream => reconcile_upstream(ReconcileUpstreamRequest) -> Receipt;
            }
            schedule_service_client::ScheduleServiceClient {
                upsert_scheduled_task => upsert_scheduled_task(UpsertScheduledTaskRequest) -> Receipt;
                list_scheduled_tasks => list_scheduled_tasks(ListScheduledTasksRequest) -> ListScheduledTasksResponse;
                delete_scheduled_task => delete_scheduled_task(DeleteScheduledTaskRequest) -> Receipt;
                run_scheduled_task_now => run_scheduled_task_now(RunScheduledTaskNowRequest) -> Receipt;
            }
            project_service_client::ProjectServiceClient {
                get_project => get_project(GetProjectRequest) -> GetProjectResponse;
                list_project_records => list_projects(ListProjectRecordsRequest) -> ListProjectRecordsResponse;
                upsert_project => upsert_project(UpsertProjectRequest) -> Receipt;
                update_project => update_project(UpdateProjectRequest) -> Receipt;
                get_project_favicon => get_project_favicon(GetProjectFaviconRequest) -> GetProjectFaviconResponse;
            }
        }
    };
}
#[doc(hidden)]
pub use for_each_extended_unary_rpc;

/// The daemon's unary upload cap (`MAX_FETCH_ARTIFACT_BYTES`).
pub const MAX_UPLOAD_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
const MAX_UPLOAD_MEDIA_TYPE_BYTES: usize = 256;
const MAX_UPLOAD_FILENAME_BYTES: usize = 512;
const MAX_UPLOAD_SCOPE_ID_BYTES: usize = 256;

fn invalid_argument(message: impl Into<String>) -> ClientError {
    ClientError::InvalidArgument(message.into())
}

fn bounded_text(field: &str, value: &str, max: usize) -> Result<(), ClientError> {
    if value.len() > max || value.chars().any(char::is_control) {
        return Err(invalid_argument(format!(
            "{field} must be at most {max} bytes without control characters"
        )));
    }
    Ok(())
}

fn upload_scope(
    field: &str,
    request: Option<&String>,
    target: Option<&String>,
) -> Result<(), ClientError> {
    let Some(id) = request else {
        return Ok(());
    };
    bounded_text(field, id, MAX_UPLOAD_SCOPE_ID_BYTES)?;
    if !id.is_empty() && target.is_some_and(|scoped| !scoped.is_empty() && scoped != id) {
        return Err(invalid_argument(format!(
            "{field} conflicts with target.{field}"
        )));
    }
    Ok(())
}

/// Mirrors the daemon's `validate_upload` so a bad upload fails before the bytes cross the wire.
pub fn upload_artifact_request(
    target: v1::Target,
    media_type: impl Into<String>,
    filename: impl Into<String>,
    data: Vec<u8>,
    thread_id: Option<String>,
    mission_id: Option<String>,
) -> Result<v1::UploadArtifactRequest, ClientError> {
    if data.len() > MAX_UPLOAD_ARTIFACT_BYTES {
        return Err(invalid_argument(format!(
            "artifact exceeds the {MAX_UPLOAD_ARTIFACT_BYTES} byte upload cap"
        )));
    }
    let media_type = media_type.into();
    let token =
        |part: &str| !part.is_empty() && !part.chars().any(|c| c.is_whitespace() || c.is_control());
    let well_formed = media_type.len() <= MAX_UPLOAD_MEDIA_TYPE_BYTES
        && media_type
            .split_once('/')
            .is_some_and(|(ty, sub)| token(ty) && token(sub) && !sub.contains('/'));
    if !well_formed {
        return Err(invalid_argument(
            "media_type must be a 1..=256 byte type/subtype",
        ));
    }
    let filename = filename.into();
    if bounded_text("filename", &filename, MAX_UPLOAD_FILENAME_BYTES).is_err()
        || filename.contains(['/', '\\'])
        || filename.contains("..")
    {
        return Err(invalid_argument("filename must be a <=512 byte bare name"));
    }
    upload_scope("thread_id", thread_id.as_ref(), target.thread_id.as_ref())?;
    upload_scope(
        "mission_id",
        mission_id.as_ref(),
        target.mission_id.as_ref(),
    )?;
    Ok(v1::UploadArtifactRequest {
        target: Some(target),
        media_type,
        filename,
        data,
        thread_id,
        mission_id,
    })
}

pub fn docs_index_request(window: v1::Window, kind: Option<v1::DocKind>) -> v1::DocsIndexRequest {
    v1::DocsIndexRequest {
        window: Some(window),
        kind: kind.map(|value| value as i32),
    }
}

pub fn docs_for_files_request(
    target: v1::Target,
    paths: Vec<String>,
) -> Result<v1::DocsForFilesRequest, ClientError> {
    if paths.iter().any(|path| path.trim().is_empty()) {
        return Err(invalid_argument("paths must not contain a blank path"));
    }
    Ok(v1::DocsForFilesRequest {
        target: Some(target),
        paths,
    })
}

pub fn docs_search_request(
    window: v1::Window,
    query: impl Into<String>,
    kind: Option<v1::DocKind>,
) -> Result<v1::DocsSearchRequest, ClientError> {
    Ok(v1::DocsSearchRequest {
        window: Some(window),
        query: crate::command::require_nonempty("query", query)?,
        kind: kind.map(|value| value as i32),
    })
}

pub fn docs_read_request(
    target: v1::Target,
    doc_id: impl Into<String>,
    toc_only: bool,
    section: Option<String>,
) -> Result<v1::DocsReadRequest, ClientError> {
    let doc_id = crate::command::require_nonempty("doc_id", doc_id)?;
    if let Some(section) = section.as_deref() {
        if toc_only {
            return Err(invalid_argument("section cannot be combined with toc_only"));
        }
        if section.trim().is_empty() {
            return Err(invalid_argument("section must not be blank"));
        }
    }
    Ok(v1::DocsReadRequest {
        target: Some(target),
        doc_id,
        toc_only,
        section,
    })
}

pub fn docs_list_stale_request(window: v1::Window) -> v1::DocsListStaleRequest {
    v1::DocsListStaleRequest {
        window: Some(window),
    }
}

pub fn list_pr_checks_request(
    window: v1::Window,
    pr_id: impl Into<String>,
) -> Result<v1::ListPrChecksRequest, ClientError> {
    Ok(v1::ListPrChecksRequest {
        window: Some(window),
        pr_id: crate::command::require_nonempty("pr_id", pr_id)?,
    })
}

pub fn list_threads_request(
    window: v1::Window,
    pr_id: impl Into<String>,
) -> Result<v1::ListThreadsRequest, ClientError> {
    Ok(v1::ListThreadsRequest {
        window: Some(window),
        pr_id: crate::command::require_nonempty("pr_id", pr_id)?,
    })
}

pub fn list_changes_request(
    window: v1::Window,
    pr_id: impl Into<String>,
) -> Result<v1::ListChangesRequest, ClientError> {
    Ok(v1::ListChangesRequest {
        window: Some(window),
        pr_id: crate::command::require_nonempty("pr_id", pr_id)?,
    })
}

pub fn list_hunks_request(
    window: v1::Window,
    file_id: impl Into<String>,
) -> Result<v1::ListHunksRequest, ClientError> {
    Ok(v1::ListHunksRequest {
        window: Some(window),
        file_id: crate::command::require_nonempty("file_id", file_id)?,
    })
}

pub fn list_markers_request(window: v1::Window) -> v1::ListMarkersRequest {
    v1::ListMarkersRequest {
        window: Some(window),
    }
}

pub fn fetch_artifact_request(
    target: v1::Target,
    artifact_id: impl Into<String>,
    expected_sha256: impl Into<String>,
    offset: u64,
) -> Result<v1::FetchArtifactRequest, ClientError> {
    if offset > 0 {
        return Err(ClientError::InvalidArgument(
            "fetch_artifact requires offset == 0; resumed fetches require retained prefix verification"
                .into(),
        ));
    }
    let artifact_id = crate::command::require_nonempty("artifact_id", artifact_id)?;
    let expected_sha256 = expected_sha256.into();
    akort_proto::validate_sha256("expected_sha256", &expected_sha256)?;
    Ok(v1::FetchArtifactRequest {
        target: Some(target),
        artifact_id,
        expected_sha256,
        offset,
    })
}

pub fn list_transcript_bounded_request(
    window: v1::Window,
    bounds: v1::TranscriptReadBounds,
) -> Result<v1::ListTranscriptRequest, ClientError> {
    let target = window.target.as_ref();
    let thread_id = target
        .and_then(|t| t.thread_id.as_deref())
        .filter(|id| !id.trim().is_empty());
    let entity_id = target
        .and_then(|t| t.entity_id.as_deref())
        .filter(|id| !id.trim().is_empty());
    if thread_id.is_some() == entity_id.is_some() {
        return Err(ClientError::InvalidArgument(
            "exactly one non-empty window.target.thread_id or window.target.entity_id is required"
                .into(),
        ));
    }
    akort_proto::validate_transcript_read(&bounds)?;
    Ok(v1::ListTranscriptRequest {
        window: Some(window),
        bounds: Some(bounds),
    })
}

/// `client_request_id` is the one that launched the login; without a `code` the call only reports.
pub fn continue_account_login_request(
    target: v1::Target,
    client_request_id: impl Into<String>,
    mut code: Option<Zeroizing<String>>,
) -> Result<v1::ContinueAccountLoginRequest, ClientError> {
    let mut request = v1::ContinueAccountLoginRequest {
        target: Some(target),
        client_request_id: client_request_id.into(),
        code: code.as_mut().map(|code| std::mem::take(&mut **code)),
    };
    if let Err(refused) = akort_proto::validate_continue_account_login(&request) {
        request.code.zeroize();
        return Err(refused.into());
    }
    Ok(request)
}

pub fn mint_bridge_token_request(
    meta: Option<v1::CommandMeta>,
    profile_id: impl Into<String>,
    ttl_secs: Option<u32>,
) -> Result<v1::MintBridgeTokenRequest, ClientError> {
    if ttl_secs == Some(0) {
        return Err(ClientError::InvalidArgument(
            "ttl_secs must be at least 1".into(),
        ));
    }
    let profile_id = crate::command::require_nonempty("profile_id", profile_id)?;
    if profile_id.contains([':', '\0']) {
        return Err(invalid_argument("profile_id must not contain ':' or NUL"));
    }
    Ok(v1::MintBridgeTokenRequest {
        meta,
        profile_id,
        ttl_secs,
    })
}

pub fn invoke_browser_tool_request(
    target: v1::Target,
    call_id: impl Into<String>,
    tool: v1::BrowserTool,
    binding: v1::BrowserTabBinding,
    arguments_json: impl Into<String>,
) -> Result<v1::BrowserToolRequest, ClientError> {
    let call_id = crate::command::require_nonempty("call_id", call_id)?;
    akort_proto::validate_tab_binding(&binding)?;
    Ok(v1::BrowserToolRequest {
        target: Some(target),
        call_id,
        tool: Some(tool as i32),
        binding: Some(binding),
        arguments_json: arguments_json.into(),
    })
}

pub fn get_update_status_request(target: v1::Target) -> v1::GetUpdateStatusRequest {
    v1::GetUpdateStatusRequest {
        target: Some(target),
    }
}

pub fn get_model_approval_policy_request(
    target: v1::Target,
    role_key: impl Into<String>,
    model_key: impl Into<String>,
) -> Result<v1::GetModelApprovalPolicyRequest, ClientError> {
    Ok(v1::GetModelApprovalPolicyRequest {
        target: Some(target),
        role_key: crate::command::require_nonempty("role_key", role_key)?,
        model_key: crate::command::require_nonempty("model_key", model_key)?,
    })
}

pub fn list_review_guide_request(
    window: v1::Window,
    pr_id: impl Into<String>,
) -> Result<v1::ListReviewGuideRequest, ClientError> {
    Ok(v1::ListReviewGuideRequest {
        window: Some(window),
        pr_id: crate::command::require_nonempty("pr_id", pr_id)?,
    })
}

pub fn list_import_items_request(
    window: v1::Window,
    manifest_ref: v1::Ref,
) -> Result<v1::ListImportItemsRequest, ClientError> {
    Ok(v1::ListImportItemsRequest {
        window: Some(window),
        manifest_ref: Some(crate::command::require_ref_kind(
            "manifest_ref",
            manifest_ref,
            &["imports"],
        )?),
    })
}

pub fn list_account_sources_request(window: v1::Window) -> v1::ListAccountSourcesRequest {
    v1::ListAccountSourcesRequest {
        window: Some(window),
        ..Default::default()
    }
}

pub fn list_thread_read_grants_request(window: v1::Window) -> v1::ListThreadReadGrantsRequest {
    v1::ListThreadReadGrantsRequest {
        window: Some(window),
    }
}

pub fn list_tab_bindings_request(window: v1::Window) -> v1::ListTabBindingsRequest {
    v1::ListTabBindingsRequest {
        window: Some(window),
    }
}

pub fn list_scheduled_tasks_request(
    window: v1::Window,
    project_id: Option<String>,
    scheduled_task_id: Option<String>,
    enabled_only: Option<bool>,
) -> v1::ListScheduledTasksRequest {
    v1::ListScheduledTasksRequest {
        window: Some(window),
        project_id,
        scheduled_task_id,
        enabled_only,
    }
}

pub fn get_project_request(target: v1::Target) -> Result<v1::GetProjectRequest, ClientError> {
    let project_id = target
        .project_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| invalid_argument("target.project_id is required"))?;
    bounded_text("target.project_id", project_id, MAX_UPLOAD_SCOPE_ID_BYTES)?;
    Ok(v1::GetProjectRequest {
        target: Some(target),
    })
}

pub fn list_project_records_request(
    window: v1::Window,
    archive_filter: Option<v1::ProjectArchiveFilter>,
) -> v1::ListProjectRecordsRequest {
    v1::ListProjectRecordsRequest {
        window: Some(window),
        archive_filter: archive_filter.map(|value| value as i32),
    }
}

pub fn get_project_favicon_request(
    target: v1::Target,
) -> Result<v1::GetProjectFaviconRequest, ClientError> {
    let project_id = target
        .project_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| invalid_argument("target.project_id is required"))?;
    bounded_text("target.project_id", project_id, MAX_UPLOAD_SCOPE_ID_BYTES)?;
    Ok(v1::GetProjectFaviconRequest {
        target: Some(target),
    })
}
fn pascal_case(snake: &str) -> String {
    snake
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect()
}

macro_rules! define_grpc_path {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        /// The full gRPC path (`/akort.v1.<Service>/<Rpc>`) of a snake_case unary RPC, derived from the
        /// generated clients. Signed envelopes and read proofs carry exactly this string.
        pub fn grpc_path(rpc: &str) -> Option<String> {
            match rpc {
                $($( stringify!($method) => Some(format!(
                    "/{}.{}/{}",
                    akort_proto::PACKAGE,
                    stringify!($client).trim_end_matches("Client"),
                    pascal_case(stringify!($method)),
                )), )*)*
                _ => extended_grpc_path(rpc),
            }
        }
    };
}
for_each_unary_rpc!(define_grpc_path);

macro_rules! define_extended_grpc_path {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        /// The full gRPC path of an extended unary RPC by its trait method name.
        fn extended_grpc_path(rpc: &str) -> Option<String> {
            match rpc {
                $($( stringify!($method) => Some(format!(
                    "/{}.{}/{}",
                    akort_proto::PACKAGE,
                    stringify!($client).trim_end_matches("Client"),
                    pascal_case(stringify!($rpc)),
                )), )*)*
                _ => None,
            }
        }
    };
}
for_each_extended_unary_rpc!(define_extended_grpc_path);

macro_rules! define_extended_trait_methods {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, _request: v1::$req) -> Rpc<v1::$resp> {
                unsupported(stringify!($method))
            }
        )*)*
    };
}

macro_rules! define_client_trait {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        /// One method per generated unary RPC plus `sync_events`; `BackendMode` picks the implementation once.
        pub trait AkortClient: Send + Sync + 'static {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp>;
            )*)*

            for_each_extended_unary_rpc!(define_extended_trait_methods);

            /// Bidirectional SyncEvents; dropping the outbound sender closes only this stream, never an agent.
            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound>;

            /// Authenticated server-streaming fetch of out-of-band artifact bytes with strict byte caps.
            fn fetch_artifact(&self, _request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                unsupported("fetch_artifact")
            }

            /// Owner-side offer creation (`CreatePairingOffer`).
            fn create_pairing_offer(
                &self,
                _request: v1::CreatePairingOfferRequest,
            ) -> Rpc<v1::CreatePairingOfferResponse> {
                unsupported("create_pairing_offer")
            }

            /// Joiner-side SPAKE2 pairing (`PairStart` then `PairFinish`) from a QR payload or typed code, in one
            /// shot: it enrols without showing the origin's context. Interactive UIs must use the two-step
            /// `GrpcTransport::pair_start_at` / `pair_via_coordination_start` and confirm before `finish`.
            fn pair_with_offer(&self, _offer: PairingInput) -> Rpc<v1::PairingResult> {
                unsupported("pair_with_offer")
            }

            fn get_host_pins(&self, _request: v1::GetHostPinsRequest) -> Rpc<v1::GetHostPinsResponse> {
                unsupported("get_host_pins")
            }

            /// Relays a device-signed command through a gateway (`ForwardSignedCommand`).
            fn forward_signed_command(&self, _envelope: v1::ForwardedCommandEnvelope) -> Rpc<v1::Receipt> {
                unsupported("forward_signed_command")
            }

            fn issue_read_challenge(
                &self,
                _request: v1::IssueReadChallengeRequest,
            ) -> Rpc<v1::IssueReadChallengeResponse> {
                unsupported("issue_read_challenge")
            }

            /// Sets the operator's ordered route list for a remote environment; the dialer never reorders it.
            fn set_remote_route(&self, _route: RemoteRoute) -> Rpc<()> {
                unsupported("set_remote_route")
            }

            /// Tears the connection down for good: live calls and streams fail and nothing redials. Backends
            /// that hold no network connection keep the no-op.
            fn shutdown(&self) {}
        }
    };
}
for_each_unary_rpc!(define_client_trait);

/// Wraps a client and counts `shutdown` calls; lets hosts' tests prove a closed session reached the transport.
#[cfg(feature = "test-support")]
pub struct ShutdownProbe {
    inner: std::sync::Arc<dyn AkortClient>,
    shutdowns: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    notify: Option<std::sync::mpsc::Sender<()>>,
}

#[cfg(feature = "test-support")]
impl ShutdownProbe {
    pub fn new(
        inner: std::sync::Arc<dyn AkortClient>,
        shutdowns: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self {
            inner,
            shutdowns,
            notify: None,
        }
    }

    /// Also sends `()` on `notify` at every `shutdown`, for tests that wait on it instead of polling.
    pub fn notifying(mut self, notify: std::sync::mpsc::Sender<()>) -> Self {
        self.notify = Some(notify);
        self
    }
}

#[cfg(feature = "test-support")]
macro_rules! forward_extended_to_inner {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.inner.$method(request)
            }
        )*)*
    };
}

#[cfg(feature = "test-support")]
macro_rules! impl_shutdown_probe {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for ShutdownProbe {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*)*

            for_each_extended_unary_rpc!(forward_extended_to_inner);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.inner.fetch_artifact(request)
            }

            fn create_pairing_offer(
                &self,
                request: v1::CreatePairingOfferRequest,
            ) -> Rpc<v1::CreatePairingOfferResponse> {
                self.inner.create_pairing_offer(request)
            }

            fn pair_with_offer(&self, offer: PairingInput) -> Rpc<v1::PairingResult> {
                self.inner.pair_with_offer(offer)
            }

            fn get_host_pins(&self, request: v1::GetHostPinsRequest) -> Rpc<v1::GetHostPinsResponse> {
                self.inner.get_host_pins(request)
            }

            fn forward_signed_command(&self, envelope: v1::ForwardedCommandEnvelope) -> Rpc<v1::Receipt> {
                self.inner.forward_signed_command(envelope)
            }

            fn issue_read_challenge(
                &self,
                request: v1::IssueReadChallengeRequest,
            ) -> Rpc<v1::IssueReadChallengeResponse> {
                self.inner.issue_read_challenge(request)
            }

            fn set_remote_route(&self, route: RemoteRoute) -> Rpc<()> {
                self.inner.set_remote_route(route)
            }

            fn shutdown(&self) {
                self.shutdowns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(notify) = &self.notify {
                    let _ = notify.send(());
                }
                self.inner.shutdown();
            }
        }
    };
}
#[cfg(feature = "test-support")]
for_each_unary_rpc!(impl_shutdown_probe);

#[cfg(test)]
pub(crate) mod idle;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grpc_paths_name_the_generated_services() {
        for service in [
            akort_rpc::v1::mission_service_server::SERVICE_NAME,
            akort_rpc::v1::tree_service_server::SERVICE_NAME,
            akort_rpc::v1::plan_service_server::SERVICE_NAME,
            akort_rpc::v1::pr_service_server::SERVICE_NAME,
            akort_rpc::v1::routing_service_server::SERVICE_NAME,
            akort_rpc::v1::environment_service_server::SERVICE_NAME,
            akort_rpc::v1::search_service_server::SERVICE_NAME,
            akort_rpc::v1::browser_service_server::SERVICE_NAME,
            akort_rpc::v1::update_service_server::SERVICE_NAME,
            akort_rpc::v1::project_service_server::SERVICE_NAME,
        ] {
            let rpcs_in_service = {
                let mut n = 0;
                macro_rules! count {
                    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
                        $($( if grpc_path(stringify!($method)).unwrap().starts_with(&format!("/{service}/")) { n += 1; } )*)*
                    };
                }
                macro_rules! count_extended {
                    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
                        $($( if grpc_path(stringify!($method)).unwrap().starts_with(&format!("/{service}/")) { n += 1; } )*)*
                    };
                }
                for_each_unary_rpc!(count);
                for_each_extended_unary_rpc!(count_extended);
                n
            };
            assert!(rpcs_in_service > 0, "no RPC maps onto {service}");
        }
        assert_eq!(
            grpc_path("answer_request").as_deref(),
            Some("/akort.v1.MissionService/AnswerRequest")
        );
        assert_eq!(
            grpc_path("apply_update").as_deref(),
            Some("/akort.v1.UpdateService/ApplyUpdate")
        );
        assert_eq!(
            grpc_path("mint_bridge_token").as_deref(),
            Some("/akort.v1.BrowserService/MintBridgeToken")
        );
        assert_eq!(grpc_path("AnswerRequest"), None);
    }

    #[test]
    fn a_pasted_code_is_checked_and_is_never_a_ledger_command() {
        let request = |id: &str, code: Option<&str>| {
            let code = code.map(|code| Zeroizing::new(code.to_owned()));
            continue_account_login_request(v1::Target::default(), id, code)
        };
        let id = akort_proto::new_request_id();
        assert!(request(&id, None).is_ok());
        assert!(request(&id, Some("4/0Ab-code")).is_ok());
        assert!(request("", None).is_err());
        let refused = request(&id, Some("sekret\nline")).unwrap_err();
        assert!(!format!("{refused:?} {refused}").contains("sekret"));
        assert!(crate::Command::decode("continue_account_login", &[]).is_none());
    }

    #[test]
    fn extended_grpc_paths_name_their_services() {
        for (rpc, path) in [
            ("docs_index", "/akort.v1.DocsService/Index"),
            ("docs_for_files", "/akort.v1.DocsService/ForFiles"),
            ("docs_search", "/akort.v1.DocsService/Search"),
            ("docs_read", "/akort.v1.DocsService/Read"),
            ("docs_list_stale", "/akort.v1.DocsService/ListStale"),
            ("docs_upsert", "/akort.v1.DocsService/Upsert"),
            ("docs_mark_verified", "/akort.v1.DocsService/MarkVerified"),
            ("docs_rebuild_index", "/akort.v1.DocsService/RebuildIndex"),
            ("set_project_repo", "/akort.v1.DocsService/SetProjectRepo"),
            (
                "upload_artifact",
                "/akort.v1.ArtifactService/UploadArtifact",
            ),
            (
                "render_design_preview",
                "/akort.v1.ArtifactService/RenderDesignPreview",
            ),
            (
                "send_with_attachments",
                "/akort.v1.MissionService/SendWithAttachments",
            ),
            ("rename_mission", "/akort.v1.MissionService/RenameMission"),
            (
                "regenerate_mission_title",
                "/akort.v1.MissionService/RegenerateMissionTitle",
            ),
            ("clear_context", "/akort.v1.MissionService/ClearContext"),
            (
                "register_push_token",
                "/akort.v1.EnvironmentService/RegisterPushToken",
            ),
            (
                "launch_local_account_login",
                "/akort.v1.EnvironmentService/LaunchLocalAccountLogin",
            ),
            (
                "continue_account_login",
                "/akort.v1.EnvironmentService/ContinueAccountLogin",
            ),
            (
                "list_node_pipelining",
                "/akort.v1.PlanService/ListNodePipelining",
            ),
            (
                "reconcile_upstream",
                "/akort.v1.PlanService/ReconcileUpstream",
            ),
            ("get_project", "/akort.v1.ProjectService/GetProject"),
            (
                "list_project_records",
                "/akort.v1.ProjectService/ListProjects",
            ),
            ("upsert_project", "/akort.v1.ProjectService/UpsertProject"),
            ("update_project", "/akort.v1.ProjectService/UpdateProject"),
            (
                "get_project_favicon",
                "/akort.v1.ProjectService/GetProjectFavicon",
            ),
        ] {
            assert_eq!(grpc_path(rpc).as_deref(), Some(path), "{rpc}");
        }
        assert_eq!(
            grpc_path("search").as_deref(),
            Some("/akort.v1.SearchService/Search")
        );
        assert_eq!(grpc_path("DocsIndex"), None);
        assert!(grpc_path("docs_index").unwrap().starts_with(&format!(
            "/{}/",
            akort_rpc::v1::docs_service_server::SERVICE_NAME
        )));
        assert!(grpc_path("upload_artifact").unwrap().starts_with(&format!(
            "/{}/",
            akort_rpc::v1::artifact_service_server::SERVICE_NAME
        )));
    }

    #[test]
    fn extended_request_builders_validate_their_inputs() {
        let window = v1::Window::default();
        assert_eq!(
            docs_index_request(window.clone(), Some(v1::DocKind::Runbook)).kind,
            Some(v1::DocKind::Runbook as i32)
        );
        assert_eq!(docs_index_request(window.clone(), None).kind, None);
        assert!(docs_for_files_request(target(), vec!["src/a.rs".into()]).is_ok());
        assert!(
            docs_for_files_request(target(), vec![]).is_ok(),
            "an empty path list is the project's invariant-docs query"
        );
        assert!(docs_for_files_request(target(), vec![" ".into()]).is_err());
        assert!(docs_for_files_request(target(), vec!["a".into(), " ".into()]).is_err());
        assert!(docs_search_request(window.clone(), "needle", None).is_ok());
        assert!(docs_search_request(window.clone(), " ", None).is_err());
        assert!(docs_read_request(target(), "doc-1", false, Some("Intro".into())).is_ok());
        assert!(docs_read_request(target(), "doc-1", true, None).is_ok());
        assert!(docs_read_request(target(), "", false, None).is_err());
        assert!(docs_read_request(target(), "doc-1", false, Some(" ".into())).is_err());
        assert!(docs_read_request(target(), "doc-1", true, Some("Intro".into())).is_err());
        assert_eq!(
            docs_list_stale_request(window.clone()).window,
            Some(window.clone())
        );
        assert_eq!(
            list_markers_request(window.clone()).window,
            Some(window.clone())
        );
        assert!(list_pr_checks_request(window.clone(), "pr-1").is_ok());
        assert!(list_pr_checks_request(window.clone(), "").is_err());
        assert!(list_threads_request(window.clone(), "pr-1").is_ok());
        assert!(list_threads_request(window.clone(), " ").is_err());
        assert!(list_changes_request(window.clone(), "pr-1").is_ok());
        assert!(list_changes_request(window.clone(), "").is_err());
        assert!(list_hunks_request(window.clone(), "file-1").is_ok());
        assert!(list_hunks_request(window, "").is_err());

        assert!(mint_bridge_token_request(None, "a:b", None).is_err());
        assert!(mint_bridge_token_request(None, "a\0b", None).is_err());

        let project_target = v1::Target {
            project_id: Some("proj-1".into()),
            ..target()
        };
        assert!(get_project_request(project_target.clone()).is_ok());
        assert!(get_project_request(target()).is_err());
        assert!(get_project_favicon_request(project_target).is_ok());
        assert!(get_project_favicon_request(target()).is_err());
        assert_eq!(
            list_project_records_request(
                v1::Window::default(),
                Some(v1::ProjectArchiveFilter::ActiveOnly),
            )
            .archive_filter,
            Some(v1::ProjectArchiveFilter::ActiveOnly as i32)
        );
    }

    #[test]
    fn upload_artifact_request_mirrors_the_daemon_rules() {
        let upload = |media: &str, name: &str, data: Vec<u8>| {
            upload_artifact_request(target(), media, name, data, None, None)
        };
        let ok = upload("image/png", "shot.png", vec![1, 2, 3]).unwrap();
        assert_eq!(ok.data, vec![1, 2, 3]);
        assert_eq!(ok.filename, "shot.png");
        assert!(upload("image/png", "a.png", vec![0; MAX_UPLOAD_ARTIFACT_BYTES]).is_ok());
        assert!(upload("image/png", "a.png", vec![0; MAX_UPLOAD_ARTIFACT_BYTES + 1]).is_err());

        for bad in [
            "",
            "image",
            "/png",
            "image/",
            "image/png/x",
            "image /png",
            "image/p\tng",
        ] {
            assert!(upload(bad, "a.png", vec![]).is_err(), "media {bad:?}");
        }
        let long = format!("a/{}", "b".repeat(255));
        assert!(upload(&long, "a.png", vec![]).is_err());
        assert!(upload(&long[..256], "a.png", vec![]).is_ok());

        for bad in ["a/b", "a\\b", "..", "../x", "a..b", "a\nb"] {
            assert!(upload("text/plain", bad, vec![]).is_err(), "name {bad:?}");
        }
        assert_eq!(
            upload("text/plain", "", vec![1]).unwrap().filename,
            "",
            "an anonymous upload carries no filename"
        );
        assert!(upload("text/plain", &"n".repeat(512), vec![]).is_ok());
        assert!(upload("text/plain", &"n".repeat(513), vec![]).is_err());
    }

    #[test]
    fn upload_artifact_request_checks_scope_ids() {
        let scoped = v1::Target {
            thread_id: Some("thread-1".into()),
            mission_id: Some("mission-1".into()),
            ..target()
        };
        let upload = |thread: Option<&str>, mission: Option<&str>| {
            upload_artifact_request(
                scoped.clone(),
                "text/plain",
                "a.txt",
                vec![],
                thread.map(Into::into),
                mission.map(Into::into),
            )
        };
        assert!(upload(None, None).is_ok());
        assert!(upload(Some("thread-1"), Some("mission-1")).is_ok());
        assert!(upload(Some("thread-2"), None).is_err());
        assert!(upload(None, Some("mission-2")).is_err());
        assert!(upload(Some(""), Some("")).is_ok());
        assert!(upload(Some("t\u{7}"), None).is_err());
        let unscoped = |thread: String| {
            upload_artifact_request(target(), "text/plain", "a.txt", vec![], Some(thread), None)
        };
        assert!(unscoped("t".repeat(256)).is_ok());
        assert!(unscoped("t".repeat(257)).is_err());
    }

    fn digest() -> String {
        "a".repeat(64)
    }

    fn target() -> v1::Target {
        v1::Target {
            environment_id: "env-1".into(),
            ..Default::default()
        }
    }

    fn valid_binding() -> v1::BrowserTabBinding {
        v1::BrowserTabBinding {
            origin: "https://example.test".into(),
            attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
            external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
            ..Default::default()
        }
    }

    fn import_ref() -> v1::Ref {
        v1::Ref {
            kind: "imports".into(),
            id: "import-1".into(),
            ..Default::default()
        }
    }

    #[test]
    fn wave4_request_builders_validate_their_inputs() {
        let fetch = fetch_artifact_request(target(), "artifact-1", digest(), 0).unwrap();
        assert_eq!(fetch.artifact_id, "artifact-1");
        assert_eq!(fetch.expected_sha256, digest());
        assert_eq!(fetch.offset, 0);
        assert!(matches!(
            fetch_artifact_request(target(), "artifact-1", digest(), 7),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            fetch_artifact_request(target(), "", digest(), 0),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            fetch_artifact_request(target(), "artifact-1", "bad", 0),
            Err(ClientError::InvalidArgument(_))
        ));

        let window = v1::Window::default();
        let thread_window = v1::Window {
            target: Some(v1::Target {
                thread_id: Some("thread-1".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let entity_window = v1::Window {
            target: Some(v1::Target {
                entity_id: Some("agent-1".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let both_window = v1::Window {
            target: Some(v1::Target {
                thread_id: Some("thread-1".into()),
                entity_id: Some("agent-1".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let empty_thread_window = v1::Window {
            target: Some(v1::Target {
                thread_id: Some("  ".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let valid_bounds = || v1::TranscriptReadBounds {
            start: Some(v1::transcript_read_bounds::Start::Tail(2)),
            max_tokens: Some(100),
            max_items: Some(10),
        };
        let bounded = list_transcript_bounded_request(thread_window, valid_bounds()).unwrap();
        assert_eq!(bounded.bounds.unwrap().max_items, Some(10));
        assert!(list_transcript_bounded_request(entity_window, valid_bounds()).is_ok());
        assert!(list_transcript_bounded_request(window.clone(), valid_bounds()).is_err());
        assert!(list_transcript_bounded_request(both_window, valid_bounds()).is_err());
        assert!(list_transcript_bounded_request(empty_thread_window, valid_bounds()).is_err());
        assert!(
            list_transcript_bounded_request(
                v1::Window {
                    target: Some(v1::Target {
                        thread_id: Some("thread-1".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                v1::TranscriptReadBounds {
                    max_items: Some(akort_proto::MAX_TRANSCRIPT_READ_ITEMS + 1),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            list_transcript_bounded_request(
                v1::Window {
                    target: Some(v1::Target {
                        thread_id: Some("thread-1".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                v1::TranscriptReadBounds {
                    max_tokens: Some(0),
                    ..Default::default()
                }
            )
            .is_err()
        );

        let minted = mint_bridge_token_request(None, "profile-1", Some(60)).unwrap();
        assert_eq!(minted.profile_id, "profile-1");
        assert_eq!(minted.ttl_secs, Some(60));
        assert!(mint_bridge_token_request(None, " ", None).is_err());
        assert!(mint_bridge_token_request(None, "profile-1", Some(0)).is_err());

        let tool = invoke_browser_tool_request(
            target(),
            "call-1",
            v1::BrowserTool::ReadPage,
            valid_binding(),
            "{}",
        )
        .unwrap();
        assert_eq!(tool.call_id, "call-1");
        assert_eq!(tool.tool, Some(v1::BrowserTool::ReadPage as i32));
        assert!(tool.binding.is_some());
        assert!(
            invoke_browser_tool_request(
                target(),
                "",
                v1::BrowserTool::ReadPage,
                valid_binding(),
                "{}"
            )
            .is_err()
        );
        assert!(
            invoke_browser_tool_request(
                target(),
                "call-1",
                v1::BrowserTool::ReadPage,
                v1::BrowserTabBinding::default(),
                "{}"
            )
            .is_err()
        );

        assert_eq!(get_update_status_request(target()).target, Some(target()));
        assert!(get_model_approval_policy_request(target(), "role", "model").is_ok());
        assert!(get_model_approval_policy_request(target(), "", "model").is_err());
        assert!(get_model_approval_policy_request(target(), "role", " ").is_err());
        assert!(list_review_guide_request(window.clone(), "pr-1").is_ok());
        assert!(list_review_guide_request(window.clone(), "").is_err());
        assert!(list_import_items_request(window.clone(), import_ref()).is_ok());
        assert!(list_import_items_request(window.clone(), v1::Ref::default()).is_err());
        assert!(
            list_import_items_request(
                window.clone(),
                v1::Ref {
                    kind: "projects".into(),
                    id: "import-1".into(),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            list_import_items_request(
                window.clone(),
                v1::Ref {
                    kind: "imports".into(),
                    id: "  ".into(),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert_eq!(
            list_account_sources_request(window.clone()).window,
            Some(window.clone())
        );
        assert_eq!(
            list_thread_read_grants_request(window.clone()).window,
            Some(window.clone())
        );
        assert_eq!(
            list_tab_bindings_request(window.clone()).window,
            Some(window)
        );
    }
}
