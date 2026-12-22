use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::shadow::{ScenarioInput, ShadowControls};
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
type Fix = (
    Rt,
    AkortStore,
    ShadowControls,
    Entity<DesktopSession>,
    VisualTestContext,
);

fn build_shadow_root(cx: &mut TestAppContext) -> Fix {
    reset_onboarding_ui_state();
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let (store, sh, mid) = rt.block_on(async {
        let c = connect(BackendMode::Shadow).await.unwrap();
        let sc = DeviceScope {
            environment_id: ENV_LOCAL.into(),
            principal_id: "owner-test".into(),
            device_id: "desktop-local".into(),
        };
        let st = AkortStore::new(c.client.clone(), sc);
        let mid = bootstrap_store(&st).await.unwrap();
        (st, c.shadow.clone().unwrap(), mid)
    });
    cx.update(register_keybindings);
    let ctrl = sh.clone();
    let sess = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            Some(sh),
            "Shadow",
            mid,
            false,
            cx,
        )
    });
    let (_, vcx) = cx.add_window_view(|w, cx| RootView::new(sess.clone(), w, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (rt, store, ctrl, sess, vcx)
}

fn pump_until(
    rt: &Rt,
    vcx: &mut VisualTestContext,
    mut pred: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < end {
        vcx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
        if pred(vcx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for predicate");
}

fn seed_src(rt: &Rt, sh: &ShadowControls, kind: &str, path: &str, fp: &str, item_ids: Vec<String>) {
    rt.block_on(sh.inject(ScenarioInput::SeedImportSource {
        kind: kind.into(),
        path: path.into(),
        fingerprint: fp.into(),
        title: String::new(),
        item_ids,
    }))
    .unwrap();
}

fn mk_src(env: &str, key: &str, slug: &str, priority: u32) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: format!("{key}-{slug}"),
            revision: 1,
            environment_id: env.into(),
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: key.into(),
        label: slug.into(),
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
    let (_, _, _, sess, mut vcx) = build_shadow_root(cx);
    for (stem, mgmt, modal) in [
        ("w2-onboarding-connect", Some(Onb(Step::Connect)), false),
        ("w2-onboarding-project", Some(Onb(Step::Project)), false),
        ("w2-onboarding-stages", Some(Onb(Step::Stages)), false),
        ("w2-onboarding-launch", Some(Onb(Step::Launch)), false),
        ("imports", None, true),
    ] {
        sess.update(&mut vcx, |s, cx| {
            s.apply_initial_view(stem).unwrap();
            cx.notify();
        });
        for (w, h) in [(1440.0, 900.0), (640.0, 860.0)] {
            vcx.simulate_resize(size(px(w), px(h)));
            vcx.run_until_parked();
        }
        let got = sess.read_with(&vcx, |s, _| (s.active_management, s.import_modal_open));
        assert_eq!(got, (mgmt, modal));
    }
}

#[gpui::test]
fn step_01_filtering_validation_batch_failure_and_esc_nav_guard(cx: &mut TestAppContext) {
    let (rt, store, _, sess, mut vcx) = build_shadow_root(cx);
    sess.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-onboarding-connect").unwrap();
        cx.notify();
    });
    vcx.run_until_parked();

    sess.read_with(&vcx, |s, _| {
        let u = onboarding_provider_summary(s);
        assert_eq!(
            [u.total_providers, u.detected_providers, u.other_providers],
            [14, 6, 8]
        );
        assert_eq!([u.checked_providers, u.named_accounts], [5, 6]);
        for (f, n) in [(ProviderFilter::Detected, 6), (ProviderFilter::Other, 8)] {
            set_provider_filter(f);
            assert_eq!(filtered_provider_ids(s).len(), n);
        }
        set_provider_filter(ProviderFilter::All);
        set_provider_search_query("bedrock");
        assert_eq!(filtered_provider_ids(s), vec!["bedrock"]);
        set_provider_search_query("");
        assert_eq!(
            add_named_sub_for_provider(s, "codex", Some("team-eu"))
                .unwrap()
                .1,
            "team-eu"
        );
        for bad in ["../etc", "UPPER", "con", "has space", "-leading", ""] {
            assert!(set_named_sub_slug(s, "codex", 1, bad).is_err());
            assert!(validate_selected_onboarding_accounts(s).is_err());
        }
        assert!(set_named_sub_slug(s, "codex", 1, "team_eu").is_ok());
        assert_eq!(validate_selected_onboarding_accounts(s).unwrap(), 7);
        assert!(!toggle_provider_checked(s, "cursor") && !toggle_provider_checked(s, "opencode"));
        assert!(toggle_provider_checked(s, "opencode"));
        for bad_url in ["ftp://bad", "https://user:pass@host/v1"] {
            assert!(validate_custom_v1_url(bad_url).is_err());
        }
        assert!(add_custom_v1_provider(s, "../bad", "http://127.0.0.1:8080/v1").is_err());
        let cid = add_custom_v1_provider(s, "vllm-box", "http://127.0.0.1:8080/v1").unwrap();
        assert_eq!(cid, "local_v1-vllm-box");
    });

    let env = store.snapshot().environment_id.clone();
    let run_acct = |vcx: &mut VisualTestContext, items, esc, want| {
        sess.update(vcx, |s, cx| {
            s.add_named_account_sources_batch(items, Some(Step::Project), cx);
            if esc {
                s.open_management(None, cx);
            }
        });
        pump_until(&rt, vcx, |v| {
            sess.read_with(v, |s, _| s.onboarding_accounts_batch.phase == want)
        });
    };
    run_acct(
        &mut vcx,
        vec![
            (
                "Codex/ok".into(),
                mk_src(&env, "codex", "probeok", 98),
                None,
            ),
            (
                "OpenCode/bad".into(),
                mk_src(&env, "opencode", "bad", 99),
                Some("/tmp/nope".into()),
            ),
        ],
        false,
        Phase::Failed,
    );
    sess.read_with(&vcx, |s, _| {
        let b = &s.onboarding_accounts_batch;
        assert_eq!(
            (s.active_management, b.succeeded, b.failed),
            (Some(Onb(Step::Connect)), 1, 1)
        );
        assert!(!b.errors.is_empty());
    });
    // Pressing Esc while batch runs must NOT reopen onboarding on completion.
    run_acct(
        &mut vcx,
        vec![(
            "Codex/esc".into(),
            mk_src(&env, "codex", "escguard", 97),
            None,
        )],
        true,
        Phase::Succeeded,
    );
    sess.read_with(&vcx, |s, _| assert_eq!(s.active_management, None));
    sess.update(&mut vcx, |s, cx| {
        s.open_management(Some(Onb(Step::Connect)), cx)
    });
    let n = sess.update(&mut vcx, |s, cx| {
        import_selected_onboarding_accounts_with_advance(s, Some(Step::Project), cx).unwrap()
    });
    assert!(n >= 8);
    pump_until(&rt, &mut vcx, |v| {
        sess.read_with(v, |s, _| {
            s.onboarding_accounts_batch.phase == Phase::Succeeded
        })
    });
    sess.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(Onb(Step::Project)))
    });
    let snap = store.snapshot();
    for id in "claude-personal,claude-work,antigravity-primary,codex-personal,codex-team_eu,opencode-default-cli,local_v1-local-gpu,local_v1-vllm-box".split(',') {
        assert!(snap.account_sources.contains_key(id), "missing `{id}`");
    }
    let second = sess.update(&mut vcx, |s, cx| {
        import_selected_onboarding_accounts(s, cx).unwrap()
    });
    assert_eq!(second, 0);
}

#[gpui::test]
fn step_02_restage_guard_dir_import_and_batch_advance(cx: &mut TestAppContext) {
    let (rt, store, sh, sess, mut vcx) = build_shadow_root(cx);
    sess.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-onboarding-project").unwrap();
        s.refresh_imports(cx);
    });
    pump_until(&rt, &mut vcx, |_| {
        !store.snapshot().import_manifests.is_empty()
    });
    sess.update(&mut vcx, |s, cx| {
        let refs: Vec<_> = s
            .import_manifests()
            .into_iter()
            .filter_map(|m| m.r#ref.clone())
            .collect();
        for r in refs {
            s.refresh_import_items(r, cx);
        }
    });
    pump_until(&rt, &mut vcx, |_| {
        let s = store.snapshot();
        ["imp-shadow-t3", "imp-shadow-claude", "imp-shadow-codex"]
            .iter()
            .all(|mid| s.import_items.values().any(|i| i.manifest_id == *mid))
    });
    vcx.run_until_parked();
    let u = sess.update(&mut vcx, |s, cx| workspace_picker_summary(s, cx));
    assert_eq!(
        (
            u.total_discovered,
            u.active_count,
            u.older_count,
            u.stale_count
        ),
        (11, 6, 3, 2)
    );

    let t3_m = store.snapshot().import_manifests["imp-shadow-t3"].clone();
    let (t3_ref, t3_src) = (t3_m.r#ref.unwrap(), t3_m.source_ref.unwrap());
    rt.block_on(async {
        store
            .stage_import(t3_ref.clone(), v1::DuplicatePolicy::Skip)
            .await
            .unwrap();
        store.refresh_imports().await.unwrap();
        store.import_items(t3_ref.clone()).await.unwrap();
    });
    vcx.run_until_parked();
    let (t3_paths, t3_only) = sess.update(&mut vcx, |s, cx| {
        let ws = discover_workspaces_from_session(s, cx);
        let mut all = Vec::new();
        let mut solo = String::new();
        for w in &ws {
            if w.manifest_bindings
                .iter()
                .any(|b| b.manifest_id == "imp-shadow-t3")
            {
                all.push(w.canonical_path.clone());
                if w.manifest_bindings.len() == 1 && solo.is_empty() {
                    solo = w.canonical_path.clone();
                }
            }
        }
        (all, solo)
    });
    let ops =
        |vcx: &mut VisualTestContext| sess.update(vcx, |s, cx| build_workspace_import_ops(s, cx).0);
    vcx.update(|_, cx| set_selected_workspace_paths(t3_paths, cx));
    assert!(
        ops(&mut vcx).iter().any(
            |o| matches!(o, Op::CommitStaged { manifest_ref: r, .. } if r.id == "imp-shadow-t3")
        )
    );
    vcx.update(|_, cx| {
        set_keep_older_history_background(false, cx);
        set_selected_workspace_paths([t3_only], cx);
    });
    sess.update(&mut vcx, |s, cx| {
        assert!(add_manual_folder_path(s, "/tmp/akort-manual-repo", cx))
    });
    let sub = ops(&mut vcx);
    assert!(sub.iter().any(|o| matches!(o, Op::RestageAndCommit { manifest_ref: r, selected_source_paths: p, .. } if r.id == "imp-shadow-t3" && !p.is_empty())));
    assert!(
        sub.iter()
            .any(|o| matches!(o, Op::CancelUnselectedManifest { .. }))
    );
    vcx.update(|_, cx| set_selected_workspace_paths(["/tmp/akort-manual-repo".to_owned()], cx));
    assert!(!ops(&mut vcx).iter().any(|o| matches!(o, Op::CancelUnselectedManifest { manifest_ref: r, .. } if r.id == "imp-shadow-t3")));

    let run_ws = |vcx: &mut VisualTestContext, op: Op, want: Phase| {
        sess.update(vcx, |s, cx| {
            s.run_workspace_import_batch(vec![op], Some(Step::Stages), cx)
        });
        pump_until(&rt, vcx, |v| {
            sess.read_with(v, |s, _| s.onboarding_workspaces_batch.phase == want)
        });
    };
    let kept = serde_json::json!({"source_path":"/src/other#t1","turns":[{"assistant":false,"text":"hi"}]}).to_string();
    seed_src(&rt, &sh, &t3_src.kind, &t3_src.id, "fp-shrunk", vec![kept]);
    let staged_ref = store.snapshot().import_manifests["imp-shadow-t3"]
        .r#ref
        .clone()
        .unwrap();
    run_ws(
        &mut vcx,
        Op::RestageAndCommit {
            label: "T3 Code".into(),
            manifest_ref: staged_ref,
            source_ref: t3_src,
            selected_source_paths: vec!["/src/other#t1".into(), "/src/dropped#t2".into()],
            policy: v1::DuplicatePolicy::Skip,
        },
        Phase::Failed,
    );
    sess.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(Onb(Step::Project)));
        assert!(
            s.onboarding_workspaces_batch
                .errors
                .iter()
                .any(|e| e.contains("original staged import was preserved"))
        );
    });
    assert_eq!(
        store.snapshot().import_manifests["imp-shadow-t3"].status,
        Some(v1::ImportStatus::Staged as i32)
    );

    let plain_dir = std::env::temp_dir().join(format!("akort-plain-dir-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(&plain_dir).unwrap();
    let plain = plain_dir.to_string_lossy().into_owned();
    seed_src(&rt, &sh, "dir", &plain, "fp-plain", Vec::new());
    run_ws(
        &mut vcx,
        Op::ImportLocalRepo {
            label: "plain".into(),
            canonical_path: plain.clone(),
        },
        Phase::Succeeded,
    );
    let _ = fs::remove_dir_all(&plain_dir);
    let snap = store.snapshot();
    assert!(snap.projects.values().any(|p| {
        p.workspace_ref
            .as_ref()
            .is_some_and(|w| w.kind == "dir_binding" && w.id == plain)
    }));
    assert!(snap.import_manifests.values().any(|m| {
        m.status == Some(v1::ImportStatus::Committed as i32)
            && m.source_ref
                .as_ref()
                .is_some_and(|r| r.kind == "dir" && r.id == plain)
    }));
    assert_eq!(
        sess.read_with(&vcx, |s, _| s.active_management),
        Some(Onb(Step::Stages))
    );
}

#[gpui::test]
fn step_03_workflow_reaches_create_thread_and_step_04_redirects_without_project(
    cx: &mut TestAppContext,
) {
    let (rt, store, _, sess, mut vcx) = build_shadow_root(cx);
    sess.update(&mut vcx, |s, _| {
        s.apply_initial_view("w2-onboarding-stages").unwrap()
    });
    vcx.run_until_parked();
    assert_eq!(workflow_mode(), WorkflowMode::OrchestrationFirst);
    set_workflow_mode(WorkflowMode::Direct);
    (0..6).for_each(toggle_workflow_stage);
    assert_eq!(
        enabled_workflow_stages().into_iter().filter(|&b| b).count(),
        1
    );
    sess.update(&mut vcx, sync_workflow_to_session);
    let before = store.snapshot().missions.len();
    sess.update(&mut vcx, |s, cx| {
        assert_eq!(s.default_interaction_mode, v1::InteractionMode::Default);
        assert_eq!(s.default_workflow_stages, vec!["Ship"]);
        s.active_mission_id.clear();
        s.open_management(Some(Onb(Step::Launch)), cx);
        assert!(launch_first_thread_from_onboarding(s, cx));
    });
    pump_until(&rt, &mut vcx, |_| store.snapshot().missions.len() > before);
    let snap = store.snapshot();
    assert!(
        snap.missions
            .values()
            .any(|m| m.stage_ref.as_ref().map(|r| r.id.as_str()) == Some("workflow:ship"))
    );
    sess.update(&mut vcx, |s, cx| {
        s.active_mission_id.clear();
        let mut snap = (*s.snapshot).clone();
        Arc::make_mut(&mut snap.projects).clear();
        (s.snapshot, s.projects) = (Arc::new(snap), Arc::default());
        s.open_management(Some(Onb(Step::Launch)), cx);
        assert!(!launch_first_thread_from_onboarding(s, cx));
        assert_eq!(s.active_management, Some(Onb(Step::Project)));
        assert_eq!(s.status_notice.as_deref(), Some(PICK_WORKSPACE_NOTICE));
    });
}

#[test]
fn probe_rejects_dummy_claude_json_and_copy_has_no_banned_terms() {
    let dir = std::env::temp_dir().join(format!("akort-redesign-probe-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(dir.join(".claude")).unwrap();
    let (snap, mut uid) = (StoreSnapshot::default(), 1);
    let cred = dir.join(".claude/.credentials.json");
    let mut det = || {
        probe_local_providers_in(Some(&dir), &snap, &mut uid)
            .into_iter()
            .any(|p| p.id == "claude" && p.detected)
    };
    assert!(!det());
    fs::write(&cred, br#"{"hello":"world"}"#).unwrap();
    assert!(!det());
    fs::write(
        &cred,
        br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-test"}}"#,
    )
    .unwrap();
    assert!(det());
    let _ = fs::remove_dir_all(&dir);
    let copy = all_onboarding_user_facing_copy()
        .join(" ")
        .to_ascii_lowercase();
    assert!(!"mission|shift+enter|snooze|settled|unsettle|barrier armed|hand-up|launch 4 + acp|origin wal".split('|').any(|t| copy.contains(t)));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views/onboarding");
    for e in fs::read_dir(&root).unwrap() {
        let p = e.unwrap().path();
        if !p.ends_with("tests.rs") {
            let s = fs::read_to_string(&p).unwrap();
            assert!(
                !s.contains("\"Mission") && !s.contains("Mission "),
                "{}",
                p.display()
            );
        }
    }
}
