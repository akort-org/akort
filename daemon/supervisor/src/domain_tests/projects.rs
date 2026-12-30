use akort_daemon_mission::harness::workspace::DIR_BINDING_KIND;
use akort_daemon_workspace::docs::REPO_BINDING_KIND;
use akort_proto::v1;

use crate::daemon::DaemonConfig;
use crate::fsutil::strip_windows_verbatim;
use crate::projects::{
    WORKSPACE_REF_KIND, resolve_project_root_with_workspaces, update_project, upsert_project,
};
use crate::test_support::TempDir;

fn meta(project_id: Option<&str>, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: "req-1".into(),
        target: Some(v1::Target {
            project_id: project_id.map(str::to_owned),
            ..Default::default()
        }),
        expected_revision,
        device_id: "desktop-local".into(),
    })
}

#[tokio::test]
async fn upsert_refuses_import_only_bindings_and_blank_workspaces() {
    let state_dir = TempDir::new("proj-refuse");
    let daemon = crate::domain_tests::open(DaemonConfig::new(&state_dir.0)).unwrap();
    daemon
        .host(|tx| {
            for (device, kind, id) in [
                ("desktop-local", REPO_BINDING_KIND, "/repo"),
                ("device-phone", REPO_BINDING_KIND, "/repo"),
                ("desktop-local", DIR_BINDING_KIND, "/unadmitted"),
                ("device-phone", DIR_BINDING_KIND, "/unadmitted"),
                ("desktop-local", WORKSPACE_REF_KIND, ""),
                ("desktop-local", WORKSPACE_REF_KIND, "  "),
            ] {
                let mut command = meta(None, 0);
                command.as_mut().unwrap().device_id = device.into();
                let refused = upsert_project(
                    tx,
                    &v1::UpsertProjectRequest {
                        meta: command,
                        name: "Refused".into(),
                        workspace_ref: Some(v1::Ref {
                            kind: kind.into(),
                            id: id.into(),
                            ..Default::default()
                        }),
                        settings: None,
                    },
                    None,
                )
                .expect_err(kind);
                assert_eq!(
                    refused.code(),
                    Some(v1::IssueCode::InvalidArgument),
                    "{device} {kind} {id:?}"
                );
            }
            assert!(tx.rows::<v1::Project>().is_empty());
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn upsert_update_archive_and_root_resolution() {
    let state_dir = TempDir::new("proj-cmd");
    let alpha_dir = TempDir::new("proj-alpha-dir");
    let alpha = strip_windows_verbatim(&std::fs::canonicalize(&alpha_dir.0).unwrap());
    let alpha_str = alpha.to_string_lossy().into_owned();
    let state_root = state_dir.0.clone();
    let daemon = crate::domain_tests::open(DaemonConfig::new(&state_dir.0)).unwrap();
    daemon
        .host(move |tx| {
            let created = upsert_project(
                tx,
                &v1::UpsertProjectRequest {
                    meta: meta(Some("proj-alpha"), 0),
                    name: "Alpha".into(),
                    workspace_ref: None,
                    settings: Some(v1::ProjectSettings {
                        tracked_folders: vec![v1::TrackedFolder {
                            path: alpha_str.clone(),
                            name: String::new(),
                        }],
                        ..Default::default()
                    }),
                },
                None,
            )?;
            assert_eq!(created.revision, 1);
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", "m-1", 1)),
                project_id: "proj-alpha".into(),
                title: "Keep me".into(),
                ..Default::default()
            });
            let updated = update_project(
                tx,
                &v1::UpdateProjectRequest {
                    meta: meta(Some("proj-alpha"), 1),
                    archived: Some(true),
                    favicon_path: Some("favicon.svg".into()),
                    ..Default::default()
                },
                None,
            )?;
            assert_eq!(updated.revision, 2);
            assert!(tx.get::<v1::Mission>("m-1").is_some());
            let proj = tx.get::<v1::Project>("proj-alpha").unwrap();
            let folders = &proj.settings.as_ref().unwrap().tracked_folders;
            let paths: Vec<_> = folders.iter().map(|f| f.path.clone()).collect();
            assert_eq!(paths, vec![alpha_str.clone()]);
            assert_eq!(
                resolve_project_root_with_workspaces(
                    tx.state(),
                    Some(tx.sql()),
                    None,
                    &state_root,
                    "proj-alpha"
                ),
                Some(alpha.clone())
            );
            assert!(
                update_project(
                    tx,
                    &v1::UpdateProjectRequest {
                        meta: meta(Some("proj-alpha"), 1),
                        archived: Some(false),
                        ..Default::default()
                    },
                    None,
                )
                .is_err()
            );
            assert!(
                update_project(
                    tx,
                    &v1::UpdateProjectRequest {
                        meta: meta(Some("missing"), 0),
                        archived: Some(true),
                        ..Default::default()
                    },
                    None,
                )
                .is_err()
            );
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}
