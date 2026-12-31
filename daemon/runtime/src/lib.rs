//! `AkortDaemon`, its command implementations, the networked mesh and the gRPC server.

#[doc(hidden)]
pub mod action_prompt;
#[doc(hidden)]
pub mod bound;
pub mod browser;
pub mod daemon;
pub mod design;
pub mod desktop;
pub mod fixture;
#[cfg(any(test, feature = "test-support"))]
mod host;
#[doc(hidden)]
pub mod internal;
pub mod mesh_rpc;
pub mod plan_engine;
pub mod resources;
#[doc(hidden)]
pub mod retention;
pub mod routing;
pub mod server;
#[cfg(all(test, target_os = "linux"))]
mod shim_tests;
pub mod stream;

use std::sync::Arc;

use akort_daemon_authz::role_config;
use akort_daemon_containment::{containment, process};
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_kernel::test_support;
use akort_daemon_kernel::{
    clock, error, event_scope, failpoint_async, file_lock, identity, paging, session, staging,
    state, storage, telemetry, transcript,
};
#[cfg(test)]
use akort_daemon_kernel::{tokens, transcript_work};
use akort_daemon_mission::{scheduled_tasks, scheduler};
use akort_daemon_plan_engine::{adopt_command, release_files};
use akort_daemon_workspace::docs;

pub use akort_daemon_authz::authz::ActorKind;
pub use akort_daemon_kernel::{Io, error::DaemonError, state::DaemonState};
pub use akort_proto::v1;
pub use daemon::{Actor, AkortDaemon, Command, DaemonConfig, PeerTransport};

/// The mesh crate, under the path that this crate and its users name.
pub mod mesh {
    pub use akort_daemon_mesh::*;
}

/// The test [`mesh::lane_process::test_launcher`] re-enters this crate's test binary through.
#[cfg(test)]
const SHIM_ENTRY: &str = "shim_tests::shim_entry";

pub fn router(daemon: Arc<AkortDaemon>) -> tonic::transport::server::Router {
    router_with(tonic::transport::Server::builder(), daemon)
}

/// [`router`] on a configured server builder (e.g. the mesh h2 keepalive).
pub fn router_with(
    mut builder: tonic::transport::Server,
    daemon: Arc<AkortDaemon>,
) -> tonic::transport::server::Router {
    use akort_rpc::v1::activity_service_server::ActivityServiceServer;
    use akort_rpc::v1::artifact_service_server::ArtifactServiceServer;
    use akort_rpc::v1::browser_service_server::BrowserServiceServer;
    use akort_rpc::v1::desktop_service_server::DesktopServiceServer;
    use akort_rpc::v1::docs_service_server::DocsServiceServer;
    use akort_rpc::v1::environment_service_server::EnvironmentServiceServer;
    use akort_rpc::v1::event_stream_service_server::EventStreamServiceServer;
    use akort_rpc::v1::mission_service_server::MissionServiceServer;
    use akort_rpc::v1::plan_service_server::PlanServiceServer;
    use akort_rpc::v1::pr_service_server::PrServiceServer;
    use akort_rpc::v1::project_service_server::ProjectServiceServer;
    use akort_rpc::v1::routing_service_server::RoutingServiceServer;
    use akort_rpc::v1::schedule_service_server::ScheduleServiceServer;
    use akort_rpc::v1::search_service_server::SearchServiceServer;
    use akort_rpc::v1::tree_service_server::TreeServiceServer;
    use akort_rpc::v1::update_service_server::UpdateServiceServer;

    let service = Arc::new(server::AkortService::new(daemon));
    let mesh = mesh_router(service.clone());
    builder
        .add_service(MissionServiceServer::from_arc(service.clone()))
        .add_service(ProjectServiceServer::from_arc(service.clone()))
        .add_service(TreeServiceServer::from_arc(service.clone()))
        .add_service(PlanServiceServer::from_arc(service.clone()))
        .add_service(PrServiceServer::from_arc(service.clone()))
        .add_service(RoutingServiceServer::from_arc(service.clone()))
        .add_service(EnvironmentServiceServer::from_arc(service.clone()))
        .add_service(SearchServiceServer::from_arc(service.clone()))
        .add_service(DocsServiceServer::from_arc(service.clone()))
        .add_service(
            ArtifactServiceServer::from_arc(service.clone())
                // 16 MiB upload payload + 64 KiB protobuf framing headroom.
                .max_decoding_message_size(
                    (akort_daemon_workspace::artifacts::MAX_FETCH_ARTIFACT_BYTES as usize)
                        + 64 * 1024,
                ),
        )
        .add_service(BrowserServiceServer::from_arc(service.clone()))
        .add_service(UpdateServiceServer::from_arc(service.clone()))
        .add_service(ScheduleServiceServer::from_arc(service.clone()))
        .add_service(DesktopServiceServer::from_arc(service.clone()))
        .add_service(ActivityServiceServer::from_arc(service.clone()))
        .add_service(mesh)
        .add_service(EventStreamServiceServer::from_arc(service))
}

/// `PeerMeshService` over the shared handler; served on every listener, gated per call by S3 policy.
pub fn mesh_router(
    service: Arc<server::AkortService>,
) -> akort_rpc::v1::peer_mesh_service_server::PeerMeshServiceServer<server::AkortService> {
    akort_rpc::v1::peer_mesh_service_server::PeerMeshServiceServer::from_arc(service)
}
