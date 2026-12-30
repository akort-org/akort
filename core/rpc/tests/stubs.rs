// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use akort_proto::{FILE_DESCRIPTOR_SET, PACKAGE};
use akort_rpc::v1;
use prost::Message;
use prost_types::FileDescriptorSet;

macro_rules! service_stubs {
    ($($client:ident :: $client_ty:ident, $server:ident :: $server_ty:ident :: $service_trait:ident;)*) => {
        $(
            #[allow(dead_code)]
            fn $client(channel: tonic::transport::Channel) -> v1::$client::$client_ty<tonic::transport::Channel> {
                v1::$client::$client_ty::new(channel)
            }

            #[allow(dead_code)]
            fn $server<S: v1::$server::$service_trait>(service: S) -> v1::$server::$server_ty<S> {
                v1::$server::$server_ty::new(service)
            }
        )*

        const SERVICE_NAMES: &[&str] = &[$(v1::$server::SERVICE_NAME),*];
    };
}

service_stubs! {
    project_service_client::ProjectServiceClient, project_service_server::ProjectServiceServer::ProjectService;
    mission_service_client::MissionServiceClient, mission_service_server::MissionServiceServer::MissionService;
    tree_service_client::TreeServiceClient, tree_service_server::TreeServiceServer::TreeService;
    plan_service_client::PlanServiceClient, plan_service_server::PlanServiceServer::PlanService;
    pr_service_client::PrServiceClient, pr_service_server::PrServiceServer::PrService;
    routing_service_client::RoutingServiceClient, routing_service_server::RoutingServiceServer::RoutingService;
    environment_service_client::EnvironmentServiceClient, environment_service_server::EnvironmentServiceServer::EnvironmentService;
    search_service_client::SearchServiceClient, search_service_server::SearchServiceServer::SearchService;
    event_stream_service_client::EventStreamServiceClient, event_stream_service_server::EventStreamServiceServer::EventStreamService;
    peer_mesh_service_client::PeerMeshServiceClient, peer_mesh_service_server::PeerMeshServiceServer::PeerMeshService;
    artifact_service_client::ArtifactServiceClient, artifact_service_server::ArtifactServiceServer::ArtifactService;
    browser_service_client::BrowserServiceClient, browser_service_server::BrowserServiceServer::BrowserService;
    update_service_client::UpdateServiceClient, update_service_server::UpdateServiceServer::UpdateService;
    schedule_service_client::ScheduleServiceClient, schedule_service_server::ScheduleServiceServer::ScheduleService;
    docs_service_client::DocsServiceClient, docs_service_server::DocsServiceServer::DocsService;
    desktop_service_client::DesktopServiceClient, desktop_service_server::DesktopServiceServer::DesktopService;
    activity_service_client::ActivityServiceClient, activity_service_server::ActivityServiceServer::ActivityService;
}

#[test]
fn every_service_in_the_descriptor_has_a_client_and_a_server() {
    let set = FileDescriptorSet::decode(FILE_DESCRIPTOR_SET).unwrap();
    let described: BTreeSet<String> = set
        .file
        .iter()
        .filter(|file| file.package() == PACKAGE)
        .flat_map(|file| &file.service)
        .map(|service| format!("{PACKAGE}.{}", service.name()))
        .collect();
    let generated: BTreeSet<String> = SERVICE_NAMES.iter().map(|&name| name.to_owned()).collect();
    assert_eq!(
        generated.len(),
        SERVICE_NAMES.len(),
        "a service is listed twice"
    );
    assert_eq!(generated, described);
}
