use akort_daemon_authz::authz::{self, ActorKind, ReadScope};
use akort_daemon_mission::mission;
use akort_proto::v1;
use akort_rpc::v1::docs_service_server::DocsService;
use akort_rpc::v1::event_stream_service_server::EventStreamService;
use akort_rpc::v1::search_service_server::SearchService;
use tonic::{Request, Response, Status};

use super::{AkortService, read_docs_scoped, window_target, with_window_target};
use crate::mesh::policy::Rpc;
use crate::mesh::{self, conn_ctx};
use crate::{paging, stream};

#[tonic::async_trait]
impl DocsService for AkortService {
    async fn index(
        &self,
        request: Request<v1::DocsIndexRequest>,
    ) -> Result<Response<v1::DocsIndexResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = window_target(&request.window);
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.window = with_window_target(request.window.take(), target);
            crate::docs::index::index(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn for_files(
        &self,
        request: Request<v1::DocsForFilesRequest>,
    ) -> Result<Response<v1::DocsForFilesResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = request.target.take().unwrap_or_default();
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.target = Some(target);
            crate::docs::index::for_files(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn search(
        &self,
        request: Request<v1::DocsSearchRequest>,
    ) -> Result<Response<v1::DocsSearchResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = window_target(&request.window);
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.window = with_window_target(request.window.take(), target);
            crate::docs::index::search(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn read(
        &self,
        request: Request<v1::DocsReadRequest>,
    ) -> Result<Response<v1::DocsReadResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = request.target.take().unwrap_or_default();
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.target = Some(target);
            crate::docs::index::read(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn list_stale(
        &self,
        request: Request<v1::DocsListStaleRequest>,
    ) -> Result<Response<v1::DocsListStaleResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = window_target(&request.window);
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.window = with_window_target(request.window.take(), target);
            crate::docs::index::list_stale(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn upsert(
        &self,
        request: Request<v1::DocsUpsertRequest>,
    ) -> Result<Response<v1::Receipt>, Status> {
        self.submit(request).await
    }

    async fn mark_verified(
        &self,
        request: Request<v1::DocsMarkVerifiedRequest>,
    ) -> Result<Response<v1::Receipt>, Status> {
        self.submit(request).await
    }

    async fn rebuild_index(
        &self,
        request: Request<v1::DocsRebuildIndexRequest>,
    ) -> Result<Response<v1::Receipt>, Status> {
        self.submit(request).await
    }

    async fn set_project_repo(
        &self,
        request: Request<v1::SetProjectRepoRequest>,
    ) -> Result<Response<v1::Receipt>, Status> {
        self.submit(request).await
    }
}

#[tonic::async_trait]
impl SearchService for AkortService {
    async fn search(
        &self,
        request: Request<v1::SearchRequest>,
    ) -> Result<Response<v1::SearchResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let request = request.into_inner();
        let kinds = request
            .kinds
            .iter()
            .map(|raw| {
                v1::SearchKind::try_from(*raw)
                    .map_err(|_| Status::invalid_argument("unknown search kind"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let cut = self.daemon.cut();
        let env = cut.env.clone();
        let scope = ReadScope::Search {
            mission_id: window_target(&request.window).mission_id,
        };
        let cut_for_read = cut.clone();
        let (rows, page) = self
            .daemon
            .read_visible(&actor, scope, move |s, viewer| {
                let hits = mission::search(s, &env, &request.query, &kinds);
                let rows = hits
                    .iter()
                    .filter(|(_, hit)| authz::agent_can_see_search_hit(s, viewer, hit))
                    .map(|(key, hit)| (key.clone(), hit))
                    .collect();
                paging::page(
                    &cut_for_read,
                    request.window.as_ref(),
                    &format!("search:{}:{:?}", request.query, request.kinds),
                    rows,
                )
            })
            .await??;
        Ok(Response::new(v1::SearchResponse {
            rows,
            page: Some(page),
            at: Some(cut.cursor()),
        }))
    }
}

#[tonic::async_trait]
impl EventStreamService for AkortService {
    type SyncEventsStream = mesh::Revocable<stream::Outbound>;

    async fn sync_events(
        &self,
        request: Request<tonic::Streaming<v1::ClientFrame>>,
    ) -> Result<Response<Self::SyncEventsStream>, Status> {
        let actor = self.authenticate(&request).await?;
        if matches!(
            actor.kind,
            ActorKind::Agent { .. } | ActorKind::Bridge { .. }
        ) {
            return Err(Status::permission_denied(
                "agents may not subscribe to raw SyncEvents",
            ));
        }
        let authz = self.daemon.mesh().subscribe_authz(&actor.device);
        self.gate(&request, &actor, Rpc::SyncEvents)?;
        if self.daemon.is_device_revoked(&actor.device) {
            return Err(Status::permission_denied("device revoked"));
        }
        let ctx = conn_ctx(&request);
        let mut response = Response::new(mesh::revocable(
            authz,
            stream::sync_events(self.daemon.clone(), actor, ctx, request.into_inner()),
        ));
        let metadata = response.metadata_mut();
        if let Ok(value) = self.daemon.environment_id().parse() {
            metadata.insert("x-akort-environment", value);
        }
        if let Ok(value) = self.daemon.stream_epoch().parse() {
            metadata.insert("x-akort-stream-epoch", value);
        }
        Ok(response)
    }
}
