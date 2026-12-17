pub mod authz;
pub mod clock;
#[cfg_attr(not(unix), allow(dead_code))]
pub mod containment;
pub mod daemon;
#[cfg_attr(not(unix), allow(dead_code))]
pub mod docs;
pub mod error;
pub mod fixture;
pub mod handoff;
pub mod harness;
mod host;
pub mod maintenance;
pub mod mcp;
pub mod mesh;
pub mod mission;
pub mod paging;
pub mod plan_engine;
pub mod process;
pub mod remote;
pub mod scheduler;
pub mod server;
pub mod staging;
pub mod state;
pub mod storage;
pub mod stream;
pub mod telemetry;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub use akort_proto::v1;
pub use authz::ActorKind;
pub use daemon::{Actor, AkortDaemon, Command, DaemonConfig, PeerTransport};
pub use error::DaemonError;
pub use mission::{AgentRunner, DispatchAck, ReconcileOutcome};
#[cfg(unix)]
pub use server::serve_uds_with_shutdown;
pub use server::{serve, serve_with_shutdown};
pub use state::DaemonState;

pub type Io<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub fn router(daemon: Arc<AkortDaemon>) -> tonic::transport::server::Router {
    router_with(tonic::transport::Server::builder(), daemon)
}

/// [`router`] on a configured server builder (e.g. the mesh h2 keepalive).
pub fn router_with(
    mut builder: tonic::transport::Server,
    daemon: Arc<AkortDaemon>,
) -> tonic::transport::server::Router {
    use v1::artifact_service_server::ArtifactServiceServer;
    use v1::browser_service_server::BrowserServiceServer;
    use v1::docs_service_server::DocsServiceServer;
    use v1::environment_service_server::EnvironmentServiceServer;
    use v1::event_stream_service_server::EventStreamServiceServer;
    use v1::mission_service_server::MissionServiceServer;
    use v1::plan_service_server::PlanServiceServer;
    use v1::pr_service_server::PrServiceServer;
    use v1::routing_service_server::RoutingServiceServer;
    use v1::search_service_server::SearchServiceServer;
    use v1::tree_service_server::TreeServiceServer;

    let service = Arc::new(server::AkortService::new(daemon));
    let mesh = mesh_router(service.clone());
    builder
        .add_service(MissionServiceServer::from_arc(service.clone()))
        .add_service(TreeServiceServer::from_arc(service.clone()))
        .add_service(PlanServiceServer::from_arc(service.clone()))
        .add_service(PrServiceServer::from_arc(service.clone()))
        .add_service(RoutingServiceServer::from_arc(service.clone()))
        .add_service(EnvironmentServiceServer::from_arc(service.clone()))
        .add_service(SearchServiceServer::from_arc(service.clone()))
        .add_service(DocsServiceServer::from_arc(service.clone()))
        .add_service(ArtifactServiceServer::from_arc(service.clone()))
        .add_service(BrowserServiceServer::from_arc(service.clone()))
        .add_service(mesh)
        .add_service(EventStreamServiceServer::from_arc(service))
}

/// `PeerMeshService` over the shared handler; served on every listener, gated per call by S3 policy.
pub fn mesh_router(
    service: Arc<server::AkortService>,
) -> v1::peer_mesh_service_server::PeerMeshServiceServer<server::AkortService> {
    v1::peer_mesh_service_server::PeerMeshServiceServer::from_arc(service)
}
pub mod os_fd {
    #[cfg(unix)]
    pub use std::os::fd::{AsFd, OwnedFd};
    #[cfg(not(unix))]
    #[derive(Debug)]
    pub struct OwnedFd(std::convert::Infallible);
    #[cfg(not(unix))]
    pub trait AsFd {}
    #[cfg(not(unix))]
    impl AsFd for OwnedFd {}
    #[cfg(not(unix))]
    impl<T: AsFd + ?Sized> AsFd for &T {}
}
