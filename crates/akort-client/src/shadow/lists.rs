use super::Shared;
use super::world::{Row, World, ref_id};
use crate::{ClientError, v1};

type R<T> = Result<T, ClientError>;

trait HasRef {
    fn rid(&self) -> &str;
}

macro_rules! has_ref {
    ($($ty:ident),* $(,)?) => {
        $( impl HasRef for v1::$ty { fn rid(&self) -> &str { ref_id(&self.r#ref) } } )*
    };
}
has_ref!(
    Project,
    ImportManifest,
    ImportItem,
    Mission,
    Wave,
    TranscriptItem,
    Marker,
    QueueItem,
    Stage,
    StageCheck,
    Todo,
    OwnerRequest,
    Blocker,
    Artifact,
    Chunk,
    Agent,
    Milestone,
    Member,
    Watcher,
    WatcherRun,
    OwnedProcess,
    LogChunk,
    Edge,
    StructuralChange,
    Finding,
    MilestoneSummary,
    ArchivedNode,
    FileLock,
    Contract,
    LandingStage,
    PullRequest,
    PrCheck,
    GuideEntry,
    ReviewThread,
    ChangedFile,
    Hunk,
    Harness,
    Model,
    Pool,
    Account,
    Pin,
    QuotaWindow,
    UsageSample,
    FallbackPolicy,
    FallbackEntry,
    RouteEvent,
    Role,
    McpServer,
    Environment,
    ConnectionRoute,
    Device,
    Lease,
    Waiter,
    HostReceipt,
    Handoff,
);

fn by_ref<'a, T: HasRef + Clone + 'a>(items: impl IntoIterator<Item = &'a T>) -> Vec<Row<T>> {
    items
        .into_iter()
        .map(|item| Row::new(item.rid(), item.rid(), item.clone()))
        .collect()
}

pub(super) fn target(window: &Option<v1::Window>) -> v1::Target {
    window
        .as_ref()
        .and_then(|w| w.target.clone())
        .unwrap_or_default()
}

pub(super) fn window_project_id(window: &Option<v1::Window>) -> &str {
    window
        .as_ref()
        .and_then(|w| w.target.as_ref())
        .and_then(|t| t.project_id.as_deref())
        .unwrap_or_default()
}

pub(super) fn with_project_scope(base: String, project_id: &str) -> String {
    if project_id.is_empty() {
        base
    } else {
        format!("{base}:project={project_id}")
    }
}

fn mission_in_project(w: &World, mission_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || w.missions
            .get(mission_id)
            .is_some_and(|m| m.mission.project_id == project_id)
}

fn agent_in_project(w: &World, agent_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || w.agent_mission(agent_id)
            .is_some_and(|m| mission_in_project(w, &m, project_id))
}

pub(super) fn node_in_project(w: &World, node_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || w.node_mission(node_id)
            .is_some_and(|m| mission_in_project(w, &m, project_id))
}

fn thread_in_project(w: &World, thread_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || w.thread_mission(thread_id)
            .is_some_and(|m| mission_in_project(w, &m, project_id))
}

fn edge_in_project(w: &World, edge: &v1::Edge, project_id: &str) -> bool {
    project_id.is_empty()
        || w.node_mission(&edge.dependent_id)
            .or_else(|| w.node_mission(&edge.prerequisite_id))
            .is_some_and(|m| mission_in_project(w, &m, project_id))
}

fn pr_in_project(w: &World, pr: &v1::PullRequest, project_id: &str) -> bool {
    project_id.is_empty() || (!pr.lane_id.is_empty() && node_in_project(w, &pr.lane_id, project_id))
}

fn pr_id_in_project(w: &World, pr_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || w.prs
            .get(pr_id)
            .is_some_and(|pr| pr_in_project(w, pr, project_id))
}

/// The daemon's `paging::backward` on SQL-backed lists: unknown directions are invalid, AROUND is unserved.
pub(crate) fn check_sql_direction(window: Option<&v1::Window>) -> R<()> {
    let Some(raw) = window.and_then(|w| w.direction) else {
        return Ok(());
    };
    match v1::Direction::try_from(raw) {
        Err(_) => Err(ClientError::InvalidArgument(
            "window.direction is unknown".into(),
        )),
        Ok(v1::Direction::Around) => Err(ClientError::IncompatibleProtocol(
            "DIRECTION_AROUND windows are not served yet; page forward from the anchor".into(),
        )),
        Ok(_) => Ok(()),
    }
}

macro_rules! respond {
    ($resp:ident, $paged:expr) => {{
        let paged = $paged;
        // Only some list responses carry fields beyond rows/page/at (e.g. ListTranscript's cursor).
        #[allow(clippy::needless_update)]
        let response = v1::$resp {
            rows: paged.rows,
            page: Some(paged.page),
            at: Some(paged.at),
            ..Default::default()
        };
        Ok(response)
    }};
}

impl Shared {
    pub(crate) fn list_projects(
        &self,
        req: v1::ListProjectsRequest,
    ) -> R<v1::ListProjectsResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let project_id = t.project_id.as_deref().unwrap_or_default();
        let scope = if project_id.is_empty() {
            "projects".to_owned()
        } else {
            format!("projects:{project_id}")
        };
        let rows = w
            .projects
            .values()
            .filter(|project| project_id.is_empty() || project.rid() == project_id)
            .map(|project| Row::new(project.rid(), project.rid(), project.clone()))
            .collect();
        respond!(
            ListProjectsResponse,
            w.page(&scope, req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_imports(&self, req: v1::ListImportsRequest) -> R<v1::ListImportsResponse> {
        check_sql_direction(req.window.as_ref())?;
        let w = self.world.lock();
        let rows = w.import_manifest_rows();
        respond!(
            ListImportsResponse,
            w.page("imports", req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_import_items(
        &self,
        req: v1::ListImportItemsRequest,
    ) -> R<v1::ListImportItemsResponse> {
        let manifest_id = req
            .manifest_ref
            .as_ref()
            .filter(|m| m.kind == "imports" && !m.id.is_empty())
            .map(|m| m.id.clone())
            .ok_or_else(|| ClientError::InvalidArgument("manifest_ref is required".into()))?;
        check_sql_direction(req.window.as_ref())?;
        let w = self.world.lock();
        let scope = format!("import_items|{manifest_id}");
        let rows = w.import_item_rows(&manifest_id);
        respond!(
            ListImportItemsResponse,
            w.page(&scope, req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_missions(
        &self,
        req: v1::ListMissionsRequest,
    ) -> R<v1::ListMissionsResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .missions
            .values()
            .filter(|m| project_id.is_empty() || m.mission.project_id == project_id)
            .map(|m| Row::new(m.mission.rid(), m.mission.rid(), m.mission.clone()))
            .collect();
        respond!(
            ListMissionsResponse,
            w.page(
                &with_project_scope("missions".into(), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_waves(&self, req: v1::ListWavesRequest) -> R<v1::ListWavesResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let project_id = window_project_id(&req.window);
        let root = t
            .mission_id
            .as_ref()
            .and_then(|m| w.missions.get(m))
            .map(|m| m.mission.root_id.clone());
        let parent = t.entity_id.clone().or(root);
        let rows = w
            .waves
            .values()
            .filter(|wave| {
                parent.as_ref().is_none_or(|p| &wave.parent_id == p)
                    && agent_in_project(&w, &wave.parent_id, project_id)
            })
            .map(|wave| Row::new(format!("{:08}", wave.generation), wave.rid(), wave.clone()))
            .collect();
        respond!(
            ListWavesResponse,
            w.page(
                &with_project_scope(format!("waves|{parent:?}"), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_transcript(
        &self,
        req: v1::ListTranscriptRequest,
    ) -> R<v1::ListTranscriptResponse> {
        if req.bounds.is_some() {
            return Err(ClientError::IncompatibleProtocol(
                akort_proto::LIST_TRANSCRIPT_BOUNDS_NOT_SERVED.to_owned(),
            ));
        }
        let w = self.world.lock();
        let t = target(&req.window);
        let project_id = window_project_id(&req.window);
        let rows = w
            .transcript
            .values()
            .filter(|i| {
                t.thread_id.as_ref().is_none_or(|th| &i.thread_id == th)
                    && thread_in_project(&w, &i.thread_id, project_id)
            })
            .map(|i| {
                Row::new(
                    format!("{}:{:012}", i.thread_id, i.ordinal),
                    i.rid(),
                    i.clone(),
                )
            })
            .collect();
        respond!(
            ListTranscriptResponse,
            w.page(
                &with_project_scope(format!("transcript|{:?}", t.thread_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_markers(&self, req: v1::ListMarkersRequest) -> R<v1::ListMarkersResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let project_id = window_project_id(&req.window);
        let rows = w
            .markers
            .values()
            .filter(|m| {
                t.thread_id.as_ref().is_none_or(|th| &m.thread_id == th)
                    && thread_in_project(&w, &m.thread_id, project_id)
            })
            .map(|m| {
                Row::new(
                    format!("{}:{:012}", m.thread_id, m.ordinal),
                    m.rid(),
                    m.clone(),
                )
            })
            .collect();
        respond!(
            ListMarkersResponse,
            w.page(
                &with_project_scope(format!("markers|{:?}", t.thread_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_queue(&self, req: v1::ListQueueRequest) -> R<v1::ListQueueResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let project_id = window_project_id(&req.window);
        let rows = w
            .queue
            .values()
            .filter(|q| {
                t.thread_id.as_ref().is_none_or(|th| &q.thread_id == th)
                    && thread_in_project(&w, &q.thread_id, project_id)
            })
            .map(|q| {
                Row::new(
                    format!("{}:{}", q.thread_id, q.order_key),
                    q.rid(),
                    q.clone(),
                )
            })
            .collect();
        respond!(
            ListQueueResponse,
            w.page(
                &with_project_scope(format!("queue|{:?}", t.thread_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_stages(&self, req: v1::ListStagesRequest) -> R<v1::ListStagesResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let rows = w
            .stages
            .values()
            .filter(|s| t.mission_id.as_ref().is_none_or(|m| ref_id(&s.owner) == m))
            .map(|s| {
                Row::new(
                    format!("{}:{:06}", ref_id(&s.owner), s.ordinal),
                    s.rid(),
                    s.clone(),
                )
            })
            .collect();
        respond!(
            ListStagesResponse,
            w.page(
                &format!("stages|{:?}", t.mission_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_checks(&self, req: v1::ListChecksRequest) -> R<v1::ListChecksResponse> {
        let w = self.world.lock();
        let rows = w
            .checks
            .values()
            .filter(|c| req.stage_id.is_empty() || c.stage_id == req.stage_id)
            .map(|c| {
                Row::new(
                    format!("{}:{:06}", c.stage_id, c.ordinal),
                    c.rid(),
                    c.clone(),
                )
            })
            .collect();
        respond!(
            ListChecksResponse,
            w.page(
                &format!("checks|{}", req.stage_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_todos(&self, req: v1::ListTodosRequest) -> R<v1::ListTodosResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let project_id = window_project_id(&req.window);
        let rows = w
            .todos
            .values()
            .filter(|todo| {
                t.entity_id.as_ref().is_none_or(|a| &todo.agent_id == a)
                    && agent_in_project(&w, &todo.agent_id, project_id)
            })
            .map(|todo| {
                Row::new(
                    format!("{}:{:06}", todo.agent_id, todo.ordinal),
                    todo.rid(),
                    todo.clone(),
                )
            })
            .collect();
        respond!(
            ListTodosResponse,
            w.page(
                &with_project_scope(format!("todos|{:?}", t.entity_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    /// Open requests first, blocking before non-blocking, then age and stable source ID.
    pub(crate) fn list_requests(
        &self,
        req: v1::ListRequestsRequest,
    ) -> R<v1::ListRequestsResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let project_id = window_project_id(&req.window);
        let rows = w
            .requests
            .values()
            .filter(|r| {
                t.mission_id
                    .as_ref()
                    .is_none_or(|m| w.agent_mission(&r.source_id).as_ref() == Some(m))
                    && agent_in_project(&w, &r.source_id, project_id)
            })
            .map(|r| {
                let created = r.created_at.as_ref().map_or(0, |c| c.seconds);
                let key = format!(
                    "{}{}:{created:012}:{}",
                    u8::from(r.resolution.is_some()),
                    u8::from(!r.blocking),
                    r.source_id
                );
                Row::new(key, r.rid(), r.clone())
            })
            .collect();
        respond!(
            ListRequestsResponse,
            w.page(
                &with_project_scope(format!("requests|{:?}", t.mission_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_blockers(
        &self,
        req: v1::ListBlockersRequest,
    ) -> R<v1::ListBlockersResponse> {
        let w = self.world.lock();
        let set = req.blockers.clone().unwrap_or_default();
        let blockers = match set.kind.as_str() {
            "lane_gate" => w.lane_blockers(&set.id, true),
            "mark_done" => w.lane_blockers(&set.id, false),
            _ => w.blocker_sets.get(&set.id).cloned().unwrap_or_default(),
        };
        let rows = blockers
            .into_iter()
            .map(|b| Row::new(b.rid().to_owned(), b.rid().to_owned(), b))
            .collect();
        respond!(
            ListBlockersResponse,
            w.page(
                &format!("blockers|{}|{}", set.kind, set.id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_artifacts(
        &self,
        req: v1::ListArtifactsRequest,
    ) -> R<v1::ListArtifactsResponse> {
        let w = self.world.lock();
        respond!(
            ListArtifactsResponse,
            w.page(
                "artifacts",
                req.window.as_ref(),
                by_ref(w.artifacts.values())
            )?
        )
    }

    /// Pages a message or staged body in fixed-size chunks.
    pub(crate) fn list_chunks(&self, req: v1::ListChunksRequest) -> R<v1::ListChunksResponse> {
        const CHUNK: usize = 16 * 1024;
        let w = self.world.lock();
        let source = req.source.clone().unwrap_or_default();
        let body = w
            .bodies
            .get(&source.id)
            .ok_or_else(|| ClientError::NotFound(format!("body {}", source.id)))?;
        let rows = body
            .chunks(CHUNK)
            .enumerate()
            .map(|(index, data)| {
                let id = format!("{}#{index}", source.id);
                let chunk = v1::Chunk {
                    r#ref: Some(w.r("chunk", &id, 1)),
                    ordinal: index as u64,
                    data: data.to_vec(),
                    digest: crate::staging::digest(data),
                };
                Row::new(format!("{index:012}"), id, chunk)
            })
            .collect();
        respond!(
            ListChunksResponse,
            w.page(&format!("chunks|{}", source.id), req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_subtree(&self, req: v1::ListSubtreeRequest) -> R<v1::ListSubtreeResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let root = w
            .agents
            .get(&req.root_id)
            .ok_or_else(|| ClientError::NotFound(format!("agent {}", req.root_id)))?;
        let base = root.depth;
        let max = if req.max_depth == 0 && req.min_depth == 0 {
            u32::MAX
        } else {
            req.max_depth
        };
        let rows = w
            .agents
            .values()
            .filter(|a| a.mission_id == root.mission_id && w.descends_from(&a.agent, &req.root_id))
            .filter(|a| {
                let depth = a.depth - base;
                depth >= req.min_depth
                    && depth <= max
                    && agent_in_project(&w, a.agent.rid(), project_id)
            })
            .map(|a| {
                Row::new(
                    format!("{:04}:{:08}", a.depth, a.ordinal),
                    a.agent.rid(),
                    a.agent.clone(),
                )
            })
            .collect();
        let scope = with_project_scope(
            format!(
                "subtree|{}|{}|{}",
                req.root_id, req.min_depth, req.max_depth
            ),
            project_id,
        );
        respond!(
            ListSubtreeResponse,
            w.page(&scope, req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_ancestors(
        &self,
        req: v1::ListAncestorsRequest,
    ) -> R<v1::ListAncestorsResponse> {
        let w = self.world.lock();
        let mut rows = Vec::new();
        let mut cursor = w
            .agents
            .get(&req.agent_id)
            .and_then(|a| a.agent.parent_id.clone());
        while let Some(id) = cursor {
            let Some(rec) = w.agents.get(&id) else { break };
            rows.push(Row::new(
                format!("{:04}", rec.depth),
                id.clone(),
                rec.agent.clone(),
            ));
            cursor = rec.agent.parent_id.clone();
        }
        respond!(
            ListAncestorsResponse,
            w.page(
                &format!("ancestors|{}", req.agent_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_folded_milestones(
        &self,
        req: v1::ListFoldedMilestonesRequest,
    ) -> R<v1::ListFoldedMilestonesResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .tree_milestones
            .values()
            .filter(|m| {
                (req.root_id.is_empty() || m.root_agent_id == req.root_id)
                    && agent_in_project(&w, &m.root_agent_id, project_id)
            })
            .map(|m| Row::new(m.rid(), m.rid(), m.clone()))
            .collect();
        respond!(
            ListFoldedMilestonesResponse,
            w.page(
                &with_project_scope(format!("folded|{}", req.root_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_wave_members(
        &self,
        req: v1::ListWaveMembersRequest,
    ) -> R<v1::ListWaveMembersResponse> {
        let w = self.world.lock();
        let rows = w
            .wave_members
            .values()
            .filter(|m| m.wave_id == req.wave_id)
            .map(|m| Row::new(m.rid(), m.rid(), m.clone()))
            .collect();
        respond!(
            ListWaveMembersResponse,
            w.page(
                &format!("members|{}", req.wave_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_watchers(
        &self,
        req: v1::ListWatchersRequest,
    ) -> R<v1::ListWatchersResponse> {
        let w = self.world.lock();
        respond!(
            ListWatchersResponse,
            w.page("watchers", req.window.as_ref(), by_ref(w.watchers.values()))?
        )
    }

    pub(crate) fn list_watcher_runs(
        &self,
        req: v1::ListWatcherRunsRequest,
    ) -> R<v1::ListWatcherRunsResponse> {
        let w = self.world.lock();
        let rows = w
            .watcher_runs
            .values()
            .filter(|r| req.watcher_id.is_empty() || r.watcher_id == req.watcher_id)
            .map(|r| Row::new(r.rid(), r.rid(), r.clone()))
            .collect();
        respond!(
            ListWatcherRunsResponse,
            w.page(
                &format!("watcher_runs|{}", req.watcher_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_processes(
        &self,
        req: v1::ListProcessesRequest,
    ) -> R<v1::ListProcessesResponse> {
        let w = self.world.lock();
        respond!(
            ListProcessesResponse,
            w.page(
                "processes",
                req.window.as_ref(),
                by_ref(w.processes.values())
            )?
        )
    }

    pub(crate) fn list_logs(&self, req: v1::ListLogsRequest) -> R<v1::ListLogsResponse> {
        let w = self.world.lock();
        let rows = w
            .logs
            .values()
            .filter(|l| req.process_id.is_empty() || l.process_id == req.process_id)
            .map(|l| {
                Row::new(
                    format!("{}:{:012}", l.process_id, l.ordinal),
                    l.rid(),
                    l.clone(),
                )
            })
            .collect();
        respond!(
            ListLogsResponse,
            w.page(
                &format!("logs|{}", req.process_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_recovery_batches(
        &self,
        req: v1::ListRecoveryBatchesRequest,
    ) -> R<v1::ListRecoveryBatchesResponse> {
        let w = self.world.lock();
        let rows = w
            .recovery_batches
            .values()
            .map(|b| Row::new(b.recovery_id.clone(), b.recovery_id.clone(), b.clone()))
            .collect();
        respond!(
            ListRecoveryBatchesResponse,
            w.page("recovery_batches", req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_nodes(&self, req: v1::ListNodesRequest) -> R<v1::ListNodesResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let mission_id = t.mission_id.as_deref().unwrap_or_default();
        let project_id = window_project_id(&req.window);
        let rows = w
            .nodes
            .values()
            .filter(|n| {
                (mission_id.is_empty() || n.mission_id == mission_id)
                    && node_in_project(&w, &n.node.id, project_id)
            })
            .map(|n| {
                Row::new(
                    format!("{:08}", n.ordinal),
                    n.node.id.clone(),
                    n.node.clone(),
                )
            })
            .collect();
        respond!(
            ListNodesResponse,
            w.page(
                &with_project_scope(format!("nodes|{mission_id}"), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_edges(&self, req: v1::ListEdgesRequest) -> R<v1::ListEdgesResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = by_ref(
            w.edges
                .values()
                .filter(|edge| edge_in_project(&w, edge, project_id)),
        );
        respond!(
            ListEdgesResponse,
            w.page(
                &with_project_scope("edges".into(), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_delta(&self, req: v1::ListDeltaRequest) -> R<v1::ListDeltaResponse> {
        let w = self.world.lock();
        let to = if req.to_structural_revision == 0 {
            u64::MAX
        } else {
            req.to_structural_revision
        };
        let rows = w
            .deltas
            .values()
            .filter(|d| {
                d.structural_revision > req.from_structural_revision && d.structural_revision <= to
            })
            .map(|d| {
                Row::new(
                    format!("{:012}:{}", d.structural_revision, d.rid()),
                    d.rid(),
                    d.clone(),
                )
            })
            .collect();
        let scope = format!(
            "delta|{}|{}",
            req.from_structural_revision, req.to_structural_revision
        );
        respond!(
            ListDeltaResponse,
            w.page(&scope, req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_findings(
        &self,
        req: v1::ListFindingsRequest,
    ) -> R<v1::ListFindingsResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let project_id = window_project_id(&req.window);
        let rows = w
            .findings
            .values()
            .filter(|f| {
                t.node_id.as_ref().is_none_or(|n| &f.lane_id == n)
                    && node_in_project(&w, &f.lane_id, project_id)
            })
            .map(|f| Row::new(f.rid(), f.rid(), f.clone()))
            .collect();
        respond!(
            ListFindingsResponse,
            w.page(
                &with_project_scope(format!("findings|{:?}", t.node_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_milestones(
        &self,
        req: v1::ListMilestonesRequest,
    ) -> R<v1::ListMilestonesResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = by_ref(
            w.plan_milestones
                .values()
                .filter(|m| node_in_project(&w, &m.boundary_node_id, project_id)),
        );
        respond!(
            ListMilestonesResponse,
            w.page(
                &with_project_scope("milestones".into(), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_milestone_range(
        &self,
        req: v1::ListMilestoneRangeRequest,
    ) -> R<v1::ListMilestoneRangeResponse> {
        let w = self.world.lock();
        let to = if req.to_ordinal == 0 {
            u64::MAX
        } else {
            req.to_ordinal
        };
        let rows = w
            .archived
            .values()
            .filter(|a| a.milestone_id == req.milestone_id)
            .filter(|a| a.range_ordinal >= req.from_ordinal && a.range_ordinal <= to)
            .map(|a| Row::new(format!("{:012}", a.range_ordinal), a.rid(), a.clone()))
            .collect();
        let scope = format!(
            "milestone_range|{}|{}|{}",
            req.milestone_id, req.from_ordinal, req.to_ordinal
        );
        respond!(
            ListMilestoneRangeResponse,
            w.page(&scope, req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_file_locks(
        &self,
        req: v1::ListFileLocksRequest,
    ) -> R<v1::ListFileLocksResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .file_locks
            .values()
            .filter(|l| {
                (req.repo_id.is_empty() || l.repo_id == req.repo_id)
                    && node_in_project(&w, &l.holder_lane_id, project_id)
            })
            .map(|l| {
                Row::new(
                    format!("{}:{}", l.repo_id, l.canonical_path),
                    l.rid(),
                    l.clone(),
                )
            })
            .collect();
        respond!(
            ListFileLocksResponse,
            w.page(
                &with_project_scope(format!("file_locks|{}", req.repo_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_contracts(
        &self,
        req: v1::ListContractsRequest,
    ) -> R<v1::ListContractsResponse> {
        let w = self.world.lock();
        respond!(
            ListContractsResponse,
            w.page(
                "contracts",
                req.window.as_ref(),
                by_ref(w.contracts.values())
            )?
        )
    }

    pub(crate) fn list_landing_stages(
        &self,
        req: v1::ListLandingStagesRequest,
    ) -> R<v1::ListLandingStagesResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .landing_stages
            .values()
            .filter(|s| {
                (req.lane_id.is_empty() || s.lane_id == req.lane_id)
                    && node_in_project(&w, &s.lane_id, project_id)
            })
            .map(|s| Row::new(s.rid(), s.rid(), s.clone()))
            .collect();
        respond!(
            ListLandingStagesResponse,
            w.page(
                &with_project_scope(format!("landing|{}", req.lane_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn get_lane_gate(&self, req: v1::Target) -> R<v1::LaneGate> {
        let w = self.world.lock();
        let node = req
            .node_id
            .clone()
            .ok_or_else(|| ClientError::InvalidArgument("target.node_id is required".into()))?;
        w.lane_gate(&node)
            .ok_or_else(|| ClientError::NotFound(format!("plan node {node}")))
    }

    pub(crate) fn lane_inspect(&self, req: v1::Target) -> R<v1::LaneInspection> {
        let w = self.world.lock();
        if req.environment_id != w.env_id {
            return Err(ClientError::NotFound(format!(
                "environment {}",
                req.environment_id
            )));
        }
        let node_id = req
            .node_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| ClientError::NotFound("lane".into()))?;
        let rec = w
            .nodes
            .get(node_id)
            .ok_or_else(|| ClientError::NotFound(format!("lane {node_id}")))?;
        let gate = w
            .lane_gate(node_id)
            .ok_or_else(|| ClientError::NotFound(format!("lane {node_id}")))?;
        let blockers = w.lane_blockers(node_id, true);
        let untriaged_count = w
            .findings
            .values()
            .filter(|f| {
                f.lane_id == node_id
                    && f.disposition.is_none()
                    && f.state != Some(v1::FindingState::Resolved as i32)
            })
            .count() as u64;
        let blocking_open_count = blockers
            .iter()
            .filter(|b| b.reason_code == "blocking_finding_open")
            .count() as u64;
        Ok(v1::LaneInspection {
            target: Some(req.clone()),
            gate: Some(gate),
            diffstat: None,
            verification: None,
            untriaged_count,
            blocking_open_count,
            review_rounds: rec.node.review_count as u32,
            verdict: rec.node.verdict,
            reviewed_sha: rec.node.reviewed_sha.clone(),
            adoption: w.live_plan_adoption(node_id),
            attestation: None,
        })
    }

    pub(crate) fn get_scope(&self, req: v1::Target) -> R<v1::LeadScope> {
        let w = self.world.lock();
        if !req.environment_id.is_empty() && req.environment_id != w.env_id {
            return Err(ClientError::NotFound(format!(
                "environment {}",
                req.environment_id
            )));
        }
        let (Some(mission_id), Some(agent_id)) = (
            req.mission_id.as_deref().filter(|v| !v.is_empty()),
            req.entity_id.as_deref().filter(|v| !v.is_empty()),
        ) else {
            return Err(ClientError::InvalidPageCut(
                "ISSUE_CODE_INVALID_ARGUMENT".into(),
            ));
        };
        let stored = w
            .plan_w4
            .scopes
            .get(&(mission_id.to_owned(), agent_id.to_owned()))
            .ok_or_else(|| ClientError::InvalidPageCut("ISSUE_CODE_NOT_FOUND".into()))?;
        let mut scope = stored.scope.clone();
        scope.mission_id = mission_id.to_owned();
        scope.agent_id = agent_id.to_owned();
        scope.r#ref = Some(v1::Ref {
            kind: "scope_ledgers".to_owned(),
            id: agent_id.to_owned(),
            revision: stored.revision,
            environment_id: req.environment_id,
        });
        Ok(scope)
    }

    pub(crate) fn check_scope_criteria(&self, req: v1::Target) -> R<v1::ScopeCriteriaReport> {
        let scope = self.get_scope(req)?;
        let mut report = v1::ScopeCriteriaReport::default();
        for criterion in scope.criteria {
            match criterion.state() {
                v1::ScopeCriterionState::Open => report.open.push(criterion),
                v1::ScopeCriterionState::Verified => report.verified.push(criterion),
                v1::ScopeCriterionState::Waived => report.waived.push(criterion),
            }
        }
        report.complete = report.open.is_empty();
        Ok(report)
    }

    pub(crate) fn list_prs(&self, req: v1::ListPrsRequest) -> R<v1::ListPrsResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .prs
            .values()
            .filter(|p| pr_in_project(&w, p, project_id))
            .map(|p| Row::new(format!("{}:{:08}", p.repo_id, p.number), p.rid(), p.clone()))
            .collect();
        respond!(
            ListPrsResponse,
            w.page(
                &with_project_scope("prs".into(), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_pr_checks(
        &self,
        req: v1::ListPrChecksRequest,
    ) -> R<v1::ListPrChecksResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .pr_checks
            .values()
            .filter(|c| {
                (req.pr_id.is_empty() || c.pr_id == req.pr_id)
                    && pr_id_in_project(&w, &c.pr_id, project_id)
            })
            .map(|c| Row::new(c.rid(), c.rid(), c.clone()))
            .collect();
        respond!(
            ListPrChecksResponse,
            w.page(
                &with_project_scope(format!("pr_checks|{}", req.pr_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_review_guide(
        &self,
        req: v1::ListReviewGuideRequest,
    ) -> R<v1::ListReviewGuideResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .guide
            .values()
            .filter(|g| {
                (req.pr_id.is_empty() || g.pr_id == req.pr_id)
                    && pr_id_in_project(&w, &g.pr_id, project_id)
            })
            .map(|g| Row::new(format!("{:08}", g.ordinal), g.rid(), g.clone()))
            .collect();
        respond!(
            ListReviewGuideResponse,
            w.page(
                &with_project_scope(format!("guide|{}", req.pr_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_threads(&self, req: v1::ListThreadsRequest) -> R<v1::ListThreadsResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .threads
            .values()
            .filter(|t| {
                (req.pr_id.is_empty() || t.pr_id == req.pr_id)
                    && pr_id_in_project(&w, &t.pr_id, project_id)
            })
            .map(|t| Row::new(t.rid(), t.rid(), t.clone()))
            .collect();
        respond!(
            ListThreadsResponse,
            w.page(
                &with_project_scope(format!("threads|{}", req.pr_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_changes(&self, req: v1::ListChangesRequest) -> R<v1::ListChangesResponse> {
        let w = self.world.lock();
        let rows = w
            .changes
            .values()
            .filter(|c| req.pr_id.is_empty() || c.pr_id == req.pr_id)
            .map(|c| Row::new(c.path.clone(), c.rid(), c.clone()))
            .collect();
        respond!(
            ListChangesResponse,
            w.page(&format!("changes|{}", req.pr_id), req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_hunks(&self, req: v1::ListHunksRequest) -> R<v1::ListHunksResponse> {
        let w = self.world.lock();
        let rows = w
            .hunks
            .values()
            .filter(|h| req.file_id.is_empty() || h.file_id == req.file_id)
            .map(|h| Row::new(format!("{:08}", h.ordinal), h.rid(), h.clone()))
            .collect();
        respond!(
            ListHunksResponse,
            w.page(&format!("hunks|{}", req.file_id), req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_harnesses(
        &self,
        req: v1::ListHarnessesRequest,
    ) -> R<v1::ListHarnessesResponse> {
        let w = self.world.lock();
        let rows = w
            .harnesses
            .values()
            .map(|h| {
                let rank = h.connection.unwrap_or(i32::MAX);
                Row::new(
                    format!("{rank}:{}", h.label.to_lowercase()),
                    h.harness_key.clone(),
                    h.clone(),
                )
            })
            .collect();
        respond!(
            ListHarnessesResponse,
            w.page("harnesses", req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_models(&self, req: v1::ListModelsRequest) -> R<v1::ListModelsResponse> {
        let w = self.world.lock();
        let rows = w
            .models
            .values()
            .filter(|m| req.harness_key.as_ref().is_none_or(|h| &m.harness_key == h))
            .map(|m| Row::new(m.rid(), m.rid(), m.clone()))
            .collect();
        respond!(
            ListModelsResponse,
            w.page(
                &format!("models|{:?}", req.harness_key),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_pools(&self, req: v1::ListPoolsRequest) -> R<v1::ListPoolsResponse> {
        let w = self.world.lock();
        let rows = w
            .pools
            .values()
            .filter(|p| req.harness_key.as_ref().is_none_or(|h| &p.harness_key == h))
            .map(|p| Row::new(p.rid(), p.rid(), p.clone()))
            .collect();
        respond!(
            ListPoolsResponse,
            w.page(
                &format!("pools|{:?}", req.harness_key),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_accounts(
        &self,
        req: v1::ListAccountsRequest,
    ) -> R<v1::ListAccountsResponse> {
        let w = self.world.lock();
        let rows = w
            .accounts
            .values()
            .filter(|a| {
                req.harness_key
                    .as_ref()
                    .is_none_or(|h| &a.account.harness_key == h)
            })
            .filter(|a| req.pool_key.as_ref().is_none_or(|p| &a.pool_key == p))
            .map(|a| Row::new(a.account.rid(), a.account.rid(), a.account.clone()))
            .collect();
        let scope = format!("accounts|{:?}|{:?}", req.harness_key, req.pool_key);
        respond!(
            ListAccountsResponse,
            w.page(&scope, req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_pins(&self, req: v1::ListPinsRequest) -> R<v1::ListPinsResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .pins
            .values()
            .filter(|p| req.account_key.as_ref().is_none_or(|a| &p.account_key == a))
            .filter(|p| req.agent_id.as_ref().is_none_or(|a| &p.agent_id == a))
            .filter(|p| agent_in_project(&w, &p.agent_id, project_id))
            .map(|p| Row::new(p.agent_id.clone(), p.rid(), p.clone()))
            .collect();
        let scope = with_project_scope(
            format!("pins|{:?}|{:?}", req.account_key, req.agent_id),
            project_id,
        );
        respond!(ListPinsResponse, w.page(&scope, req.window.as_ref(), rows)?)
    }

    pub(crate) fn list_quotas(&self, req: v1::ListQuotasRequest) -> R<v1::ListQuotasResponse> {
        let w = self.world.lock();
        let rows = w
            .quotas
            .values()
            .filter(|q| req.account_key.is_empty() || q.account_key == req.account_key)
            .map(|q| Row::new(q.rid(), q.rid(), q.clone()))
            .collect();
        respond!(
            ListQuotasResponse,
            w.page(
                &format!("quotas|{}", req.account_key),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_usage(&self, req: v1::ListUsageRequest) -> R<v1::ListUsageResponse> {
        let w = self.world.lock();
        let rows = w
            .usage
            .values()
            .filter(|u| req.account_key.as_ref().is_none_or(|a| &u.account_key == a))
            .map(|u| Row::new(u.rid(), u.rid(), u.clone()))
            .collect();
        respond!(
            ListUsageResponse,
            w.page(
                &format!("usage|{:?}", req.account_key),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_capabilities(
        &self,
        req: v1::ListCapabilitiesRequest,
    ) -> R<v1::ListCapabilitiesResponse> {
        let w = self.world.lock();
        let rows = super::atlas::CAPABILITY_COLUMNS
            .iter()
            .enumerate()
            .filter_map(|(index, column)| {
                w.capabilities
                    .get(&(req.harness_key.clone(), (*column).to_owned()))
                    .map(|c| Row::new(format!("{index:02}"), c.key.clone(), c.clone()))
            })
            .collect();
        respond!(
            ListCapabilitiesResponse,
            w.page(
                &format!("capabilities|{}", req.harness_key),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_policies(
        &self,
        req: v1::ListPoliciesRequest,
    ) -> R<v1::ListPoliciesResponse> {
        let w = self.world.lock();
        respond!(
            ListPoliciesResponse,
            w.page("policies", req.window.as_ref(), by_ref(w.policies.values()))?
        )
    }

    pub(crate) fn list_fallback_entries(
        &self,
        req: v1::ListFallbackEntriesRequest,
    ) -> R<v1::ListFallbackEntriesResponse> {
        let w = self.world.lock();
        let rows = w
            .fallback_entries
            .iter()
            .filter(|((chain, _), _)| chain == &req.chain_id)
            .map(|((_, ordinal), e)| Row::new(format!("{ordinal:08}"), e.rid(), e.clone()))
            .collect();
        respond!(
            ListFallbackEntriesResponse,
            w.page(
                &format!("fallback_entries|{}", req.chain_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_route_history(
        &self,
        req: v1::ListRouteHistoryRequest,
    ) -> R<v1::ListRouteHistoryResponse> {
        let w = self.world.lock();
        let project_id = window_project_id(&req.window);
        let rows = w
            .route_history
            .values()
            .filter(|e| req.agent_id.as_ref().is_none_or(|a| &e.agent_id == a))
            .filter(|e| agent_in_project(&w, &e.agent_id, project_id))
            .map(|e| {
                let at = e.occurred_at.as_ref().map_or(0, |t| t.seconds);
                Row::new(
                    format!("{at:012}:{}:{:08}", e.agent_id, e.pin_generation),
                    e.rid(),
                    e.clone(),
                )
            })
            .collect();
        respond!(
            ListRouteHistoryResponse,
            w.page(
                &with_project_scope(format!("route_history|{:?}", req.agent_id), project_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_roles(&self, req: v1::ListRolesRequest) -> R<v1::ListRolesResponse> {
        let w = self.world.lock();
        respond!(
            ListRolesResponse,
            w.page("roles", req.window.as_ref(), by_ref(w.roles.values()))?
        )
    }

    pub(crate) fn list_mcp_servers(
        &self,
        req: v1::ListMcpServersRequest,
    ) -> R<v1::ListMcpServersResponse> {
        let w = self.world.lock();
        respond!(
            ListMcpServersResponse,
            w.page(
                "mcp_servers",
                req.window.as_ref(),
                by_ref(w.mcp_servers.values())
            )?
        )
    }

    pub(crate) fn list_environments(
        &self,
        req: v1::ListEnvironmentsRequest,
    ) -> R<v1::ListEnvironmentsResponse> {
        let w = self.world.lock();
        respond!(
            ListEnvironmentsResponse,
            w.page(
                "environments",
                req.window.as_ref(),
                by_ref(w.environments.values())
            )?
        )
    }

    pub(crate) fn list_routes(&self, req: v1::ListRoutesRequest) -> R<v1::ListRoutesResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let rows = w
            .routes
            .values()
            .filter(|r| t.entity_id.as_ref().is_none_or(|e| &r.environment_id == e))
            .map(|r| {
                Row::new(
                    format!("{}:{}", r.environment_id, r.rid()),
                    r.rid(),
                    r.clone(),
                )
            })
            .collect();
        respond!(
            ListRoutesResponse,
            w.page(
                &format!("routes|{:?}", t.entity_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_devices(&self, req: v1::ListDevicesRequest) -> R<v1::ListDevicesResponse> {
        let w = self.world.lock();
        respond!(
            ListDevicesResponse,
            w.page("devices", req.window.as_ref(), by_ref(w.devices.values()))?
        )
    }

    pub(crate) fn list_leases(&self, req: v1::ListLeasesRequest) -> R<v1::ListLeasesResponse> {
        let w = self.world.lock();
        let t = target(&req.window);
        let rows = w
            .leases
            .values()
            .filter(|l| {
                req.resource_key
                    .as_ref()
                    .is_none_or(|r| &l.resource_key == r)
            })
            .filter(|l| t.entity_id.as_ref().is_none_or(|e| &l.environment_id == e))
            .map(|l| {
                Row::new(
                    format!("{}:{}:{}", l.environment_id, l.resource_key, l.rid()),
                    l.rid(),
                    l.clone(),
                )
            })
            .collect();
        let scope = format!("leases|{:?}|{:?}", req.resource_key, t.entity_id);
        respond!(
            ListLeasesResponse,
            w.page(&scope, req.window.as_ref(), rows)?
        )
    }

    pub(crate) fn list_waiters(&self, req: v1::ListWaitersRequest) -> R<v1::ListWaitersResponse> {
        let w = self.world.lock();
        let rows = w
            .waiters
            .values()
            .filter(|x| {
                req.resource_key
                    .as_ref()
                    .is_none_or(|r| &x.resource_key == r)
            })
            .map(|x| {
                Row::new(
                    format!("{}:{}:{:08}", x.environment_id, x.resource_key, x.position),
                    x.rid(),
                    x.clone(),
                )
            })
            .collect();
        respond!(
            ListWaitersResponse,
            w.page(
                &format!("waiters|{:?}", req.resource_key),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_host_receipts(
        &self,
        req: v1::ListHostReceiptsRequest,
    ) -> R<v1::ListHostReceiptsResponse> {
        let w = self.world.lock();
        let rows = w
            .host_receipts
            .values()
            .filter(|h| {
                req.origin_environment_id
                    .as_ref()
                    .is_none_or(|o| &h.origin_environment_id == o)
            })
            .map(|h| Row::new(h.rid(), h.rid(), h.clone()))
            .collect();
        respond!(
            ListHostReceiptsResponse,
            w.page(
                &format!("host_receipts|{:?}", req.origin_environment_id),
                req.window.as_ref(),
                rows
            )?
        )
    }

    pub(crate) fn list_handoffs(
        &self,
        req: v1::ListHandoffsRequest,
    ) -> R<v1::ListHandoffsResponse> {
        let w = self.world.lock();
        respond!(
            ListHandoffsResponse,
            w.page("handoffs", req.window.as_ref(), by_ref(w.handoffs.values()))?
        )
    }
}

impl World {
    pub(crate) fn descends_from(&self, agent: &v1::Agent, root_id: &str) -> bool {
        let mut cursor = Some(ref_id(&agent.r#ref).to_owned());
        while let Some(id) = cursor {
            if id == root_id {
                return true;
            }
            cursor = self.agents.get(&id).and_then(|a| a.agent.parent_id.clone());
        }
        false
    }
}
