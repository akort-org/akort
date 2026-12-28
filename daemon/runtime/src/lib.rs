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
mod host;
#[doc(hidden)]
pub mod internal;
pub mod mesh_rpc;
pub mod plan_engine;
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

// Paths that moved files still name: modules of lower crates, plus their items in `bound`.
mod artifacts {
    pub(crate) use crate::bound::artifacts::fetch_artifact_with_verify_config;
    pub(crate) use akort_daemon_workspace::artifacts::*;
}
mod authz {
    pub(crate) use akort_daemon_authz::authz::*;
    pub(crate) mod cross_read {
        pub(crate) use crate::bound::transcripts::read_transcript_page_for_window;
        pub(crate) use akort_daemon_authz::authz::cross_read::*;
    }
}
mod harness {
    #[cfg(test)]
    pub(crate) use crate::bound::harness::read_role_config;
    pub(crate) use akort_daemon_mission::dispatch_gate as hibernation;
    pub(crate) use akort_daemon_mission::harness::*;
    pub(crate) mod pool {
        pub(crate) use akort_daemon_kernel::redact::redact_bearers;
        pub(crate) use akort_daemon_kernel::session::SessionKey;
    }
}
mod import {
    pub(crate) use crate::bound::import::{admit_commit, admit_preview, admit_stage};
    pub(crate) use akort_daemon_import::import::*;
}
mod ipc {
    pub(crate) use crate::bound::bridge_token::admit_mint_bridge_token;
    #[cfg(unix)]
    pub use akort_daemon_kernel::ipc::bind_uds;
    pub(crate) use akort_daemon_kernel::ipc::*;
    pub use akort_daemon_kernel::ipc::{LOCK_FILE, SESSION_TOKEN_FILE, UNIX_SOCKET_FILE};
}
mod maintenance {
    pub(crate) use crate::daemon::config::DEFAULT_MAINTENANCE_INTERVAL;
}
mod mcp {
    pub(crate) use akort_daemon_authz::mcp::catalog;
    #[cfg(test)]
    pub(crate) mod auth {
        pub(crate) use akort_daemon_authz::agent_tokens::next_pin_generation;
    }
}
mod mission {
    pub(crate) use crate::bound::mission::admit_create_mission;
    pub(crate) use akort_daemon_mission::mission::*;
    pub(crate) use akort_daemon_plan_engine::pr_links::{link_pr, unlink_pr, withdraw_merge};
    pub(crate) mod title {
        pub(crate) use crate::bound::title::{
            admit_regenerate_mission_title, recover_pending_auto_titles, send_auto_title_settled,
        };
        pub(crate) use akort_daemon_mission::mission::title::*;
    }
}
mod pr_sync {
    pub(crate) use crate::bound::forge_outbox::{
        drain_default_github_outbox, drain_forge_outbox, has_active_poller,
    };
    pub(crate) use akort_daemon_plan_engine::pr_sync::*;
}
mod projects {
    pub(crate) use crate::bound::projects::{admit_update_project, admit_upsert_project};
    pub(crate) use akort_daemon_workspace::projects::*;
}
mod remote {
    pub(crate) use crate::bound::remote::deliver_peer_message;
    pub(crate) use akort_daemon_mission::remote::*;
}
mod updater {
    pub(crate) use akort_daemon_updater::updater::*;
    pub(crate) mod control {
        pub(crate) use crate::bound::update_status::{
            dispatch_pending_activation, get_update_status,
        };
        pub(crate) use crate::bound::updates::{
            admit_apply_update, admit_cancel_update, admit_check_for_update,
            admit_set_update_policy, admit_stage_update,
        };
        pub(crate) use akort_daemon_updater::updater::control::*;
    }
}

pub fn router(daemon: Arc<AkortDaemon>) -> tonic::transport::server::Router {
    router_with(tonic::transport::Server::builder(), daemon)
}

/// [`router`] on a configured server builder (e.g. the mesh h2 keepalive).
pub fn router_with(
    mut builder: tonic::transport::Server,
    daemon: Arc<AkortDaemon>,
) -> tonic::transport::server::Router {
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
                    (artifacts::MAX_FETCH_ARTIFACT_BYTES as usize) + 64 * 1024,
                ),
        )
        .add_service(BrowserServiceServer::from_arc(service.clone()))
        .add_service(UpdateServiceServer::from_arc(service.clone()))
        .add_service(ScheduleServiceServer::from_arc(service.clone()))
        .add_service(DesktopServiceServer::from_arc(service.clone()))
        .add_service(mesh)
        .add_service(EventStreamServiceServer::from_arc(service))
}

/// `PeerMeshService` over the shared handler; served on every listener, gated per call by S3 policy.
pub fn mesh_router(
    service: Arc<server::AkortService>,
) -> akort_rpc::v1::peer_mesh_service_server::PeerMeshServiceServer<server::AkortService> {
    akort_rpc::v1::peer_mesh_service_server::PeerMeshServiceServer::from_arc(service)
}
