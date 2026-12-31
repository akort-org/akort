use akort_daemon_authz::authz::{self, ActorKind, ReadScope, UnknownBridge};
use akort_daemon_mission::mission;
use akort_proto::v1;
use akort_rpc::v1::plan_service_server::PlanService;
use akort_rpc::v1::tree_service_server::TreeService;
use tonic::{Request, Response, Status};

use super::{
    AkortService, agent_in_project, all, by, edge_in_project, node_in_project, non_empty_owned,
    opt, sorted, visible_nodes, window_project_id, window_target, with_project_scope,
};
use crate::mesh::policy::Rpc;
use crate::paging;
use crate::plan_engine::{self, pipelining};
use crate::state::ref_id;

service! {
    TreeService;
    commands {
        spawn(SpawnRequest);
        stop_agent(StopAgentRequest);
        stop_subtree(StopSubtreeRequest);
        stop_all(StopAllRequest);
        resume_agent(ResumeAgentRequest);
        restart_agent(RestartAgentRequest);
        pause_tree(PauseTreeRequest);
        resume_tree(ResumeTreeRequest);
        set_watcher(SetWatcherRequest);
        kill_process(KillProcessRequest);
        open_wave(OpenWaveRequest);
        seal_wave(SealWaveRequest);
        notify_watcher_parent(NotifyWatcherParentRequest);
    }
    lists {
        list_subtree(ListSubtreeRequest) -> ListSubtreeResponse |s, r, actor| (ReadScope::Subtree { root_id: r.root_id.clone() }) [with_project_scope(format!("subtree:{}:{}:{}", r.root_id, r.min_depth, r.max_depth), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            sorted(mission::descendants(s, &r.root_id)
                .into_iter()
                .filter(|(_, depth)| *depth >= r.min_depth && (r.max_depth == 0 || *depth <= r.max_depth))
                .filter(|(id, _)| agent_in_project(s, id, &project_id) && authz::agent_can_see_agent(s, actor, id))
                .filter_map(|(id, depth)| {
                    let ordinal = s.internal.agents.get(&id).map(|meta| meta.ordinal).unwrap_or_default();
                    s.get::<v1::Agent>(&id).map(|agent| (format!("{depth:04}/{ordinal:012}/{id}"), agent))
                })
                .collect::<Vec<_>>())
        };
        list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse |s, r, actor| (ReadScope::Ancestors { agent_id: r.agent_id.clone() }) [format!("ancestors:{}", r.agent_id)] {
            let mut rows = Vec::new();
            let mut cursor = s.get::<v1::Agent>(&r.agent_id).and_then(|agent| agent.parent_id.clone());
            let mut depth = 0u32;
            while let Some(parent_id) = cursor {
                let Some(parent) = s.get::<v1::Agent>(&parent_id) else { break };
                depth += 1;
                if authz::agent_can_see_agent(s, actor, &parent_id) {
                    rows.push((format!("{depth:04}/{parent_id}"), parent));
                }
                cursor = parent.parent_id.clone();
                if depth > 10_000 { break; }
            }
            rows
        };
        list_watchers(ListWatchersRequest) -> ListWatchersResponse |s, _r, actor| (ReadScope::Watchers { watcher_id: None }) ["watchers".into()] {
            by::<v1::Watcher>(s, |watcher| authz::agent_can_see_watcher(s, actor, watcher))
        };
        list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse |s, r, actor| (ReadScope::Watchers { watcher_id: non_empty_owned(&r.watcher_id) }) [format!("watcher_runs:{}", r.watcher_id)] {
            by::<v1::WatcherRun>(s, |run| {
                (r.watcher_id.is_empty() || run.watcher_id == r.watcher_id)
                    && authz::agent_can_see_watcher_run(s, actor, run)
            })
        };
        list_processes(ListProcessesRequest) -> ListProcessesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["processes".into()] all::<v1::OwnedProcess>(s);
        list_logs(ListLogsRequest) -> ListLogsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("logs:{}", r.process_id)] {
            sorted(s.rows::<v1::LogChunk>().values()
                .filter(|chunk| r.process_id.is_empty() || chunk.process_id == r.process_id)
                .map(|chunk| (format!("{}/{:012}/{}", chunk.process_id, chunk.ordinal, ref_id(&chunk.r#ref)), chunk))
                .collect())
        };
        list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["recovery_batches".into()] all::<v1::RecoveryBatch>(s);
    }
    owned {
        list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse |s, r, env, actor| (ReadScope::Waves { parent_id: None, wave_id: non_empty_owned(&r.wave_id) }) [format!("wave_members:{}", r.wave_id)] {
            s.tables.agents.iter()
                .filter(|(_, agent)| agent.wave_id.as_deref() == Some(r.wave_id.as_str()) && authz::agent_can_see_wave_member(s, actor, &r.wave_id))
                .map(|(id, agent)| {
                    let finished = matches!(crate::state::agent_state(agent), Some(v1::AgentState::Done));
                    (id.clone(), v1::Member {
                        r#ref: Some(v1::Ref { kind: "members".into(), id: format!("{}/{id}", r.wave_id), revision: akort_daemon_mission::mission::revision(&agent.r#ref), environment_id: env.clone() }),
                        wave_id: r.wave_id.clone(),
                        agent_id: id.clone(),
                        state: agent.state,
                        finished,
                        result_ref: None,
                    })
                })
                .collect::<Vec<_>>()
        };
    }
    custom {
        async fn list_recovery_leads(&self, request: Request<v1::ListRecoveryLeadsRequest>) -> Result<Response<v1::ListRecoveryLeadsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let request = request.into_inner();
            let cut = self.daemon.cut();
            let prefix = format!("{}/", request.recovery_id);
            let cut_for_read = cut.clone();
            let (leads, page_info) = self.daemon.read_authorized(&actor, ReadScope::HostAdmin, move |s| {
                let rows: Vec<(String, &v1::RecoveryLeadEntry)> = s
                    .rows::<v1::RecoveryLeadEntry>()
                    .range(prefix.clone()..)
                    .take_while(|(key, _)| key.starts_with(&prefix))
                    .map(|(key, lead)| (key.clone(), lead))
                    .collect();
                paging::page_plain(&cut_for_read, request.page.as_ref(), &format!("recovery_leads:{}", request.recovery_id), rows)
            }).await??;
            Ok(Response::new(v1::ListRecoveryLeadsResponse { leads, page_info: Some(page_info) }))
        }

        async fn resume_all(&self, request: Request<v1::ResumeAllRequest>) -> Result<Response<v1::ResumeAllResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingCommand)?;
            Ok(Response::new(self.daemon.resume_all(&actor, request.into_inner()).await?))
        }

        async fn list_recovery_outcomes(&self, request: Request<v1::ListRecoveryOutcomesRequest>) -> Result<Response<v1::ResumeAllResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            Ok(Response::new(self.daemon.list_recovery_outcomes(&actor, request.into_inner()).await?))
        }
    }
}

service! {
    PlanService;
    commands {
        edit_node(EditNodeRequest);
        review_delta(ReviewDeltaRequest);
        run_ready(RunReadyRequest);
        grant_files(GrantFilesRequest);
        release_files(ReleaseFilesRequest);
        publish_contract(PublishContractRequest);
        plan_verify_lane(PlanVerifyLaneRequest);
        review_submit(ReviewSubmitRequest);
        triage_finding(TriageFindingRequest);
        update_finding(UpdateFindingRequest);
        mark_done(MarkDoneRequest);
        land_lane(LandLaneRequest);
        retry_landing(RetryLandingRequest);
        compact_plan(CompactPlanRequest);
        update_scope(UpdateScopeRequest);
        adopt_agent(AdoptAgentRequest);
        attach_design(AttachDesignRequest);
        approve_design(ApproveDesignRequest);
        revise_design(ReviseDesignRequest);
        waive_design_gate(WaiveDesignGateRequest);
        reconcile_upstream(ReconcileUpstreamRequest);
    }
    lists {
        list_nodes(ListNodesRequest) -> ListNodesResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: window_target(&r.window).node_id }) [with_project_scope(format!("nodes:{}", opt(&window_target(&r.window).mission_id)), &window_project_id(&r.window))] {
            visible_nodes(s, actor, &window_target(&r.window))
        };
        list_edges(ListEdgesRequest) -> ListEdgesResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: None }) [with_project_scope("edges".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::Edge>(s, |edge| edge_in_project(s, edge, &project_id) && authz::agent_can_see_edge(s, actor, edge))
        };
        list_findings(ListFindingsRequest) -> ListFindingsResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: window_target(&r.window).node_id }) [with_project_scope(format!("findings:{}", opt(&window_target(&r.window).node_id)), &window_project_id(&r.window))] {
            let target = window_target(&r.window);
            let lane = target.node_id.unwrap_or_default();
            let project_id = target.project_id.unwrap_or_default();
            by::<v1::Finding>(s, |finding| {
                (lane.is_empty() || finding.lane_id == lane || finding.source_lane_id == lane)
                    && node_in_project(s, &finding.lane_id, &project_id)
                    && authz::agent_can_see_node(s, actor, &finding.lane_id)
            })
        };
        list_milestones(ListMilestonesRequest) -> ListMilestonesResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: None }) [with_project_scope("milestones".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::MilestoneSummary>(s, |summary| node_in_project(s, &summary.boundary_node_id, &project_id) && authz::agent_can_see_node(s, actor, &summary.boundary_node_id))
        };
        list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: None }) [with_project_scope(format!("file_locks:{}", r.repo_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::FileLock>(s, |lock| {
                (r.repo_id.is_empty() || lock.repo_id == r.repo_id)
                    && node_in_project(s, &lock.holder_lane_id, &project_id)
                    && authz::agent_can_see_node(s, actor, &lock.holder_lane_id)
            })
        };
        list_contracts(ListContractsRequest) -> ListContractsResponse |s, r, actor| (ReadScope::Contracts { mission_id: window_target(&r.window).mission_id }) ["contracts".into()] {
            by::<v1::Contract>(s, |contract| authz::contract_in_mission(actor, contract))
        };
        list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: non_empty_owned(&r.lane_id) }) [with_project_scope(format!("landing:{}", r.lane_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::LandingStage>(s, |stage| {
                (r.lane_id.is_empty() || stage.lane_id == r.lane_id)
                    && node_in_project(s, &stage.lane_id, &project_id)
                    && authz::agent_can_see_node(s, actor, &stage.lane_id)
            })
        };
    }
    owned {}
    custom {
        async fn get_design_gate(&self, request: Request<v1::Target>) -> Result<Response<v1::DesignGate>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            self.serves_environment(Some(&target))?;
            self.daemon.read_design_gate(&actor, target).await.map(Response::new)
        }
        async fn list_design_gates(&self, request: Request<v1::ListDesignGatesRequest>) -> Result<Response<v1::ListDesignGatesResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            self.daemon.read_design_gates(&actor, request.into_inner()).await.map(Response::new)
        }
        async fn list_milestone_range(&self, request: Request<v1::ListMilestoneRangeRequest>) -> Result<Response<v1::ListMilestoneRangeResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let request = request.into_inner();
            let scope = ReadScope::Plan {
                mission_id: window_target(&request.window).mission_id,
                node_id: None,
            };
            let milestone_id = request.milestone_id.clone();
            let (from, to) = (request.from_ordinal, request.to_ordinal);
            let cut = self.daemon.cut();
            let archived = self
                .daemon
                .read_pinned(
                    &actor,
                    scope,
                    UnknownBridge::Unauthenticated,
                    move |state, viewer, _| {
                        let allowed = match viewer.actor.kind {
                            ActorKind::Bridge { .. } => false,
                            ActorKind::Owner | ActorKind::Device => true,
                            ActorKind::Agent { .. } => state
                                .get::<v1::MilestoneSummary>(&milestone_id)
                                .is_some_and(|ms| authz::agent_can_see_node(state, viewer, &ms.boundary_node_id)),
                        };
                        if allowed {
                            Ok(milestone_id)
                        } else {
                            Err(Status::permission_denied("milestone outside agent mission scope"))
                        }
                    },
                    move |milestone_id, sql| plan_engine::read_milestone_range(sql, &milestone_id, from, to).map_err(Status::from),
                )
                .await?;
            let rows: Vec<(String, &v1::ArchivedNode)> = archived
                .iter()
                .map(|node| (format!("{:012}", node.range_ordinal), node))
                .collect();
            let scope = format!("milestone_range:{}:{}:{}", request.milestone_id, from, to);
            let (rows, page) = paging::page(&cut, request.window.as_ref(), &scope, rows)?;
            Ok(Response::new(v1::ListMilestoneRangeResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }

        async fn get_lane_gate(&self, request: Request<v1::Target>) -> Result<Response<v1::LaneGate>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            if target.environment_id != self.daemon.environment_id() {
                return Err(Status::not_found("environment is not served by this host"));
            }
            let scope = ReadScope::Plan {
                mission_id: target.mission_id.clone(),
                node_id: target.node_id.clone(),
            };
            let env = self.daemon.environment_id().to_owned();
            self.daemon
                .read_pinned(
                    &actor,
                    scope,
                    UnknownBridge::Unauthenticated,
                    move |state, _, sql| plan_engine::lane_gate(state, sql, &env, &target).map_err(Status::from),
                    |gate, _| Ok(gate),
                )
                .await?
                .map(Response::new)
                .ok_or_else(|| Status::not_found("lane"))
        }

        async fn lane_inspect(&self, request: Request<v1::Target>) -> Result<Response<v1::LaneInspection>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            if target.environment_id != self.daemon.environment_id() {
                return Err(Status::not_found("environment is not served by this host"));
            }
            let scope = ReadScope::Plan { mission_id: target.mission_id.clone(), node_id: target.node_id.clone() };
            let env = self.daemon.environment_id().to_owned();
            self.daemon
                .read_pinned(
                    &actor,
                    scope,
                    UnknownBridge::Unauthenticated,
                    move |state, _, sql| plan_engine::scope::lane_inspect(state, sql, &env, &target).map_err(Status::from),
                    |inspection, _| Ok(inspection),
                )
                .await?
                .map(Response::new)
                .ok_or_else(|| Status::not_found("lane"))
        }

        async fn list_node_pipelining(&self, request: Request<v1::ListNodePipeliningRequest>) -> Result<Response<v1::ListNodePipeliningResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let window = request.into_inner().window;
            let target = window_target(&window);
            let scope = ReadScope::Plan { mission_id: target.mission_id.clone(), node_id: target.node_id.clone() };
            let cut = self.daemon.cut();
            let cut_for_read = cut.clone();
            let (rows, page) = self
                .daemon
                .read_state_and_sql_visible(&actor, scope, move |state, sql, viewer| {
                    let queued = pipelining::unfinished(sql)?;
                    let rows: Vec<(String, v1::NodePipelining)> = visible_nodes(state, viewer, &target)
                        .into_iter()
                        .filter_map(|(id, _)| {
                            let row = pipelining::view::node_view(state, &id)?.into_proto(&queued);
                            Some((id, row))
                        })
                        .collect();
                    let scope = with_project_scope(format!("node_pipelining:{}", opt(&target.mission_id)), opt(&target.project_id));
                    let rows = rows.iter().map(|(id, row)| (id.clone(), row)).collect();
                    Ok(paging::page(&cut_for_read, window.as_ref(), &scope, rows))
                })
                .await??;
            Ok(Response::new(v1::ListNodePipeliningResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }

        async fn get_scope(&self, request: Request<v1::Target>) -> Result<Response<v1::LeadScope>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            let scope = ReadScope::Scope { mission_id: target.mission_id.clone(), agent_id: target.entity_id.clone() };
            self.daemon
                .read_sql_authorized(&actor, scope, move |sql| plan_engine::scope::get_scope(sql, &target))
                .await
                .map(Response::new)
        }

        async fn check_scope_criteria(&self, request: Request<v1::Target>) -> Result<Response<v1::ScopeCriteriaReport>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            let scope = ReadScope::Scope { mission_id: target.mission_id.clone(), agent_id: target.entity_id.clone() };
            self.daemon
                .read_sql_authorized(&actor, scope, move |sql| plan_engine::scope::check_scope_criteria(sql, &target))
                .await
                .map(Response::new)
        }
    }
}
