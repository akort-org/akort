use akort_daemon_authz::authz::{self, ActorKind, ReadScope};
use akort_proto::v1;
use akort_rpc::v1::artifact_service_server::ArtifactService;
use akort_rpc::v1::browser_service_server::BrowserService;
use akort_rpc::v1::environment_service_server::EnvironmentService;
use akort_rpc::v1::pr_service_server::PrService;
use akort_rpc::v1::routing_service_server::RoutingService;
use akort_rpc::v1::schedule_service_server::ScheduleService;
use akort_rpc::v1::update_service_server::UpdateService;
use tonic::{Request, Response, Status};

use super::{
    AkortService, agent_in_project, all, by, non_empty_owned, opt, pr_id_in_project, pr_in_project,
    sorted, window_project_id, with_project_scope,
};
use crate::mesh::conn_ctx;
use crate::mesh::policy::{self, Rpc};
use crate::{mesh_rpc, paging};

service! {
    PrService;
    commands {
        link_pr(LinkPrRequest);
        unlink_pr(UnlinkPrRequest);
        watch_pr(WatchPrRequest);
        generate_guide(GenerateGuideRequest);
        reply(ReplyRequest);
        resolve_thread(ResolveThreadRequest);
        approve_pr(ApprovePrRequest);
        withdraw_merge(WithdrawMergeRequest);
    }
    lists {
        list_prs(ListPrsRequest) -> ListPrsResponse |s, r, actor| (ReadScope::PullRequests { pr_id: None }) [with_project_scope("prs".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::PullRequest>(s, |pr| pr_in_project(s, pr, &project_id) && authz::agent_can_see_pr(s, actor, pr))
        };
        list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse |s, r, actor| (ReadScope::PullRequests { pr_id: non_empty_owned(&r.pr_id) }) [with_project_scope(format!("pr_checks:{}", r.pr_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::PrCheck>(s, |check| {
                (r.pr_id.is_empty() || check.pr_id == r.pr_id)
                    && pr_id_in_project(s, &check.pr_id, &project_id)
                    && authz::agent_can_see_pr_id(s, actor, &check.pr_id)
            })
        };
        list_threads(ListThreadsRequest) -> ListThreadsResponse |s, r, actor| (ReadScope::PullRequests { pr_id: non_empty_owned(&r.pr_id) }) [with_project_scope(format!("threads:{}", r.pr_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::ReviewThread>(s, |thread| {
                (r.pr_id.is_empty() || thread.pr_id == r.pr_id)
                    && pr_id_in_project(s, &thread.pr_id, &project_id)
                    && authz::agent_can_see_pr_id(s, actor, &thread.pr_id)
            })
        };
        list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse |s, r, actor| (ReadScope::PullRequests { pr_id: non_empty_owned(&r.pr_id) }) [with_project_scope(format!("guide:{}", r.pr_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::GuideEntry>(s, |entry| {
                (r.pr_id.is_empty() || entry.pr_id == r.pr_id)
                    && pr_id_in_project(s, &entry.pr_id, &project_id)
                    && authz::agent_can_see_pr_id(s, actor, &entry.pr_id)
            })
        };
    }
    owned {}
    custom {
        async fn list_changes(&self, request: Request<v1::ListChangesRequest>) -> Result<Response<v1::ListChangesResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_pr_changes(&actor, r).await.map(Response::new)
        }
        async fn list_hunks(&self, request: Request<v1::ListHunksRequest>) -> Result<Response<v1::ListHunksResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_pr_hunks(&actor, r).await.map(Response::new)
        }
    }
}

service! {
    RoutingService;
    commands {
        register_harness(RegisterHarnessRequest);
        discover_models(DiscoverModelsRequest);
        set_fallback_policy(SetFallbackPolicyRequest);
        failback(FailbackRequest);
        update_role(UpdateRoleRequest);
        set_mcp_server(SetMcpServerRequest);
        set_account_status(SetAccountStatusRequest);
        set_agent_route(SetAgentRouteRequest);
        set_model_approval_policy(SetModelApprovalPolicyRequest);
        approve_model(ApproveModelRequest);
        deny_model(DenyModelRequest);
        add_account_source(AddAccountSourceRequest);
        update_account_source(UpdateAccountSourceRequest);
        remove_account_source(RemoveAccountSourceRequest);
        reorder_account_sources(ReorderAccountSourcesRequest);
    }
    lists {
        list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["harnesses".into()] {
            sorted(s.rows::<v1::Harness>().iter()
                .map(|(key, harness)| {
                    let rank = harness.connection.unwrap_or(i32::MAX);
                    (format!("{rank:010}/{}/{key}", harness.label.to_lowercase()), harness)
                })
                .collect())
        };
        list_models(ListModelsRequest) -> ListModelsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("models:{}", opt(&r.harness_key))] {
            by::<v1::Model>(s, |model| r.harness_key.as_ref().is_none_or(|key| &model.harness_key == key))
        };
        list_pools(ListPoolsRequest) -> ListPoolsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("pools:{}", opt(&r.harness_key))] {
            by::<v1::Pool>(s, |pool| r.harness_key.as_ref().is_none_or(|key| &pool.harness_key == key))
        };
        list_accounts(ListAccountsRequest) -> ListAccountsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("accounts:{}:{}", opt(&r.harness_key), opt(&r.pool_key))] {
            s.rows::<v1::Account>().iter()
                .filter(|(_, account)| r.harness_key.as_ref().is_none_or(|key| &account.harness_key == key))
                .filter(|(key, _)| r.pool_key.as_ref().is_none_or(|pool| s.internal.accounts.get(*key).is_some_and(|meta| &meta.pool_key == pool)))
                .map(|(key, account)| (key.clone(), account))
                .collect::<Vec<_>>()
        };
        list_pins(ListPinsRequest) -> ListPinsResponse |s, r, _actor| (ReadScope::HostAdmin) [with_project_scope(format!("pins:{}:{}", opt(&r.account_key), opt(&r.agent_id)), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::Pin>(s, |pin| {
                r.agent_id.as_ref().is_none_or(|agent| &pin.agent_id == agent)
                    && r.account_key.as_ref().is_none_or(|account| &pin.account_key == account)
                    && agent_in_project(s, &pin.agent_id, &project_id)
            })
        };
        list_quotas(ListQuotasRequest) -> ListQuotasResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("quotas:{}", r.account_key)] {
            by::<v1::QuotaWindow>(s, |quota| r.account_key.is_empty() || quota.account_key == r.account_key)
        };
        list_usage(ListUsageRequest) -> ListUsageResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("usage:{}", opt(&r.account_key))] {
            by::<v1::UsageSample>(s, |sample| r.account_key.as_ref().is_none_or(|key| &sample.account_key == key))
        };
        list_policies(ListPoliciesRequest) -> ListPoliciesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["policies".into()] all::<v1::FallbackPolicy>(s);
        list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("fallback_entries:{}", r.chain_id)] {
            let prefix = format!("{}/", r.chain_id);
            s.rows::<v1::FallbackEntry>()
                .range(prefix.clone()..)
                .take_while(|(key, _)| key.starts_with(&prefix))
                .map(|(key, entry)| (key.clone(), entry))
                .collect::<Vec<_>>()
        };
        list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse |s, r, _actor| (ReadScope::HostAdmin) [with_project_scope(format!("route_history:{}", opt(&r.agent_id)), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::RouteEvent>(s, |event| {
                r.agent_id.as_ref().is_none_or(|agent| &event.agent_id == agent)
                    && agent_in_project(s, &event.agent_id, &project_id)
            })
        };
        list_roles(ListRolesRequest) -> ListRolesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["roles".into()] all::<v1::Role>(s);
        list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse |s, _r, _actor| (ReadScope::HostAdmin) ["mcp_servers".into()] all::<v1::McpServer>(s);
    }
    owned {
        list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse |s, r, _env, _actor| (ReadScope::HostAdmin) [format!("capabilities:{}:{}", r.harness_key, opt(&r.model_key))] {
            akort_daemon_mission::harness::effective_capabilities(s, &r.harness_key, opt(&r.model_key))
                .into_iter()
                .map(|capability| (capability.key.clone(), capability))
                .collect::<Vec<_>>()
        };
    }
    custom {
        async fn get_model_approval_policy(&self, request: Request<v1::GetModelApprovalPolicyRequest>) -> Result<Response<v1::ModelApprovalPolicy>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon.read_model_approval_policy(&actor, r).await.map(Response::new)
        }
        async fn list_account_sources(&self, request: Request<v1::ListAccountSourcesRequest>) -> Result<Response<v1::ListAccountSourcesResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_account_sources(&actor, r).await.map(Response::new)
        }
        async fn get_mission_roi_summary(&self, request: Request<v1::Target>) -> Result<Response<v1::MissionRoiSummary>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            self.daemon
                .read_sql_authorized(&actor, ReadScope::HostAdmin, move |sql| crate::telemetry::roi_summary(sql, &target))
                .await
                .map(Response::new)
        }
        async fn store_account_secret(&self, request: Request<v1::StoreAccountSecretRequest>) -> Result<Response<v1::StoreAccountSecretResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::StoreAccountSecret)?;
            self.daemon.refuse_while_updating()?;
            crate::bound::accounts::secrets::store(&self.daemon, request.into_inner())
                .await
                .map(Response::new)
        }
    }
}

service! {
    BrowserService;
    commands {
        bind_tab(BindTabRequest);
        unbind_tab(UnbindTabRequest);
        revoke_bridge_token(RevokeBridgeTokenRequest);
    }
    lists {}
    owned {}
    custom {
        async fn mint_bridge_token(&self, request: Request<v1::MintBridgeTokenRequest>) -> Result<Response<v1::MintBridgeTokenResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingCommand)?;
            let ctx = conn_ctx(&request);
            self.daemon.mint_bridge_token_from(&actor, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn list_tab_bindings(&self, request: Request<v1::ListTabBindingsRequest>) -> Result<Response<v1::ListTabBindingsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::BrowserRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_tab_bindings(&actor, r).await.map(Response::new)
        }
        async fn invoke_browser_tool(&self, request: Request<v1::BrowserToolRequest>) -> Result<Response<v1::BrowserToolResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::BrowserCommand)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon.invoke_browser_tool(&actor, r).await.map(Response::new)
        }
    }
}

service! {
    UpdateService;
    commands {
        check_for_update(CheckForUpdateRequest);
        stage_update(StageUpdateRequest);
        apply_update(ApplyUpdateRequest);
        cancel_update(CancelUpdateRequest);
        set_update_policy(SetUpdatePolicyRequest);
    }
    lists {}
    owned {}
    custom {
        async fn get_update_status(&self, request: Request<v1::GetUpdateStatusRequest>) -> Result<Response<v1::UpdateStatus>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            self.daemon.read_update_status(&actor, request.into_inner()).await.map(Response::new)
        }
    }
}

fn scheduled_task_page_key(task: &v1::ScheduledTask) -> String {
    let order_i64 = |v: i64| (v as u64) ^ (1u64 << 63);
    format!(
        "{:020}/{:020}/{}",
        order_i64(task.next_run_at_ms.unwrap_or(i64::MAX)),
        order_i64(task.created_at_ms),
        task.id
    )
}

service! {
    ScheduleService;
    commands {
        upsert_scheduled_task(UpsertScheduledTaskRequest);
        delete_scheduled_task(DeleteScheduledTaskRequest);
        run_scheduled_task_now(RunScheduledTaskNowRequest);
    }
    lists {}
    owned {}
    custom {
        async fn list_scheduled_tasks(
            &self,
            request: Request<v1::ListScheduledTasksRequest>,
        ) -> Result<Response<v1::ListScheduledTasksResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            let cut = self.daemon.cut();
            let auth_scope = ReadScope::ScheduledTasks {
                project_id: r.project_id.clone(),
                scheduled_task_id: r.scheduled_task_id.clone(),
            };
            let cut_for_read = cut.clone();
            let (rows, page) = self
                .daemon
                .read_visible(&actor, auth_scope, move |state, viewer| {
                    let mut effective_req = r.clone();
                    if let ActorKind::Agent { mission_id, .. } = &viewer.actor.kind {
                        let own_project = authz::mission_project(state, mission_id)
                            .ok_or_else(|| Status::permission_denied("agent mission project not found"))?;
                        effective_req.project_id = Some(own_project.to_owned());
                    }
                    let prefix_filter = effective_req
                        .window
                        .as_ref()
                        .map(|w| w.filter.as_str())
                        .filter(|f| !f.is_empty())
                        .map(str::to_owned);
                    let scope = format!(
                        "scheduled_tasks:{}:{}:{}:{}",
                        effective_req.project_id.as_deref().unwrap_or_default().trim(),
                        effective_req.scheduled_task_id.as_deref().unwrap_or_default().trim(),
                        effective_req.enabled_only.unwrap_or(false),
                        prefix_filter.as_deref().unwrap_or_default(),
                    );
                    let mut tasks = crate::scheduled_tasks::list_tasks(state, &effective_req);
                    if let Some(prefix) = prefix_filter.as_deref() {
                        tasks.retain(|task| task.id.starts_with(prefix));
                    }
                    let mut page_window = effective_req.window.clone();
                    if let Some(w) = page_window.as_mut() {
                        w.filter.clear();
                    }
                    let keyed: Vec<(String, &v1::ScheduledTask)> = tasks
                        .iter()
                        .map(|task| (scheduled_task_page_key(task), task))
                        .collect();
                    paging::page(&cut_for_read, page_window.as_ref(), &scope, keyed)
                })
                .await??;
            Ok(Response::new(v1::ListScheduledTasksResponse {
                rows,
                page: Some(page),
                at: Some(cut.cursor()),
            }))
        }
    }
}

type ArtifactChunkStream = std::pin::Pin<
    Box<dyn tokio_stream::Stream<Item = Result<v1::ArtifactChunk, Status>> + Send + 'static>,
>;

service! {
    ArtifactService;
    commands {}
    lists {}
    owned {}
    custom {
        type FetchArtifactStream = ArtifactChunkStream;
        async fn fetch_artifact(&self, request: Request<v1::FetchArtifactRequest>) -> Result<Response<Self::FetchArtifactStream>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let stream = self.daemon.read_artifact(&actor, &request.into_inner()).await?;
            Ok(Response::new(stream))
        }
        async fn upload_artifact(&self, request: Request<v1::UploadArtifactRequest>) -> Result<Response<v1::UploadArtifactResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingCommand)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon.upload_artifact(&actor, r).await.map(Response::new)
        }
        async fn render_design_preview(&self, request: Request<v1::RenderDesignPreviewRequest>) -> Result<Response<v1::RenderDesignPreviewResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon.render_design_preview(&actor, r).await.map(Response::new)
        }
    }
}

service! {
    EnvironmentService;
    commands {
        revoke_device(RevokeDeviceRequest);
        register_push_token(RegisterPushTokenRequest);
        launch_local_account_login(LaunchLocalAccountLoginRequest);
        link_environment(LinkEnvironmentRequest);
        unlink_environment(UnlinkEnvironmentRequest);
        dispatch_branch(DispatchBranchRequest);
        handoff_mission(HandoffMissionRequest);
        prepare_transfer(PrepareTransferRequest);
        acquire_lease(AcquireLeaseRequest);
        release_lease(ReleaseLeaseRequest);
        cancel_wait(CancelWaitRequest);
        force_release(ForceReleaseRequest);
        declare_resource(DeclareResourceRequest);
    }
    lists {
        list_routes(ListRoutesRequest) -> ListRoutesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["routes".into()] all::<v1::ConnectionRoute>(s);
        list_devices(ListDevicesRequest) -> ListDevicesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["devices".into()] all::<v1::Device>(s);
        list_leases(ListLeasesRequest) -> ListLeasesResponse |s, r, actor| (ReadScope::Leases { resource_key: r.resource_key.clone() }) [format!("leases:{}", opt(&r.resource_key))] {
            by::<v1::Lease>(s, |lease| {
                r.resource_key.as_ref().is_none_or(|key| &lease.resource_key == key)
                    && authz::agent_can_see_lease_holder(s, actor, &lease.holder_id)
            })
        };
        list_waiters(ListWaitersRequest) -> ListWaitersResponse |s, r, actor| (ReadScope::Leases { resource_key: r.resource_key.clone() }) [format!("waiters:{}", opt(&r.resource_key))] {
            sorted(s.rows::<v1::Waiter>().values()
                .filter(|waiter| {
                    r.resource_key.as_ref().is_none_or(|key| &waiter.resource_key == key)
                        && authz::agent_can_see_lease_holder(s, actor, &waiter.holder_id)
                })
                .map(|waiter| (format!("{}/{:012}", waiter.resource_key, waiter.position), waiter))
                .collect())
        };
        list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("host_receipts:{}", opt(&r.origin_environment_id))] {
            by::<v1::HostReceipt>(s, |receipt| r.origin_environment_id.as_ref().is_none_or(|origin| &receipt.origin_environment_id == origin))
        };
        list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse |s, _r, _actor| (ReadScope::HostAdmin) ["handoffs".into()] all::<v1::Handoff>(s);
    }
    owned {}
    custom {
        async fn list_environments(&self, request: Request<v1::ListEnvironmentsRequest>) -> Result<Response<v1::ListEnvironmentsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            self.daemon.list_environments(&actor, request.into_inner()).await.map(Response::new)
        }
        async fn create_pairing_offer(&self, request: Request<v1::CreatePairingOfferRequest>) -> Result<Response<v1::CreatePairingOfferResponse>, Status> {
            self.daemon.refuse_while_updating()?;
            let (actor, _) = self.authorize(&request, Rpc::CreatePairingOffer).await?;
            let ctx = conn_ctx(&request);
            mesh_rpc::service::create_pairing_offer(&self.daemon, &actor, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn pair_start(&self, request: Request<v1::PairStartRequest>) -> Result<Response<v1::PairStartResponse>, Status> {
            self.daemon.refuse_while_updating()?;
            let ctx = conn_ctx(&request);
            policy::pre_auth(Rpc::PairStart, &ctx).into_result()?;
            mesh_rpc::service::pair_start(&self.daemon, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn pair_finish(&self, request: Request<v1::PairFinishRequest>) -> Result<Response<v1::PairFinishResponse>, Status> {
            self.daemon.refuse_while_updating()?;
            let ctx = conn_ctx(&request);
            policy::pre_auth(Rpc::PairFinish, &ctx).into_result()?;
            mesh_rpc::service::pair_finish(&self.daemon, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn get_host_pins(&self, request: Request<v1::GetHostPinsRequest>) -> Result<Response<v1::GetHostPinsResponse>, Status> {
            let ctx = conn_ctx(&request);
            policy::pre_auth(Rpc::GetHostPins, &ctx).into_result()?;
            mesh_rpc::service::get_host_pins(&self.daemon, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn issue_read_challenge(&self, request: Request<v1::IssueReadChallengeRequest>) -> Result<Response<v1::IssueReadChallengeResponse>, Status> {
            let (actor, verdict) = self.authorize(&request, Rpc::IssueReadChallenge).await?;
            let ctx = conn_ctx(&request);
            mesh_rpc::service::issue_read_challenge(&self.daemon, &actor, &ctx, verdict, request.into_inner()).await.map(Response::new)
        }
        async fn continue_account_login(&self, request: Request<v1::ContinueAccountLoginRequest>) -> Result<Response<v1::ContinueAccountLoginResponse>, Status> {
            self.finish_account_login(request).await
        }
        async fn get_resource_usage(&self, request: Request<v1::GetResourceUsageRequest>) -> Result<Response<v1::GetResourceUsageResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            self.daemon.get_resource_usage(&actor, request.into_inner()).await.map(Response::new)
        }
        async fn deliver_peer_message(&self, request: Request<v1::DeliverPeerMessageRequest>) -> Result<Response<v1::Receipt>, Status> {
            self.daemon.refuse_while_updating()?;
            let (actor, _) = self.authorize(&request, Rpc::DeliverPeerMessage).await?;
            let ctx = conn_ctx(&request);
            mesh_rpc::service::deliver_peer_message(&self.daemon, &actor, &ctx, request.into_inner()).await.map(Response::new)
        }
    }
}
