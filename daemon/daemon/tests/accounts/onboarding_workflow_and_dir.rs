// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end live-daemon tests for plain non-git folder import (`SourceKind::Dir`) and workflow `CreateMission`.

use std::fs;
use std::path::Path;

use akort_daemon_mission::mission::control::{applicable_stages, mission_interaction_mode};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::server::AkortService;
use akort_daemon_workspace::harness::workspace::{
    DIR_BINDING_KIND, WorkspaceResolver, resolve_mission_or_project_workspace,
};
use akort_proto::v1;
use akort_rpc::v1::mission_service_server::MissionService;

use crate::common::*;

fn canon(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn cmd_meta(expected_revision: u64) -> Option<v1::CommandMeta> {
    meta(local(), expected_revision)
}

fn project_meta(project_id: &str) -> Option<v1::CommandMeta> {
    meta(
        v1::Target {
            project_id: Some(project_id.to_owned()),
            ..local()
        },
        0,
    )
}

async fn list_stages(daemon: &std::sync::Arc<AkortDaemon>) -> Vec<v1::Stage> {
    AkortService::new(daemon.clone())
        .list_stages(owner_request(daemon, v1::ListStagesRequest::default()))
        .await
        .expect("list stages")
        .into_inner()
        .rows
}

#[tokio::test]
async fn plain_non_git_folder_import_binds_dir_resolves_workspace_and_undoes_cleanly() {
    let state_dir = TestDir::new("onboard-dir-state");
    let fx = TestDir::new("onboard-dir-fx");
    let daemon = open_plain(&state_dir, "env-local", clock());
    let plain_dir = fx.path().join("notes-workspace");
    fs::create_dir_all(&plain_dir).unwrap();
    fs::write(plain_dir.join("README.md"), "plain folder").unwrap();
    let plain = canon(&plain_dir);

    // Repo import still strictly requires `.git`.
    let repo_reject = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(0),
                source_ref: Some(v1::Ref {
                    kind: "repo".into(),
                    id: plain.clone(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("repo preview receipt");
    assert_rejected(&repo_reject, v1::IssueCode::InvalidArgument);

    // Regular file is rejected for `dir` import.
    let file_path = canon(&plain_dir.join("README.md"));
    let file_reject = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(0),
                source_ref: Some(v1::Ref {
                    kind: "dir".into(),
                    id: file_path,
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("file preview receipt");
    assert_rejected(&file_reject, v1::IssueCode::InvalidArgument);

    // Preview -> Stage -> Commit for plain non-git folder (`dir`).
    let preview = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(0),
                source_ref: Some(v1::Ref {
                    kind: "dir".into(),
                    id: plain.clone(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("dir preview");
    assert_accepted(&preview);
    let manifest_ref = preview.result.clone().expect("manifest ref");

    let items = AkortService::new(daemon.clone())
        .list_import_items(owner_request(
            &daemon,
            v1::ListImportItemsRequest {
                manifest_ref: Some(manifest_ref.clone()),
                ..Default::default()
            },
        ))
        .await
        .expect("list import items")
        .into_inner()
        .rows;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].workspace_root.as_deref(), Some(plain.as_str()));
    assert!(items[0].updated_at.as_ref().is_some_and(|t| t.seconds > 0));

    let stage = daemon
        .submit(
            &owner(),
            v1::StageImportRequest {
                meta: cmd_meta(manifest_ref.revision),
                manifest_ref: Some(manifest_ref.clone()),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: Vec::new(),
            },
        )
        .await
        .expect("stage dir");
    assert_accepted(&stage);
    let staged_ref = stage.result.clone().expect("staged ref");

    let commit = daemon
        .submit(
            &owner(),
            v1::CommitImportRequest {
                meta: cmd_meta(staged_ref.revision),
                manifest_ref: Some(staged_ref.clone()),
            },
        )
        .await
        .expect("commit dir");
    assert_accepted(&commit);
    let project_ref = commit.result.clone().expect("project ref");
    assert_eq!(project_ref.kind, "projects");

    // Verify stored project uses DIR_BINDING_KIND and WorkspaceResolver resolves cleanly to plain_dir.
    let project = daemon
        .read(|s| s.get::<v1::Project>(&project_ref.id).cloned())
        .expect("committed project");
    let ws_ref = project.workspace_ref.as_ref().expect("workspace_ref");
    assert_eq!(ws_ref.kind, DIR_BINDING_KIND);
    assert_eq!(ws_ref.id, plain);

    let resolver = WorkspaceResolver::default().with_state_dir(daemon.state_dir());
    let resolved = daemon
        .read(|s| {
            resolve_mission_or_project_workspace(
                s,
                None,
                Some(&resolver),
                Some(daemon.state_dir()),
                &project_ref.id,
                None,
            )
        })
        .expect("resolve dir workspace");
    assert_eq!(resolved.cwd, fs::canonicalize(&plain_dir).unwrap());

    // Duplicate preview detects already-bound plain directory.
    let dup_preview = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(0),
                source_ref: Some(v1::Ref {
                    kind: "dir".into(),
                    id: plain.clone(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("duplicate dir preview");
    assert_accepted(&dup_preview);
    let dup_items = AkortService::new(daemon.clone())
        .list_import_items(owner_request(
            &daemon,
            v1::ListImportItemsRequest {
                manifest_ref: dup_preview.result,
                ..Default::default()
            },
        ))
        .await
        .expect("list dup items")
        .into_inner()
        .rows;
    assert_eq!(
        dup_items[0].disposition,
        Some(v1::ImportItemDisposition::Duplicate as i32)
    );

    // RemoveImport undoes the committed dir project and unbinds project_repo_bindings cleanly.
    let remove = daemon
        .submit(
            &owner(),
            v1::RemoveImportRequest {
                meta: cmd_meta(commit.revision),
                copy_ref: Some(project_ref.clone()),
            },
        )
        .await
        .expect("remove dir import");
    assert_accepted(&remove);
    assert!(
        daemon
            .read(|s| s.get::<v1::Project>(&project_ref.id).cloned())
            .is_none()
    );
    assert_eq!(
        count(&daemon, "SELECT COUNT(*) FROM project_repo_bindings"),
        0
    );
    assert!(plain_dir.is_dir(), "source folder on disk stays untouched");
    daemon.shutdown();
}

#[tokio::test]
async fn create_mission_materializes_workflow_stages_and_persists_interaction_mode() {
    let state_dir = TestDir::new("onboard-wf-state");
    let fx = TestDir::new("onboard-wf-fx");
    let daemon = open_plain(&state_dir, "env-local", clock());
    let work_dir = fx.path().join("proj-a");
    fs::create_dir_all(&work_dir).unwrap();

    // Seed a real project via dir import.
    let p_prev = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(0),
                source_ref: Some(v1::Ref {
                    kind: "dir".into(),
                    id: canon(&work_dir),
                    ..Default::default()
                }),
            },
        )
        .await
        .unwrap();
    let mref = p_prev.result.unwrap();
    let p_stage = daemon
        .submit(
            &owner(),
            v1::StageImportRequest {
                meta: cmd_meta(mref.revision),
                manifest_ref: Some(mref),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
    let sref = p_stage.result.unwrap();
    let p_commit = daemon
        .submit(
            &owner(),
            v1::CommitImportRequest {
                meta: cmd_meta(sref.revision),
                manifest_ref: Some(sref),
            },
        )
        .await
        .unwrap();
    let project_id = p_commit.result.unwrap().id;

    // 1. Plan mode + workflow:research,build,verify
    let r_plan = daemon
        .submit(
            &owner(),
            v1::CreateMissionRequest {
                meta: project_meta(&project_id),
                title: Some("Ship onboarding redesign".into()),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "workflow:research,build,verify,build".into(),
                    revision: 1,
                    ..Default::default()
                }),
                runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                interaction_mode: Some(v1::InteractionMode::Plan as i32),
                worktree_policy: Some(v1::WorktreePolicy::SharedCheckout as i32),
                ..Default::default()
            },
        )
        .await
        .expect("create plan mission");
    assert_accepted(&r_plan);
    let plan_mid = r_plan.result.unwrap().id;
    let plan_mission = daemon
        .read(|s| s.get::<v1::Mission>(&plan_mid).cloned())
        .expect("plan mission");
    let root_id = plan_mission.root_id.clone();
    let root_stage_ref = plan_mission.stage_ref.clone().expect("stage_ref");
    assert_ne!(root_stage_ref.id, "guided");

    // Verify persisted MissionMeta.interaction_mode and mission_interaction_mode helper.
    assert_eq!(
        daemon.read(|s| s
            .internal
            .missions
            .get(&plan_mid)
            .and_then(|m| m.interaction_mode)),
        Some(v1::InteractionMode::Plan as i32)
    );
    assert_eq!(
        daemon.read(|s| mission_interaction_mode(s, &root_id)),
        Some(v1::InteractionMode::Plan)
    );

    // Verify ListStages and applicable_stages return root + 3 deduped children owned by root_id.
    let stages = list_stages(&daemon).await;
    assert_eq!(stages.len(), 4);
    assert_eq!(stages[0].r#ref.as_ref().unwrap().id, root_stage_ref.id);
    assert_eq!(stages[0].ordinal, 0);
    assert_eq!(stages[0].name, "Orchestration-first");
    assert_eq!(stages[0].parent_stage, None);
    assert_eq!(stages[0].owner.as_ref().unwrap().id, root_id);

    let child_names: Vec<(u64, &str)> = stages[1..]
        .iter()
        .map(|s| {
            assert_eq!(s.parent_stage.as_ref().unwrap().id, root_stage_ref.id);
            assert_eq!(s.owner.as_ref().unwrap().id, root_id);
            (s.ordinal, s.name.as_str())
        })
        .collect();
    assert_eq!(
        child_names,
        vec![(1, "Research"), (2, "Build"), (3, "Verify")]
    );

    let app = daemon.read(|s| applicable_stages(s, &root_id));
    assert_eq!(app.len(), 4);
    assert!(app.contains(&root_stage_ref.id));

    // 2. Default mode + workflow:build materializes Direct + Build.
    let r_direct = daemon
        .submit(
            &owner(),
            v1::CreateMissionRequest {
                meta: project_meta(&project_id),
                title: Some("Quick direct fix".into()),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "workflow:build".into(),
                    revision: 1,
                    ..Default::default()
                }),
                runtime_mode: Some(v1::RuntimeMode::FullAccess as i32),
                interaction_mode: Some(v1::InteractionMode::Default as i32),
                worktree_policy: Some(v1::WorktreePolicy::SharedCheckout as i32),
                ..Default::default()
            },
        )
        .await
        .expect("create direct mission");
    assert_accepted(&r_direct);
    let direct_mid = r_direct.result.unwrap().id;
    let direct_mission = daemon
        .read(|s| s.get::<v1::Mission>(&direct_mid).cloned())
        .expect("direct mission");
    let direct_root = direct_mission.root_id.clone();
    assert_eq!(
        daemon.read(|s| mission_interaction_mode(s, &direct_root)),
        Some(v1::InteractionMode::Default)
    );
    let all_stages = list_stages(&daemon).await;
    let direct_stages: Vec<(u64, String)> = all_stages
        .into_iter()
        .filter(|s| s.owner.as_ref().is_some_and(|o| o.id == direct_root))
        .map(|s| (s.ordinal, s.name))
        .collect();
    assert_eq!(
        direct_stages,
        vec![(0, "Direct".to_owned()), (1, "Build".to_owned())]
    );

    // 3. Malformed workflow spec fails closed.
    let bad_wf = daemon
        .submit(
            &owner(),
            v1::CreateMissionRequest {
                meta: project_meta(&project_id),
                title: Some("Bad workflow".into()),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "workflow:bad/slug".into(),
                    revision: 1,
                    ..Default::default()
                }),
                runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                interaction_mode: Some(v1::InteractionMode::Plan as i32),
                worktree_policy: Some(v1::WorktreePolicy::SharedCheckout as i32),
                ..Default::default()
            },
        )
        .await
        .expect("bad workflow receipt");
    assert_rejected(&bad_wf, v1::IssueCode::InvalidArgument);

    daemon.shutdown();
}

#[cfg(unix)]
#[test]
fn an_import_stages_only_logins_that_fit_the_strict_provider_schemas() {
    use std::os::unix::fs::MetadataExt;

    use akort_daemon_routing::routing::login_store::stage_login;

    let (state, user) = (
        TestDir::new("auth-schema-state"),
        TestDir::new("auth-schema-user"),
    );
    let (state, user) = (
        std::fs::canonicalize(state.path()).unwrap(),
        std::fs::canonicalize(user.path()).unwrap(),
    );
    let uid = std::fs::symlink_metadata(&state).unwrap().uid();
    let port = akort_daemon_harness::test_support::account_port();

    let cases: &[(&str, &[u8], bool)] = &[
        (
            "claude",
            br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-live"}}"#,
            true,
        ),
        (
            "claude",
            br#"{"claudeAiOauth":{"accessToken":null,"refreshToken":"rt-live"}}"#,
            true,
        ),
        ("claude", br#"{"accessToken":"tok-top"}"#, true),
        ("claude", br#"{"apiKey":"sk-ant-api03-live"}"#, true),
        ("codex", br#"{"OPENAI_API_KEY":"sk-live"}"#, true),
        (
            "codex",
            br#"{"OPENAI_API_KEY":null,"tokens":{"id_token":"id-live","access_token":"eyJ-live","refresh_token":"rt-live"}}"#,
            true,
        ),
        ("codex", br#"{"tokens":{"access_token":"eyJ-live"}}"#, false),
        (
            "codex",
            br#"{"tokens":{"id_token":"id-live","access_token":"eyJ-live"}}"#,
            false,
        ),
        ("codex", br#"{"tokens":{"refresh_token":"rt-live"}}"#, false),
        ("codex", br#"{"tokens":{"id_token":"id-live"}}"#, false),
        (
            "codex",
            br#"{"tokens":{"id_token":"id-live","access_token":"eyJ-live","refresh_token":"rt-live","access_token":""}}"#,
            false,
        ),
        ("claude", br#"{"hello":"world"}"#, false),
        ("claude", br#"{"claudeAiOauth":{}}"#, false),
        (
            "claude",
            br#"{"claudeAiOauth":{"accessToken":"   "}}"#,
            false,
        ),
        ("codex", br#"{"tokens":{"access_token":"   "}}"#, false),
        ("codex", br#"{"OPENAI_API_KEY":""}"#, false),
        ("codex", br#"[]"#, false),
        ("claude", br#"{"apiKey":"sk-1"} trailing"#, false),
        ("opencode", br#"{"apiKey":"sk-1"}"#, false),
        ("opencode", br#"{"openai":{"type":"api","key":"sk-1"}}"#, true),
    ];
    for (at, &(provider, body, expected_ok)) in cases.iter().enumerate() {
        let source = user.join(at.to_string());
        std::fs::create_dir(&source).unwrap();
        for name in [".credentials.json", "auth.json"] {
            std::fs::write(source.join(name), body).unwrap();
        }
        let staged = stage_login(&*port, &state, provider, &source, None, uid);
        assert_eq!(
            staged.is_ok(),
            expected_ok,
            "provider={provider} body={}",
            String::from_utf8_lossy(body)
        );
    }
}
