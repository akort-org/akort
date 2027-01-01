use akort_daemon_authz::authz::{self, ReadScope, UnknownBridge};
use akort_proto::v1;
use akort_rpc::v1::mission_service_server::MissionService;
use akort_rpc::v1::project_service_server::ProjectService;
use tonic::{Request, Response, Status};

use super::{
    AkortService, agent_in_project, by, import_creator, opt, sorted, thread_in_project,
    transcript_page, window_project_id, window_target, with_project_scope,
};
use crate::mesh::policy::Rpc;
use crate::state::ref_id;
use crate::{paging, plan_engine};

service! {
    ProjectService;
    commands {
        upsert_project(UpsertProjectRequest);
        update_project(UpdateProjectRequest);
        open_folder(OpenFolderRequest);
    }
    lists {}
    owned {}
    custom {
        async fn get_project(&self, request: Request<v1::GetProjectRequest>) -> Result<Response<v1::GetProjectResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            let project_id = r
                .target
                .as_ref()
                .and_then(|t| t.project_id.as_deref())
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let cut = self.daemon.cut();
            let project = self
                .daemon
                .read_authorized(&actor, ReadScope::HostAdmin, move |s| {
                    let Some(project_id) = project_id else {
                        return Err(Status::invalid_argument("target.project_id is required"));
                    };
                    s.get::<v1::Project>(&project_id)
                        .cloned()
                        .ok_or_else(|| Status::not_found("project"))
                })
                .await??;
            Ok(Response::new(v1::GetProjectResponse {
                project: Some(project),
                at: Some(cut.cursor()),
            }))
        }

        async fn list_projects(&self, request: Request<v1::ListProjectRecordsRequest>) -> Result<Response<v1::ListProjectRecordsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            let cut = self.daemon.cut();
            let cut_for_read = cut.clone();
            let (rows, page) = self
                .daemon
                .read_authorized(&actor, ReadScope::HostAdmin, move |s| {
                    let filter: Option<v1::ProjectArchiveFilter> =
                        akort_proto::optional_enum("archive_filter", r.archive_filter)
                            .map_err(|err| Status::invalid_argument(err.to_string()))?;
                    let filter_label = match filter.unwrap_or(v1::ProjectArchiveFilter::All) {
                        v1::ProjectArchiveFilter::All => "all",
                        v1::ProjectArchiveFilter::ActiveOnly => "active",
                        v1::ProjectArchiveFilter::ArchivedOnly => "archived",
                    };
                    let project_id = window_target(&r.window).project_id.unwrap_or_default();
                    let scope = if project_id.is_empty() {
                        format!("project_records:{filter_label}")
                    } else {
                        format!("project_records:{filter_label}:{project_id}")
                    };
                    let projects: Vec<v1::Project> = s
                        .rows::<v1::Project>()
                        .values()
                        .filter(|p| project_id.is_empty() || ref_id(&p.r#ref) == project_id)
                        .cloned()
                        .collect();
                    let filtered = akort_daemon_workspace::projects::filter_projects_by_archive(projects, filter);
                    let mut keyed: Vec<(String, v1::Project)> = filtered
                        .into_iter()
                        .map(|project| (ref_id(&project.r#ref), project))
                        .collect();
                    keyed.sort_by(|a, b| a.0.cmp(&b.0));
                    let refs: Vec<(String, &v1::Project)> =
                        keyed.iter().map(|(key, row)| (key.clone(), row)).collect();
                    paging::page(&cut_for_read, r.window.as_ref(), &scope, refs)
                })
                .await??;
            Ok(Response::new(v1::ListProjectRecordsResponse {
                rows,
                page: Some(page),
                at: Some(cut.cursor()),
            }))
        }

        async fn get_project_favicon(&self, request: Request<v1::GetProjectFaviconRequest>) -> Result<Response<v1::GetProjectFaviconResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon
                .get_project_favicon(&actor, r)
                .await
                .map(Response::new)
        }
    }
}

service! {
    MissionService;
    commands {
        stage_batch(StageBatchRequest);
        preview_import(PreviewImportRequest);
        stage_import(StageImportRequest);
        commit_import(CommitImportRequest);
        cancel_import(CancelImportRequest);
        remove_import(RemoveImportRequest);
        create_mission(CreateMissionRequest);
        archive_mission(ArchiveMissionRequest);
        rename_mission(RenameMissionRequest);
        regenerate_mission_title(RegenerateMissionTitleRequest);
        clear_context(ClearContextRequest);
        send(SendRequest);
        edit_queue(EditQueueRequest);
        steer(SteerRequest);
        answer_request(AnswerRequestRequest);
        update_stage(UpdateStageRequest);
        update_todo(UpdateTodoRequest);
        ask_parent(AskParentRequest);
        escalate(EscalateRequest);
        set_permissions(SetPermissionsRequest);
        create_thread_read_grant(CreateThreadReadGrantRequest);
        revoke_thread_read_grant(RevokeThreadReadGrantRequest);
    }
    lists {
        list_missions(ListMissionsRequest) -> ListMissionsResponse |s, r, _actor| (ReadScope::HostAdmin) [with_project_scope("missions".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::Mission>(s, |mission| {
                project_id.is_empty() || mission.project_id == project_id
            })
        };
        list_waves(ListWavesRequest) -> ListWavesResponse |s, r, actor| (ReadScope::Waves { parent_id: window_target(&r.window).entity_id, wave_id: None }) [with_project_scope(format!("waves:{}", opt(&window_target(&r.window).entity_id)), &window_project_id(&r.window))] {
            let target = window_target(&r.window);
            let parent = target.entity_id.unwrap_or_default();
            let project_id = target.project_id.unwrap_or_default();
            by::<v1::Wave>(s, |wave| {
                (parent.is_empty() || wave.parent_id == parent)
                    && agent_in_project(s, &wave.parent_id, &project_id)
                    && authz::agent_can_see_agent(s, actor, &wave.parent_id)
            })
        };
        list_queue(ListQueueRequest) -> ListQueueResponse |s, r, actor| (ReadScope::Thread { thread_id: window_target(&r.window).thread_id }) [with_project_scope(format!("queue:{}", opt(&window_target(&r.window).thread_id)), &window_project_id(&r.window))] {
            let target = window_target(&r.window);
            let thread = target.thread_id.unwrap_or_default();
            let project_id = target.project_id.unwrap_or_default();
            sorted(s.rows::<v1::QueueItem>().values()
                .filter(|item| (thread.is_empty() || item.thread_id == thread) && thread_in_project(s, &item.thread_id, &project_id) && authz::agent_can_see_thread(s, actor, &item.thread_id))
                .map(|item| (format!("{}/{}/{}", item.thread_id, item.order_key, ref_id(&item.r#ref)), item))
                .collect())
        };
        list_stages(ListStagesRequest) -> ListStagesResponse |s, r, actor| (ReadScope::AgentScoped { target_agent_id: window_target(&r.window).entity_id }) ["stages".into()] {
            sorted(s.rows::<v1::Stage>().values()
                .filter(|stage| authz::agent_can_see_stage(s, actor, stage))
                .map(|stage| (format!("{:012}/{}", stage.ordinal, ref_id(&stage.r#ref)), stage))
                .collect())
        };
        list_checks(ListChecksRequest) -> ListChecksResponse |s, r, actor| (ReadScope::AgentScoped { target_agent_id: window_target(&r.window).entity_id }) [format!("checks:{}", r.stage_id)] {
            sorted(s.rows::<v1::StageCheck>().values()
                .filter(|check| {
                    (r.stage_id.is_empty() || check.stage_id == r.stage_id)
                        && authz::agent_can_see_stage_check(s, actor, check)
                })
                .map(|check| (format!("{}/{:012}/{}", check.stage_id, check.ordinal, ref_id(&check.r#ref)), check))
                .collect())
        };
        list_todos(ListTodosRequest) -> ListTodosResponse |s, r, actor| (ReadScope::AgentScoped { target_agent_id: window_target(&r.window).entity_id }) [with_project_scope(format!("todos:{}", opt(&window_target(&r.window).entity_id)), &window_project_id(&r.window))] {
            let target = window_target(&r.window);
            let agent = target.entity_id.unwrap_or_default();
            let project_id = target.project_id.unwrap_or_default();
            sorted(s.rows::<v1::Todo>().values()
                .filter(|todo| (agent.is_empty() || todo.agent_id == agent) && agent_in_project(s, &todo.agent_id, &project_id) && authz::agent_can_see_agent(s, actor, &todo.agent_id))
                .map(|todo| (format!("{}/{:012}/{}", todo.agent_id, todo.ordinal, ref_id(&todo.r#ref)), todo))
                .collect())
        };
        list_requests(ListRequestsRequest) -> ListRequestsResponse |s, r, _actor| (ReadScope::HostAdmin) [with_project_scope("requests".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            sorted(s.rows::<v1::OwnerRequest>().values()
                .filter(|request| agent_in_project(s, &request.source_id, &project_id))
                .map(|request| {
                    let created = request.created_at.as_ref().map(|t| t.seconds).unwrap_or_default();
                    let key = format!(
                        "{}{}{:020}/{}",
                        u8::from(request.resolution.is_some()),
                        u8::from(!request.blocking),
                        created,
                        ref_id(&request.r#ref)
                    );
                    (key, request)
                })
                .collect())
        };
        list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse |s, r, actor| (ReadScope::Artifacts { artifact_id: window_target(&r.window).entity_id, mission_id: window_target(&r.window).mission_id }) ["artifacts".into()] {
            by::<v1::Artifact>(s, |artifact| authz::agent_can_see_artifact(s, actor, artifact))
        };
        list_chunks(ListChunksRequest) -> ListChunksResponse |s, r, actor| (ReadScope::Artifacts { artifact_id: r.source.as_ref().map(|src| src.id.clone()), mission_id: window_target(&r.window).mission_id }) [format!("chunks:{}", r.source.as_ref().map(|src| src.id.as_str()).unwrap_or_default())] {
            let source_id = r.source.as_ref().map(|src| src.id.as_str()).unwrap_or_default();
            sorted(s.rows::<v1::Chunk>().values()
                .filter(|chunk| {
                    let id = ref_id(&chunk.r#ref);
                    let matches_source = source_id.is_empty()
                        || id == source_id
                        || id.starts_with(&format!("{source_id}/"));
                    matches_source && authz::chunk_readable(s, actor, chunk)
                })
                .map(|chunk| (format!("{:012}/{}", chunk.ordinal, ref_id(&chunk.r#ref)), chunk))
                .collect())
        };
    }
    owned {}
    custom {
        async fn list_markers(&self, request: Request<v1::ListMarkersRequest>) -> Result<Response<v1::ListMarkersResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let cut = self.daemon.cut();
            let (rows, page) = transcript_page::markers(&self.daemon, &actor, cut.clone(), request.into_inner().window).await?;
            Ok(Response::new(v1::ListMarkersResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }

        async fn list_transcript(&self, request: Request<v1::ListTranscriptRequest>) -> Result<Response<v1::ListTranscriptResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            if let Some(bounds) = r.bounds {
                let target = r.window.as_ref().and_then(|w| w.target.as_ref());
                self.serves_environment(target)?;
                let selector = |id: Option<&String>| id.filter(|id| !id.is_empty()).cloned();
                let target = match (selector(target.and_then(|t| t.thread_id.as_ref())), selector(target.and_then(|t| t.entity_id.as_ref()))) {
                    (Some(thread), None) => akort_daemon_authz::authz::cross_read::TranscriptTarget::Thread(thread),
                    (None, Some(agent)) => akort_daemon_authz::authz::cross_read::TranscriptTarget::Agent(agent),
                    _ => return Err(Status::invalid_argument("exactly one non-empty window.target.thread_id or window.target.entity_id is required")),
                };
                let page = crate::bound::transcripts::read_transcript_page_for_window(&self.daemon, &actor, target, bounds, r.window.as_ref()).await?;
                return Ok(Response::new(v1::ListTranscriptResponse { rows: page.rows, page: None, at: Some(page.at), next_after_ordinal: page.next_after_ordinal }));
            }
            let cut = self.daemon.cut();
            let (rows, page) = transcript_page::transcript(&self.daemon, &actor, cut.clone(), r.window).await?;
            Ok(Response::new(v1::ListTranscriptResponse { rows, page: Some(page), at: Some(cut.cursor()), next_after_ordinal: None }))
        }

        async fn list_imports(&self, request: Request<v1::ListImportsRequest>) -> Result<Response<v1::ListImportsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            let creator = import_creator(&actor);
            let (owned, cut) = self.daemon.read_sql_authorized(&actor, ReadScope::HostAdmin, move |sql| akort_daemon_import::import::list_manifests_with_cut(sql, creator.as_deref())).await?;
            let rows = owned.iter().map(|(key, row)| (key.clone(), row)).collect();
            let (rows, page) = paging::page(&cut, r.window.as_ref(), "imports", rows)?;
            Ok(Response::new(v1::ListImportsResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }

        async fn list_import_items(&self, request: Request<v1::ListImportItemsRequest>) -> Result<Response<v1::ListImportItemsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            let manifest = r.manifest_ref.as_ref().filter(|m| m.kind == "imports" && !m.id.is_empty()).map(|m| m.id.clone()).ok_or_else(|| Status::invalid_argument("manifest_ref is required"))?;
            let creator = import_creator(&actor);
            let scope = format!("import_items:{manifest}");
            let (owned, cut) = self.daemon.read_sql_authorized(&actor, ReadScope::HostAdmin, move |sql| akort_daemon_import::import::list_items_with_cut(sql, &manifest, creator.as_deref())).await?;
            let rows = owned.iter().map(|(key, row)| (key.clone(), row)).collect();
            let (rows, page) = paging::page(&cut, r.window.as_ref(), &scope, rows)?;
            Ok(Response::new(v1::ListImportItemsResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }

        async fn list_blockers(&self, request: Request<v1::ListBlockersRequest>) -> Result<Response<v1::ListBlockersResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            let cut = self.daemon.cut();
            let env = cut.env.clone();
            let mission_fenced = r.blockers.as_ref().filter(|b| b.kind == plan_engine::review_gates::MISSION_FENCED).map(|b| b.id.clone());
            let auth_scope = match &mission_fenced {
                Some(mission_id) => ReadScope::Plan { mission_id: Some(mission_id.clone()), node_id: None },
                None => ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: r.blockers.as_ref().map(|b| b.id.clone()) },
            };
            let reference = r.blockers.clone();
            let blockers = self
                .daemon
                .read_pinned(
                    &actor,
                    auth_scope,
                    UnknownBridge::Unauthenticated,
                    move |state, viewer, sql| match reference.filter(|reference| mission_fenced.is_some() || authz::agent_can_see_node(state, viewer, &reference.id)) {
                        Some(reference) => plan_engine::blockers_for(state, sql, &env, &reference).map_err(Status::from),
                        None => Ok(Vec::new()),
                    },
                    |blockers, _| Ok(blockers),
                )
                .await?;
            let mut owned: Vec<(String, v1::Blocker)> = blockers.into_iter().map(|blocker| (ref_id(&blocker.r#ref), blocker)).collect();
            owned.sort_by(|a, b| a.0.cmp(&b.0));
            let scope = format!("blockers:{:?}", r.blockers.as_ref().map(|b| (&b.kind, &b.id)));
            let rows = owned.iter().map(|(key, row)| (key.clone(), row)).collect();
            let (rows, page) = paging::page(&cut, r.window.as_ref(), &scope, rows)?;
            Ok(Response::new(v1::ListBlockersResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }
        async fn list_thread_read_grants(&self, request: Request<v1::ListThreadReadGrantsRequest>) -> Result<Response<v1::ListThreadReadGrantsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_thread_read_grants(&actor, r).await.map(Response::new)
        }
        async fn get_receipt(&self, request: Request<v1::ReceiptQuery>) -> Result<Response<v1::ReceiptLookup>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            Ok(Response::new(self.daemon.get_receipt(&actor, request.into_inner()).await?))
        }
    }
}
