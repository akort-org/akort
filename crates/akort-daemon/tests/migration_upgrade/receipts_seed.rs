use akort_daemon::v1;
use prost::Message;

use crate::support::{
    AGENT_ROOT, AGENT_WORKER, DEVICE_A, DEVICE_B, ENV, MISSION_ID, PRINCIPAL_SHARED, PROJECT_ID,
    STUDIO,
};

pub(crate) fn legacy_entities() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    vec![
        (
            "routes",
            "route-env-upgrade-local",
            v1::ConnectionRoute {
                r#ref: Some(v1::Ref {
                    kind: "routes".into(),
                    id: "route-env-upgrade-local".into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                environment_id: ENV.into(),
                kind: Some(v1::ConnectionRouteKind::Local as i32),
                address: "loopback".into(),
                preferred: true,
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "environments",
            ENV,
            v1::Environment {
                r#ref: Some(v1::Ref {
                    kind: "environments".into(),
                    id: ENV.into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                name: "Upgrade Local".into(),
                route_ref: Some(v1::Ref {
                    kind: "routes".into(),
                    id: "route-env-upgrade-local".into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "environments",
            STUDIO,
            v1::Environment {
                r#ref: Some(v1::Ref {
                    kind: "environments".into(),
                    id: STUDIO.into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                name: "Studio".into(),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "projects",
            PROJECT_ID,
            v1::Project {
                r#ref: Some(v1::Ref {
                    kind: "projects".into(),
                    id: PROJECT_ID.into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                name: "atlas".into(),
                workspace_ref: Some(v1::Ref {
                    kind: "workspaces".into(),
                    id: "atlas".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "missions",
            MISSION_ID,
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "missions".into(),
                    id: MISSION_ID.into(),
                    revision: 2,
                    environment_id: ENV.into(),
                }),
                project_id: PROJECT_ID.into(),
                title: "Pre-upgrade mission".into(),
                root_id: AGENT_ROOT.into(),
                pause_phase: Some(v1::PausePhase::Live as i32),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "agents",
            AGENT_ROOT,
            v1::Agent {
                r#ref: Some(v1::Ref {
                    kind: "agents".into(),
                    id: AGENT_ROOT.into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                thread_id: "thread-root".into(),
                title: "Coordinator".into(),
                role_key: "root".into(),
                state: Some(v1::AgentState::Running as i32),
                execution_environment_id: ENV.into(),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "agents",
            AGENT_WORKER,
            v1::Agent {
                r#ref: Some(v1::Ref {
                    kind: "agents".into(),
                    id: AGENT_WORKER.into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                parent_id: Some(AGENT_ROOT.into()),
                thread_id: "thread-worker".into(),
                title: "Worker".into(),
                role_key: "implementer".into(),
                state: Some(v1::AgentState::Running as i32),
                execution_environment_id: ENV.into(),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "queue",
            "queue-000001",
            v1::QueueItem {
                r#ref: Some(v1::Ref {
                    kind: "queue".into(),
                    id: "queue-000001".into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                thread_id: "thread-root".into(),
                order_key: "q000000000001".into(),
                origin_device: "desktop-local".into(),
                text_preview: "msg-desktop".into(),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "handoffs",
            "handoff-mission-000001-2",
            v1::Handoff {
                r#ref: Some(v1::Ref {
                    kind: "handoffs".into(),
                    id: "handoff-mission-000001-2".into(),
                    revision: 2,
                    environment_id: ENV.into(),
                }),
                mission_id: MISSION_ID.into(),
                source_environment_id: ENV.into(),
                destination_environment_id: STUDIO.into(),
                handoff_fence: 2,
                state: Some(v1::HandoffState::Fenced as i32),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "devices",
            DEVICE_A,
            v1::Device {
                r#ref: Some(v1::Ref {
                    kind: "devices".into(),
                    id: DEVICE_A.into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                label: "Device A".into(),
                principal_id: PRINCIPAL_SHARED.into(),
                platform_key: "ios".into(),
                revoked: false,
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            "devices",
            DEVICE_B,
            v1::Device {
                r#ref: Some(v1::Ref {
                    kind: "devices".into(),
                    id: DEVICE_B.into(),
                    revision: 1,
                    environment_id: ENV.into(),
                }),
                label: "Device B".into(),
                principal_id: PRINCIPAL_SHARED.into(),
                platform_key: "android".into(),
                revoked: false,
                ..Default::default()
            }
            .encode_to_vec(),
        ),
    ]
}
