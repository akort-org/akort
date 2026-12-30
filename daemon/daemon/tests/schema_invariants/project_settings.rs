use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;

use super::support::ENV;
use crate::common::*;

#[tokio::test]
async fn project_settings_sqlite_failure_rolls_back_entities_and_tables() {
    let dir = TestDir::new("project-settings-tx-rollback");
    let work = TestDir::new("project-settings-tx-work");
    let base = akort_daemon_kernel::fsutil::strip_windows_verbatim(
        &std::fs::canonicalize(work.path()).unwrap(),
    );
    let (repo_a, repo_b) = (base.join("repo-a"), base.join("repo-b"));
    std::fs::create_dir(&repo_a).unwrap();
    std::fs::create_dir(&repo_b).unwrap();
    let repo_a_str = repo_a.to_string_lossy().into_owned();
    let repo_b_str = repo_b.to_string_lossy().into_owned();

    let daemon = open_plain(&dir, ENV, clock());
    let target = |pid: &str| v1::Target {
        environment_id: ENV.into(),
        project_id: Some(pid.into()),
        ..Default::default()
    };
    let created = daemon
        .submit(
            &Actor::owner(),
            v1::UpsertProjectRequest {
                meta: meta(target("proj-rb-1"), 0),
                name: "Before".into(),
                workspace_ref: None,
                settings: Some(v1::ProjectSettings {
                    tracked_folders: vec![v1::TrackedFolder {
                        path: repo_a_str.clone(),
                        name: "A".into(),
                    }],
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("initial upsert");
    assert_accepted(&created);

    daemon
        .host(|tx| {
            tx.sql()
                .execute_batch(
                    "CREATE TRIGGER fail_project_tracked_folders BEFORE INSERT ON project_tracked_folders
                     BEGIN SELECT RAISE(ABORT, 'injected tracked folder failure'); END;",
                )
                .unwrap();
            Ok(())
        })
        .await
        .expect("host trigger")
        .expect("ok");

    let failed_insert = daemon
        .submit(
            &Actor::owner(),
            v1::UpsertProjectRequest {
                meta: meta(target("proj-rb-new"), 0),
                name: "Should Roll Back".into(),
                workspace_ref: None,
                settings: Some(v1::ProjectSettings {
                    tracked_folders: vec![v1::TrackedFolder {
                        path: repo_b_str.clone(),
                        name: "B".into(),
                    }],
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("rejected insert");
    assert_rejected(&failed_insert, v1::IssueCode::Unsupported);
    assert!(daemon.read(|s| s.get::<v1::Project>("proj-rb-new").is_none()));
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM entities WHERE kind = 'projects' AND id = 'proj-rb-new'"
        ),
        0
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM project_settings WHERE project_id = 'proj-rb-new'"
        ),
        0
    );

    let failed_update = daemon
        .submit(
            &Actor::owner(),
            v1::UpdateProjectRequest {
                meta: meta(target("proj-rb-1"), created.revision),
                name: Some("Mutated".into()),
                archived: Some(true),
                set_tracked_folders: true,
                tracked_folders: vec![v1::TrackedFolder {
                    path: repo_b_str,
                    name: "B".into(),
                }],
                ..Default::default()
            },
        )
        .await
        .expect("rejected update");
    assert_rejected(&failed_update, v1::IssueCode::Unsupported);

    daemon.read(|s| {
        let p = s.get::<v1::Project>("proj-rb-1").unwrap();
        assert_eq!(p.name, "Before");
        assert_eq!(p.r#ref.as_ref().unwrap().revision, 1);
        let settings = p.settings.as_ref().unwrap();
        assert!(!settings.archived);
        assert_eq!(settings.tracked_folders.len(), 1);
        assert_eq!(settings.tracked_folders[0].path, repo_a_str);
    });
    let sql_settings = daemon
        .query_ledger(|conn| {
            Ok(akort_daemon_workspace::projects::read_project_settings(
                conn,
                "proj-rb-1",
            )?)
        })
        .await
        .expect("query settings")
        .expect("settings exist");
    assert!(!sql_settings.archived);
    assert_eq!(sql_settings.tracked_folders.len(), 1);
    assert_eq!(sql_settings.tracked_folders[0].path, repo_a_str);
    shutdown(daemon);

    let reopened = open_plain(&dir, ENV, clock());
    reopened.read(|s| {
        assert!(s.get::<v1::Project>("proj-rb-new").is_none());
        let p = s.get::<v1::Project>("proj-rb-1").unwrap();
        assert_eq!(p.name, "Before");
        assert_eq!(
            p.settings.as_ref().unwrap().tracked_folders[0].path,
            repo_a_str
        );
    });
    shutdown(reopened);
}
