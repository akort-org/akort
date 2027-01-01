use crate::ClientError;

/// Calls `$callback!` with every unary RPC of the `akort.v1` services, grouped by generated client.
#[doc(hidden)]
#[macro_export]
macro_rules! for_each_unary_rpc {
    ($callback:ident) => {
        $callback! {
            mission_service_client::MissionServiceClient {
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
                preview_import(PreviewImportRequest) -> Receipt;
                stage_import(StageImportRequest) -> Receipt;
                commit_import(CommitImportRequest) -> Receipt;
                cancel_import(CancelImportRequest) -> Receipt;
                remove_import(RemoveImportRequest) -> Receipt;
                create_mission(CreateMissionRequest) -> Receipt;
                archive_mission(ArchiveMissionRequest) -> Receipt;
                send(SendRequest) -> Receipt;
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
                rename_mission => rename_mission(RenameMissionRequest) -> Receipt;
                regenerate_mission_title => regenerate_mission_title(RegenerateMissionTitleRequest) -> Receipt;
                clear_context => clear_context(ClearContextRequest) -> Receipt;
            }
            environment_service_client::EnvironmentServiceClient {
                register_push_token => register_push_token(RegisterPushTokenRequest) -> Receipt;
                launch_local_account_login => launch_local_account_login(LaunchLocalAccountLoginRequest) -> Receipt;
                continue_account_login => continue_account_login(ContinueAccountLoginRequest) -> ContinueAccountLoginResponse;
                get_resource_usage => get_resource_usage(GetResourceUsageRequest) -> GetResourceUsageResponse;
            }
            plan_service_client::PlanServiceClient {
                list_node_pipelining => list_node_pipelining(ListNodePipeliningRequest) -> ListNodePipeliningResponse;
                list_design_gates => list_design_gates(ListDesignGatesRequest) -> ListDesignGatesResponse;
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
                open_folder => open_folder(OpenFolderRequest) -> Receipt;
                get_project_favicon => get_project_favicon(GetProjectFaviconRequest) -> GetProjectFaviconResponse;
            }
            activity_service_client::ActivityServiceClient {
                get_activity => get_activity(GetActivityRequest) -> ActivityJournal;
            }
            routing_service_client::RoutingServiceClient {
                store_account_secret => store_account_secret(StoreAccountSecretRequest) -> StoreAccountSecretResponse;
            }
        }
    };
}
#[doc(hidden)]
pub use for_each_extended_unary_rpc;

/// The daemon's unary upload cap (`MAX_FETCH_ARTIFACT_BYTES`).
pub const MAX_UPLOAD_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_UPLOAD_MEDIA_TYPE_BYTES: usize = 256;
pub(super) const MAX_UPLOAD_FILENAME_BYTES: usize = 512;
pub(super) const MAX_UPLOAD_SCOPE_ID_BYTES: usize = 256;

pub(super) fn invalid_argument(message: impl Into<String>) -> ClientError {
    ClientError::InvalidArgument(message.into())
}

pub(super) fn bounded_text(field: &str, value: &str, max: usize) -> Result<(), ClientError> {
    if value.len() > max || value.chars().any(char::is_control) {
        return Err(invalid_argument(format!(
            "{field} must be at most {max} bytes without control characters"
        )));
    }
    Ok(())
}
