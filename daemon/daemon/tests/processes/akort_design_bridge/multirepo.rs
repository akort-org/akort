use super::*;

#[tokio::test]
async fn tracked_folder_only_project_renders_workspace_preview() {
    let env = setup_mock("akd-tracked-only");
    let ws = TestDir::new("akd-tracked-ws");
    let ws_canon = fs::canonicalize(ws.path()).expect("canon");
    fs::create_dir_all(ws_canon.join("screens")).expect("mkdir");
    fs::write(
        ws_canon.join("screens/home.akdesign"),
        "frame Tracked { size: 320x240 }\n",
    )
    .expect("write");

    let ws_str = ws_canon.to_string_lossy().into_owned();
    env.daemon
        .host(move |tx| {
            let pid = "proj-tracked-only".to_owned();
            let mid = "mission-tracked-only".to_owned();
            let aid = "agent-tracked-only".to_owned();
            let settings = v1::ProjectSettings {
                tracked_folders: vec![v1::TrackedFolder {
                    path: ws_str,
                    name: "main".into(),
                }],
                ..Default::default()
            };
            akort_daemon::projects::write_project_settings(tx.sql, &pid, &settings, tx.now)
                .expect("write project settings");
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", &pid, 1)),
                name: pid.clone(),
                workspace_ref: None,
                created_at: None,
                settings: Some(settings),
            });
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", &mid, 1)),
                project_id: pid,
                title: mid.clone(),
                ..Default::default()
            });
            tx.internal().missions.insert(
                mid.clone(),
                akort_daemon::state::MissionMeta {
                    owner_epoch: 1,
                    ..Default::default()
                },
            );
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &aid, 1)),
                role_key: "implementer".into(),
                ..Default::default()
            });
            tx.internal().agents.insert(
                aid,
                akort_daemon::state::AgentMeta {
                    mission_id: mid,
                    ..Default::default()
                },
            );
            Ok(())
        })
        .await
        .expect("host")
        .expect("commit");

    let src = || Source::WorkspacePath("screens/home.akdesign".into());
    let owner_resp = render(&env.svc, &env.daemon, "proj-tracked-only", src(), "", "")
        .await
        .expect("owner tracked-only render");
    assert!(owner_resp.unavailable_reason.is_empty(), "{owner_resp:?}");
    assert_eq!(
        fetch_png(
            &env.svc,
            &env.daemon,
            &owner_resp.png_artifact_id,
            &owner_resp.png_sha256,
        )
        .await,
        env.png
    );

    let agent = mint_agent(&env.daemon, "agent-tracked-only", "mission-tracked-only").await;
    let agent_resp = agent
        .render(&env.svc, local(), "", src())
        .await
        .expect("agent tracked-only render");
    assert!(agent_resp.unavailable_reason.is_empty(), "{agent_resp:?}");
    shutdown(env.daemon);
}

#[tokio::test]
async fn mission_selected_repo_overrides_legacy_binding_for_preview() {
    let env = setup_mock("akd-mission-repo");
    let legacy_ws = TestDir::new("akd-legacy-ws");
    let selected_ws = TestDir::new("akd-selected-ws");
    let legacy_canon = fs::canonicalize(legacy_ws.path()).expect("canon legacy");
    let selected_canon = fs::canonicalize(selected_ws.path()).expect("canon selected");
    fs::write(
        legacy_canon.join("legacy_only.akdesign"),
        "frame LegacyOnly { size: 320x240 }\n",
    )
    .expect("legacy only");
    fs::write(
        selected_canon.join("selected_only.akdesign"),
        "frame SelectedOnly { size: 640x480 }\n",
    )
    .expect("selected only");
    fs::write(
        legacy_canon.join("shared.akdesign"),
        "frame LegacyShared { size: 320x240 }\n",
    )
    .expect("legacy shared");
    fs::write(
        selected_canon.join("shared.akdesign"),
        "frame SelectedShared { size: 640x480 }\n",
    )
    .expect("selected shared");

    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, &legacy_canon).await;
    let legacy_str = legacy_canon.to_string_lossy().into_owned();
    let selected_str = selected_canon.to_string_lossy().into_owned();
    env.daemon
        .host(move |tx| {
            let settings = v1::ProjectSettings {
                tracked_folders: vec![
                    v1::TrackedFolder {
                        path: legacy_str,
                        name: "legacy".into(),
                    },
                    v1::TrackedFolder {
                        path: selected_str.clone(),
                        name: "selected".into(),
                    },
                ],
                ..Default::default()
            };
            akort_daemon::projects::write_project_settings(
                tx.sql,
                ids::PROJECT_ATLAS,
                &settings,
                tx.now,
            )
            .expect("write tracked folders");
            let mut project = tx
                .get::<v1::Project>(ids::PROJECT_ATLAS)
                .cloned()
                .expect("atlas project");
            project.settings = Some(settings);
            tx.put(project);
            tx.internal()
                .missions
                .get_mut(ids::MISSION_LIVE)
                .expect("mission meta")
                .target_folders = vec![selected_str.clone()];
            let mut mission = tx
                .get::<v1::Mission>(ids::MISSION_LIVE)
                .cloned()
                .expect("live mission");
            mission.target_folders = vec![selected_str];
            tx.put(mission);
            Ok(())
        })
        .await
        .expect("host")
        .expect("commit");

    let agent = mint_agent(&env.daemon, ids::AGENT_EVENTS, ids::MISSION_LIVE).await;
    let ok = agent
        .render(
            &env.svc,
            local(),
            "",
            Source::WorkspacePath("selected_only.akdesign".into()),
        )
        .await
        .expect("agent renders from mission selected repo");
    assert!(ok.unavailable_reason.is_empty(), "{ok:?}");

    let missing_legacy = agent
        .render(
            &env.svc,
            local(),
            "",
            Source::WorkspacePath("legacy_only.akdesign".into()),
        )
        .await
        .expect_err("mission must not read from legacy binding");
    assert_eq!(missing_legacy.code(), Code::NotFound, "{missing_legacy}");

    let owner_mission_selected = render_req(
        &env.svc,
        owner_request(
            &env.daemon,
            v1::RenderDesignPreviewRequest {
                target: Some(v1::Target {
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    ..local()
                }),
                project_id: ids::PROJECT_ATLAS.into(),
                source: Some(Source::WorkspacePath("selected_only.akdesign".into())),
                scale: 1.5,
                max_edge: 1024,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("owner mission renders from selected repo");
    assert!(
        owner_mission_selected.unavailable_reason.is_empty(),
        "{owner_mission_selected:?}"
    );

    let owner_legacy_shared = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("shared.akdesign".into()),
        "",
        "",
    )
    .await
    .expect("owner legacy shared");
    let owner_mission_shared = render_req(
        &env.svc,
        owner_request(
            &env.daemon,
            v1::RenderDesignPreviewRequest {
                target: Some(v1::Target {
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    ..local()
                }),
                project_id: ids::PROJECT_ATLAS.into(),
                source: Some(Source::WorkspacePath("shared.akdesign".into())),
                scale: 1.5,
                max_edge: 1024,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("owner mission shared");
    assert_ne!(
        owner_legacy_shared.content_sha256,
        owner_mission_shared.content_sha256
    );
    shutdown(env.daemon);
}
