use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, StoreSnapshot, connect, v1};
use akort_gpui::RootView;
use akort_gpui::session::{
    DesktopSession, ManagementView::Onboarding as Onb, OnboardingBatchPhase as Phase,
    OnboardingStep as Step, WorkspaceImportOp as Op, bootstrap_store,
};
use akort_gpui::views::import_wizard::*;
use akort_gpui::views::onboarding::*;
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};

type Rt = Arc<tokio::runtime::Runtime>;

fn build_shadow_root(
    cx: &mut TestAppContext,
) -> (Rt, AkortStore, Entity<DesktopSession>, VisualTestContext) {
    reset_onboarding_ui_state();
    reset_import_wizard_ui_state();
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let scope = DeviceScope {
        environment_id: ENV_LOCAL.into(),
        principal_id: "owner-test".into(),
        device_id: "desktop-local".into(),
    };
    let (store, shadow, mid) = rt.block_on(async {
        let conn = connect(BackendMode::Shadow).await.unwrap();
        let store = AkortStore::new(conn.client.clone(), scope);
        let mid = bootstrap_store(&store).await.unwrap();
        (store, conn.shadow.clone().unwrap(), mid)
    });
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            Some(shadow),
            "Shadow",
            mid,
            false,
            cx,
        )
    });
    let (_root, vcx) = cx.add_window_view(|w, cx| RootView::new(session.clone(), w, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (rt, store, session, vcx)
}

fn pump_until_settled(
    rt: &Rt,
    store: &AkortStore,
    vcx: &mut VisualTestContext,
    pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
) {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), store.wait_for(pred))
            .await
            .expect("store snapshot timeout")
            .unwrap();
    });
    for _ in 0..24 {
        vcx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
    }
    vcx.run_until_parked();
}

fn pump_session_until(
    rt: &Rt,
    session: &Entity<DesktopSession>,
    vcx: &mut VisualTestContext,
    pred: impl Fn(&DesktopSession) -> bool,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        vcx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
        if session.read_with(vcx, |s, _| pred(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for session predicate");
}

fn mk_local_source(env_id: &str, key: &str, slug: &str, priority: u32) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".to_owned(),
            id: format!("{key}-{slug}"),
            revision: 1,
            environment_id: env_id.to_owned(),
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: key.to_owned(),
        label: slug.to_owned(),
        priority,
        enabled: true,
        upstream_identity: format!("local:{key}:{slug}"),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        generation: 1,
        ..Default::default()
    }
}

#[gpui::test]
fn renders_all_four_onboarding_stems_and_imports_across_desktop_and_portrait(
    cx: &mut TestAppContext,
) {
    let (_rt, _store, session, mut vcx) = build_shadow_root(cx);
    let stems = [
        ("w2-onboarding-connect", Some(Onb(Step::Connect)), false),
        ("w2-onboarding-project", Some(Onb(Step::Project)), false),
        ("w2-onboarding-stages", Some(Onb(Step::Stages)), false),
        ("w2-onboarding-launch", Some(Onb(Step::Launch)), false),
        ("imports", None, true),
    ];
    for (stem, expected_mgmt, modal) in stems {
        session.update(&mut vcx, |s, cx| {
            s.apply_initial_view(stem).expect("known view stem");
            cx.notify();
        });
        for sz in [size(px(1440.0), px(900.0)), size(px(640.0), px(860.0))] {
            vcx.simulate_resize(sz);
            vcx.run_until_parked();
        }
        session.read_with(&vcx, |s, _| {
            assert_eq!(s.active_management, expected_mgmt, "stem `{stem}`");
            assert_eq!(s.import_modal_open, modal, "stem `{stem}`");
        });
    }
}

#[gpui::test]
fn step_01_filtering_validation_batch_and_failure_blocks_advance(cx: &mut TestAppContext) {
    let (rt, store, session, mut vcx) = build_shadow_root(cx);
    session.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-onboarding-connect").unwrap();
        cx.notify();
    });
    vcx.run_until_parked();

    session.read_with(&vcx, |s, _| {
        let sum = onboarding_provider_summary(s);
        assert_eq!(
            (
                sum.total_providers,
                sum.detected_providers,
                sum.other_providers
            ),
            (14, 6, 8)
        );
        assert_eq!((sum.checked_providers, sum.named_accounts), (5, 6));
        set_provider_filter(ProviderFilter::Detected);
        assert_eq!(filtered_provider_ids(s).len(), 6);
        set_provider_filter(ProviderFilter::Other);
        assert_eq!(filtered_provider_ids(s).len(), 8);
        set_provider_filter(ProviderFilter::All);
        set_provider_search_query("bedrock");
        assert_eq!(filtered_provider_ids(s), vec!["bedrock".to_owned()]);
        set_provider_search_query("");

        let (_, added) = add_named_sub_for_provider(s, "codex", Some("team-eu")).unwrap();
        assert_eq!(added, "team-eu");
        for bad in ["../etc", "UPPER", "con", "has space", "-leading", ""] {
            assert!(set_named_sub_slug(s, "codex", 1, bad).is_err());
            assert!(validate_selected_onboarding_accounts(s).is_err());
        }
        assert!(set_named_sub_slug(s, "codex", 1, "team_eu").is_ok());
        assert_eq!(validate_selected_onboarding_accounts(s).unwrap(), 7);
        assert!(!toggle_provider_checked(s, "cursor"));
        assert_eq!(onboarding_provider_summary(s).checked_providers, 5);
        assert!(!toggle_provider_checked(s, "opencode"));
        assert!(toggle_provider_checked(s, "opencode"));
        assert!(validate_custom_v1_url("ftp://bad").is_err());
        assert!(validate_custom_v1_url("https://user:pass@host/v1").is_err());
        assert!(add_custom_v1_provider(s, "../bad", "http://127.0.0.1:8080/v1").is_err());
        let cid = add_custom_v1_provider(s, "vllm-box", "http://127.0.0.1:8080/v1").unwrap();
        assert_eq!(cid, "local_v1-vllm-box");
        assert_eq!(onboarding_provider_summary(s).named_accounts, 8);
    });

    // Mixed-success / failed account batch stays on Step 01 and records errors.
    let env_id = store.snapshot().environment_id.clone();
    session.update(&mut vcx, |s, cx| {
        let items = vec![
            (
                "Codex/ok".into(),
                mk_local_source(&env_id, "codex", "probeok", 98),
                None,
            ),
            (
                "OpenCode/bad".into(),
                mk_local_source(&env_id, "opencode", "bad", 99),
                Some("/tmp/nope".into()),
            ),
        ];
        s.add_named_account_sources_batch(items, Some(Step::Project), cx);
    });
    pump_session_until(&rt, &session, &mut vcx, |s| {
        s.onboarding_accounts_batch.phase == Phase::Failed
    });
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(Onb(Step::Connect)));
        let b = &s.onboarding_accounts_batch;
        assert_eq!((b.succeeded, b.failed, !b.errors.is_empty()), (1, 1, true));
    });

    // Valid batch advances to Step 02 after receipts complete, and second pass is 0.
    let dispatched = session.update(&mut vcx, |s, cx| {
        import_selected_onboarding_accounts_with_advance(s, Some(Step::Project), cx).unwrap()
    });
    assert!(dispatched >= 8);
    pump_session_until(&rt, &session, &mut vcx, |s| {
        s.onboarding_accounts_batch.phase == Phase::Succeeded
    });
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(Onb(Step::Project)))
    });
    let snap = store.snapshot();
    let expected = "claude-personal,claude-work,antigravity-primary,codex-personal,codex-team_eu,opencode-default-cli,local_v1-local-gpu,local_v1-vllm-box";
    for id in expected.split(',') {
        assert!(snap.account_sources.contains_key(id), "missing `{id}`");
    }
    assert_eq!(
        session.update(&mut vcx, |s, cx| import_selected_onboarding_accounts(s, cx)
            .unwrap()),
        0
    );
}

#[gpui::test]
fn step_02_staged_restage_local_repo_legacy_join_and_batch_advance(cx: &mut TestAppContext) {
    let (rt, store, session, mut vcx) = build_shadow_root(cx);
    session.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-onboarding-project").unwrap();
        s.refresh_imports(cx);
        cx.notify();
    });
    pump_until_settled(&rt, &store, &mut vcx, |s| !s.import_manifests.is_empty());
    session.update(&mut vcx, |s, cx| {
        let refs: Vec<_> = s
            .import_manifests()
            .into_iter()
            .filter_map(|m| m.r#ref.clone())
            .collect();
        for r in refs {
            s.refresh_import_items(r, cx);
        }
    });
    pump_until_settled(&rt, &store, &mut vcx, |s| {
        ["imp-shadow-t3", "imp-shadow-claude", "imp-shadow-codex"]
            .iter()
            .all(|mid| s.import_items.values().any(|i| i.manifest_id == *mid))
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        let sum = workspace_picker_summary(s);
        assert_eq!(
            (
                sum.total_discovered,
                sum.active_count,
                sum.older_count,
                sum.stale_count
            ),
            (11, 6, 3, 2)
        );
    });

    // Legacy thread lacking `workspace_root` joins onto its project's root via `project_key`.
    let legacy_id = session.update(&mut vcx, |s, _| {
        let mut snap = (*s.snapshot).clone();
        let id = snap
            .import_items
            .iter()
            .find(|(_, i)| {
                i.manifest_id == "imp-shadow-t3" && i.item_kind.as_deref() == Some("thread")
            })
            .map(|(k, _)| k.clone())
            .unwrap();
        Arc::make_mut(&mut snap.import_items)
            .get_mut(&id)
            .unwrap()
            .workspace_root = None;
        s.snapshot = Arc::new(snap);
        id
    });
    session.read_with(&vcx, |s, _| {
        assert!(discover_workspaces_from_session(s).iter().any(|w| {
            w.manifest_bindings
                .iter()
                .any(|b| b.item_ids.iter().any(|id| id == &legacy_id))
        }));
    });

    // Stage `imp-shadow-t3` fully; verify exact CommitStaged vs subset RestageAndCommit + ImportLocalRepo.
    let t3_ref = store.snapshot().import_manifests["imp-shadow-t3"]
        .r#ref
        .clone()
        .unwrap();
    rt.block_on(async {
        store
            .stage_import(t3_ref.clone(), v1::DuplicatePolicy::Skip)
            .await
            .unwrap();
        store.refresh_imports().await.unwrap();
        store.import_items(t3_ref.clone()).await.unwrap();
    });
    vcx.run_until_parked();

    let (t3_paths, t3_only_path) = session.read_with(&vcx, |s, _| {
        let ws = discover_workspaces_from_session(s);
        let all: Vec<_> = ws
            .iter()
            .filter(|w| {
                w.manifest_bindings
                    .iter()
                    .any(|b| b.manifest_id == "imp-shadow-t3")
            })
            .map(|w| w.canonical_path.clone())
            .collect();
        let solo = ws
            .iter()
            .find(|w| {
                w.manifest_bindings.len() == 1
                    && w.manifest_bindings[0].manifest_id == "imp-shadow-t3"
            })
            .unwrap()
            .canonical_path
            .clone();
        (all, solo)
    });
    assert!(t3_paths.len() >= 2);
    set_selected_workspace_paths(t3_paths.clone());
    let ops_exact = session.read_with(&vcx, |s, _| build_workspace_import_ops(s).0);
    assert!(ops_exact.iter().any(|op| matches!(
        op, Op::CommitStaged { manifest_ref, .. } if manifest_ref.id == "imp-shadow-t3"
    )));
    set_keep_older_history_background(false);
    set_selected_workspace_paths([t3_only_path]);
    session.update(&mut vcx, |s, cx| {
        assert!(add_manual_folder_path(s, "/tmp/akort-manual-repo", cx))
    });
    let ops_sub = session.read_with(&vcx, |s, _| build_workspace_import_ops(s).0);
    assert!(ops_sub.iter().any(|op| matches!(
        op, Op::RestageAndCommit { manifest_ref, selected_source_paths, .. }
            if manifest_ref.id == "imp-shadow-t3" && !selected_source_paths.is_empty()
    )));
    assert!(!ops_sub.iter().any(|op| matches!(
        op, Op::CommitStaged { manifest_ref, .. } if manifest_ref.id == "imp-shadow-t3"
    )));
    assert!(ops_sub.iter().any(|op| matches!(
        op, Op::ImportLocalRepo { canonical_path, .. } if canonical_path == "/tmp/akort-manual-repo"
    )));
    assert!(
        ops_sub
            .iter()
            .any(|op| matches!(op, Op::CancelUnselectedManifest { .. }))
    );

    set_keep_older_history_background(true);
    set_selected_workspace_paths(t3_paths);
    let selected = session.update(&mut vcx, |s, cx| {
        trigger_workspace_import_with_advance(s, Some(Step::Stages), cx)
    });
    assert!(selected >= 2);
    pump_session_until(&rt, &session, &mut vcx, |s| {
        s.onboarding_workspaces_batch.phase == Phase::Succeeded
    });
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(Onb(Step::Stages)))
    });
}

#[gpui::test]
fn step_03_workflow_reaches_create_thread_and_step_04_redirects_without_project(
    cx: &mut TestAppContext,
) {
    let (rt, store, session, mut vcx) = build_shadow_root(cx);
    session.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-onboarding-stages").unwrap();
        cx.notify();
    });
    vcx.run_until_parked();

    assert_eq!(workflow_mode(), WorkflowMode::OrchestrationFirst);
    set_workflow_mode(WorkflowMode::Direct);
    for idx in 0..6 {
        toggle_workflow_stage(idx);
    }
    assert_eq!(enabled_workflow_stages().iter().filter(|&&b| b).count(), 1);
    session.update(&mut vcx, sync_workflow_to_session);
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.default_interaction_mode, v1::InteractionMode::Default);
        assert_eq!(s.default_workflow_stages, vec!["Ship".to_owned()]);
    });
    set_workflow_mode(WorkflowMode::OrchestrationFirst);
    session.update(&mut vcx, sync_workflow_to_session);
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.default_interaction_mode, v1::InteractionMode::Plan)
    });

    set_workflow_mode(WorkflowMode::Direct);
    let before = store.snapshot().missions.len();
    session.update(&mut vcx, |s, cx| {
        s.active_mission_id.clear();
        s.open_management(Some(Onb(Step::Launch)), cx);
        assert!(launch_first_thread_from_onboarding(s, cx));
    });
    pump_until_settled(&rt, &store, &mut vcx, move |s| s.missions.len() > before);
    assert!(
        store
            .snapshot()
            .missions
            .values()
            .any(|m| m.stage_ref.as_ref().map(|r| r.id.as_str()) == Some("ship"))
    );
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.default_interaction_mode, v1::InteractionMode::Default);
    });

    session.update(&mut vcx, |s, cx| {
        s.active_mission_id.clear();
        let mut snap = (*s.snapshot).clone();
        Arc::make_mut(&mut snap.projects).clear();
        s.snapshot = Arc::new(snap);
        s.projects.clear();
        s.open_management(Some(Onb(Step::Launch)), cx);
        assert!(!launch_first_thread_from_onboarding(s, cx));
    });
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(Onb(Step::Project)));
        assert_eq!(s.status_notice.as_deref(), Some(PICK_WORKSPACE_NOTICE));
    });
}

#[test]
fn probe_rejects_empty_claude_dir_and_copy_has_no_banned_terms() {
    let dir = std::env::temp_dir().join(format!("akort-redesign-probe-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(dir.join(".claude")).unwrap();
    let snap = StoreSnapshot::default();
    let mut uid = 1;
    let mut probe = |d| {
        probe_local_providers_in(Some(d), &snap, &mut uid)
            .into_iter()
            .find(|p| p.id == "claude")
            .unwrap()
            .detected
    };
    assert!(!probe(&dir));
    fs::write(dir.join(".claude/.credentials.json"), br#"{"token":"x"}"#).unwrap();
    assert!(probe(&dir));
    let _ = fs::remove_dir_all(&dir);

    let joined = all_onboarding_user_facing_copy()
        .join(" ")
        .to_ascii_lowercase();
    let banned = "mission|shift+enter|snooze|settled|unsettle|barrier armed|hand-up|launch 4 + acp|origin wal";
    for term in banned.split('|') {
        assert!(!joined.contains(term), "banned term `{term}`");
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views/onboarding");
    for path in fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()) {
        if path.file_name().is_some_and(|n| n == "tests.rs") {
            continue;
        }
        for (i, l) in fs::read_to_string(&path).unwrap().lines().enumerate() {
            assert!(
                !l.contains("\"Mission") && !l.contains("Mission "),
                "{}:{i}",
                path.display()
            );
        }
    }
}
