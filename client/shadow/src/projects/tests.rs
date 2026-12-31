use crate::{ClientError, ShadowBackend, v1};

fn meta(project_id: &str, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(v1::Target {
            project_id: Some(project_id.to_owned()),
            ..Default::default()
        }),
        expected_revision,
        device_id: crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
    })
}

fn is_completed(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Completed as i32)
}

fn is_rejected(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
}

#[test]
fn memory_limits_round_trip_clear_refusals_and_owner_only() {
    let (backend, _controls) = ShadowBackend::atlas();
    let created = backend
        .shared
        .upsert_project(v1::UpsertProjectRequest {
            meta: meta("proj-mem", 0),
            name: "Memory".into(),
            workspace_ref: None,
            settings: Some(v1::ProjectSettings {
                memory_max_mib: 4096,
                memory_high_mib: 3072,
                ..Default::default()
            }),
        })
        .expect("upsert");
    assert!(is_completed(&created));

    let fetched = backend
        .shared
        .get_project(v1::GetProjectRequest {
            target: Some(v1::Target {
                project_id: Some("proj-mem".into()),
                ..Default::default()
            }),
        })
        .expect("get")
        .project
        .expect("project");
    let settings = fetched.settings.expect("settings");
    assert_eq!(
        (settings.memory_max_mib, settings.memory_high_mib),
        (4096, 3072)
    );

    for bad in [
        v1::UpdateProjectRequest {
            meta: meta("proj-mem", 1),
            memory_max_mib: Some(512),
            ..Default::default()
        },
        v1::UpdateProjectRequest {
            meta: meta("proj-mem", 1),
            memory_high_mib: Some(5000),
            ..Default::default()
        },
        v1::UpdateProjectRequest {
            meta: meta("proj-mem", 1),
            memory_max_mib: Some(0),
            memory_high_mib: Some(1024),
            ..Default::default()
        },
    ] {
        let receipt = backend.shared.update_project(bad).expect("receipt");
        assert!(is_rejected(&receipt));
    }

    for owner_only in [
        v1::UpdateProjectRequest {
            meta: meta("proj-mem", 1),
            memory_max_mib: Some(2048),
            ..Default::default()
        },
        v1::UpdateProjectRequest {
            meta: meta("proj-mem", 1),
            memory_high_mib: Some(1024),
            ..Default::default()
        },
    ] {
        let err =
            crate::with_caller_device("device-phone", || backend.shared.update_project(owner_only));
        assert!(matches!(err, Err(ClientError::Unauthorized(_))));
    }

    let cleared = backend
        .shared
        .update_project(v1::UpdateProjectRequest {
            meta: meta("proj-mem", 1),
            memory_max_mib: Some(0),
            ..Default::default()
        })
        .expect("clear");
    assert!(is_completed(&cleared));

    let after = backend
        .shared
        .get_project(v1::GetProjectRequest {
            target: Some(v1::Target {
                project_id: Some("proj-mem".into()),
                ..Default::default()
            }),
        })
        .expect("get")
        .project
        .expect("project")
        .settings
        .expect("settings");
    assert_eq!((after.memory_max_mib, after.memory_high_mib), (0, 0));

    let high_without_max = backend
        .shared
        .update_project(v1::UpdateProjectRequest {
            meta: meta("proj-mem", 2),
            memory_high_mib: Some(1024),
            ..Default::default()
        })
        .expect("receipt");
    assert!(is_rejected(&high_without_max));
}
