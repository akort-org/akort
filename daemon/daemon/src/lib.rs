mod adapter_registry;
mod adopt_command;
pub mod artifacts;
pub mod authz;
mod bound;
pub mod browser;
mod cliproxy_refresh;
pub mod daemon;
pub mod design;
mod dispatch_gate;
pub mod docs;
mod docs_watch;
#[cfg(test)]
mod domain_tests;
mod effects;
pub mod fixture;
pub mod handoff;
pub mod harness;
mod host;
pub mod import;
mod internal;
pub mod ipc;
mod lane;
pub mod maintenance;
pub mod mcp;
pub mod mesh;
pub mod mission;
mod model_approval;
mod observers;
pub mod plan_engine;
mod pr_evidence;
mod pr_links;
mod pr_poller;
pub mod pr_sync;
mod preset_provenance;
pub mod process;
mod process_effects;
pub mod projects;
mod providers {
    pub(crate) use {akort_provider_types as types, akort_providers as core};
}
mod release_files;
pub mod remote;
mod restart_keys;
mod retention;
mod rotation_sink;
pub mod routing;
mod schedule_loop;
pub mod scheduled_tasks;
pub mod scheduler;
pub mod server;
mod spawn_admission;
pub mod staging;
pub mod storage;
pub mod stream;
pub mod telemetry;
mod turns;
mod update_check;
pub mod updater;
mod usage_record;
mod watchers;

use std::sync::Arc;

use akort_daemon_authz::{
    agent_tokens, mcp_config, mcp_error, review_binding, role_config, selection, waiver,
};
pub use akort_daemon_containment::containment;
use akort_daemon_containment::exec_path;
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_kernel::test_support;
#[cfg(test)]
use akort_daemon_kernel::transcript_work;
pub use akort_daemon_kernel::{Io, failpoint, failpoint_async};
pub use akort_daemon_kernel::{clock, error, file_lock, paging, state, transcript};
use akort_daemon_kernel::{
    event_scope, fsutil, identity, import_scope, ledger, net, outbox, pipelining, secret_ref,
    session, tokens, usage,
};
use akort_daemon_routing::{capacity, families};
pub use akort_proto::v1;
pub use authz::ActorKind;
pub use daemon::{Actor, AkortDaemon, Command, DaemonConfig, PeerTransport};
pub use error::DaemonError;
pub use mission::{AgentRunner, DispatchAck, ReconcileOutcome};
#[cfg(unix)]
pub use server::serve_uds_with_shutdown;
pub use server::{serve, serve_with_shutdown};
pub use state::DaemonState;

/// The test [`mesh::lane_process::test_launcher`] re-enters this crate's test binary through.
#[cfg(all(test, target_os = "linux"))]
const SHIM_ENTRY: &str = "mesh::lane_process::tests::shim_entry";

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
    use v1::project_service_server::ProjectServiceServer;
    use v1::routing_service_server::RoutingServiceServer;
    use v1::schedule_service_server::ScheduleServiceServer;
    use v1::search_service_server::SearchServiceServer;
    use v1::tree_service_server::TreeServiceServer;
    use v1::update_service_server::UpdateServiceServer;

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
                    (artifacts::MAX_FETCH_ARTIFACT_BYTES as usize) + 64 * 1024,
                ),
        )
        .add_service(BrowserServiceServer::from_arc(service.clone()))
        .add_service(UpdateServiceServer::from_arc(service.clone()))
        .add_service(ScheduleServiceServer::from_arc(service.clone()))
        .add_service(mesh)
        .add_service(EventStreamServiceServer::from_arc(service))
}

/// `PeerMeshService` over the shared handler; served on every listener, gated per call by S3 policy.
pub fn mesh_router(
    service: Arc<server::AkortService>,
) -> v1::peer_mesh_service_server::PeerMeshServiceServer<server::AkortService> {
    v1::peer_mesh_service_server::PeerMeshServiceServer::from_arc(service)
}
