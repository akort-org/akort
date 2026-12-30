use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::onboarding_host::{Setup, two_logins};
use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::shadow::{ScenarioInput, ShadowControls};
use akort_client::{AkortStore, BackendMode, DeviceScope, connect, v1};
use akort_gpui::RootView;
use akort_gpui::session::{
    AccountCopyRequest, AccountCopyState, DesktopSession, ManagementView::Onboarding as Onb,
    OnboardingBatchPhase as Phase, OnboardingStep as Step, WorkspaceImportOp as Op,
    WorkspaceImportPlan, bootstrap_store,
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

#[gpui::test]
fn renders_all_three_onboarding_stems_and_imports_across_desktop_and_portrait(
    cx: &mut TestAppContext,
) {
    let (_, _, _, sess, mut vcx) = build_shadow_root(cx);
    for (stem, mgmt, modal) in [
        ("w2-onboarding-connect", Some(Onb(Step::Connect)), false),
        ("w2-onboarding-project", Some(Onb(Step::Project)), false),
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

fn copy_of(store: &AkortStore, slug: &str) -> AccountCopyRequest {
    let source = v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: format!("codex-{slug}"),
            revision: 1,
            environment_id: store.snapshot().environment_id.clone(),
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: "codex".into(),
        label: slug.into(),
        enabled: true,
        upstream_identity: format!("local:codex:{slug}"),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        generation: 1,
        ..Default::default()
    };
    AccountCopyRequest {
        row_id: format!("row-{slug}"),
        source,
        import_source_path: None,
    }
}

#[gpui::test]
fn step_01_keeps_a_result_per_row_and_never_reopens_a_closed_setup(cx: &mut TestAppContext) {
    let (rt, store, _, sess, mut vcx) = build_shadow_root(cx);
    sess.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-onboarding-connect").unwrap();
        cx.notify();
    });
    vcx.run_until_parked();
    let copy = |vcx: &mut VisualTestContext, requests, close| {
        sess.update(vcx, |s, cx| {
            s.copy_onboarding_accounts(requests, Some(Step::Project), cx);
            if close {
                s.open_management(None, cx);
            }
        });
        pump_until(&rt, vcx, |v| {
            sess.read_with(v, |s, _| !s.onboarding_accounts_batch.running)
        });
    };
    let mut bad = copy_of(&store, "bad");
    bad.import_source_path = Some("not/absolute".into());
    copy(&mut vcx, vec![copy_of(&store, "ok"), bad], false);
    sess.read_with(&vcx, |s, _| {
        let batch = &s.onboarding_accounts_batch;
        let account_id = "codex-ok".to_owned();
        assert_eq!(s.active_management, Some(Onb(Step::Connect)));
        assert_eq!(
            batch.state("row-ok"),
            Some(&AccountCopyState::Added { account_id })
        );
        assert!(matches!(
            batch.state("row-bad"),
            Some(AccountCopyState::Failed(_))
        ));
    });
    copy(&mut vcx, vec![copy_of(&store, "bad")], true);
    sess.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, None, "Esc closed setup meanwhile");
        assert_eq!(s.onboarding_accounts_batch.copies.len(), 2);
    });
    assert!(store.snapshot().account_sources.contains_key("codex-bad"));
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
    let plan = |vcx: &mut VisualTestContext| {
        sess.update(vcx, |s, cx| build_workspace_import_plan(s, cx).0)
    };
    vcx.update(|_, cx| set_selected_workspace_paths(t3_paths, cx));
    assert!(
        plan(&mut vcx).history.iter().any(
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
    let sub = plan(&mut vcx);
    assert!(sub.history.iter().any(|o| matches!(o, Op::RestageAndCommit { manifest_ref: r, selected_source_paths: p, .. } if r.id == "imp-shadow-t3" && !p.is_empty())));
    assert!(
        sub.history
            .iter()
            .any(|o| matches!(o, Op::CancelUnselectedManifest { .. }))
    );
    assert!(sub.open.iter().any(|o| matches!(
        o,
        Op::ImportLocalRepo { canonical_path, has_history: false, .. }
        if canonical_path == "/tmp/akort-manual-repo"
    )));
    vcx.update(|_, cx| set_selected_workspace_paths(["/tmp/akort-manual-repo".to_owned()], cx));
    assert!(!plan(&mut vcx).history.iter().any(|o| matches!(o, Op::CancelUnselectedManifest { manifest_ref: r, .. } if r.id == "imp-shadow-t3")));

    let kept = serde_json::json!({"source_path":"/src/other#t1","turns":[{"assistant":false,"text":"hi"}]}).to_string();
    seed_src(&rt, &sh, &t3_src.kind, &t3_src.id, "fp-shrunk", vec![kept]);
    let staged_ref = store.snapshot().import_manifests["imp-shadow-t3"]
        .r#ref
        .clone()
        .unwrap();
    sess.update(&mut vcx, |s, cx| {
        s.run_workspace_import_plan(
            WorkspaceImportPlan {
                open: Vec::new(),
                history: vec![Op::RestageAndCommit {
                    label: "T3 Code".into(),
                    manifest_ref: staged_ref,
                    source_ref: t3_src,
                    selected_source_paths: vec!["/src/other#t1".into(), "/src/dropped#t2".into()],
                    policy: v1::DuplicatePolicy::Skip,
                }],
            },
            None,
            cx,
        )
    });
    pump_until(&rt, &mut vcx, |v| {
        sess.read_with(v, |s, _| {
            !s.history_import.is_active()
                && s.history_import.failures().into_iter().next().is_some()
        })
    });
    sess.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(Onb(Step::Project)));
        assert!(s.history_import.failures().into_iter().any(|f| {
            f.error
                .as_deref()
                .is_some_and(|e| e.contains("original staged import was preserved"))
        }));
    });
    assert_eq!(
        store.snapshot().import_manifests["imp-shadow-t3"].status,
        Some(v1::ImportStatus::Staged as i32)
    );

    let plain_dir = std::env::temp_dir().join(format!("akort-plain-dir-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(&plain_dir).unwrap();
    let plain = plain_dir.to_string_lossy().into_owned();
    seed_src(&rt, &sh, "dir", &plain, "fp-plain", Vec::new());
    sess.update(&mut vcx, |s, cx| {
        s.run_workspace_import_plan(
            WorkspaceImportPlan {
                open: vec![Op::ImportLocalRepo {
                    label: "plain".into(),
                    canonical_path: plain.clone(),
                    has_history: false,
                }],
                history: Vec::new(),
            },
            Some(Step::Launch),
            cx,
        )
    });
    pump_until(&rt, &mut vcx, |v| {
        sess.read_with(v, |s, _| {
            s.onboarding_workspaces_batch.phase == Phase::Succeeded
        })
    });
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
        Some(Onb(Step::Launch))
    );
}

const WORKFLOW_FIRST: &str = "onboard-start-workflow-first";
const DIRECT: &str = "onboard-start-direct";
const PLANS: &str = "onboard-start-as:Plans the work and runs it through your workflow stages.";
const ONE_AGENT: &str = "onboard-start-as:One agent works on it straight away, without stages.";

/// The Start step with the host's projects read and no thread open, as on a first run.
fn open_start(cx: &mut TestAppContext) -> Setup {
    let mut setup = Setup::open(cx, two_logins());
    setup.session.update(&mut setup.vcx, |s, cx| {
        s.active_mission_id.clear();
        s.refresh_projects(cx);
    });
    setup.settle();
    setup.show(Step::Launch);
    setup
}

fn assert_defaults_kept(setup: &Setup) {
    setup.session.read_with(&setup.vcx, |s, _| {
        assert_eq!(s.default_interaction_mode, v1::InteractionMode::Plan);
        assert!(s.opted_out_workflow_stages().is_empty());
    });
}

#[gpui::test]
fn three_steps_lead_to_start_and_back_again(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, Vec::new());
    let counted = |setup: &mut Setup, number: u8, label: &str| {
        setup.resize(1512.0, 960.0);
        assert!(setup.has(format!("onboarding-step-pill:Step {number} of 3")));
        setup.resize(640.0, 860.0);
        let progress = format!("onboarding-progress:Step {number} of 3: {label}");
        assert!(setup.has(progress));
        setup.resize(1512.0, 960.0);
    };
    counted(&mut setup, 1, "Accounts");
    setup.click("accounts-continue");
    setup.settle();
    assert_eq!(setup.step(), Some(Step::Project));
    counted(&mut setup, 2, "Workspaces");
    for forward in ["onboard-workspaces-skip", "import-next"] {
        setup.click(forward);
        setup.settle();
        assert_eq!(setup.step(), Some(Step::Launch), "{forward}");
        counted(&mut setup, 3, "Start");
        setup.click("launch-back");
        assert_eq!(setup.step(), Some(Step::Project), "{forward}");
    }
}

#[gpui::test]
fn the_first_thread_starts_the_way_the_start_step_says(cx: &mut TestAppContext) {
    let all_stages = "workflow:research,spec,build,review,verify,ship";
    for (choice, mode, workflow) in [
        (None, v1::InteractionMode::Plan, Some(all_stages)),
        (Some(DIRECT), v1::InteractionMode::Default, None),
    ] {
        let mut setup = open_start(cx);
        assert!(setup.has(PLANS) && !setup.has(ONE_AGENT));
        if let Some(choice) = choice {
            setup.click(choice);
            assert!(setup.has(ONE_AGENT) && !setup.has(PLANS));
        }
        setup.click("onboard-launch-thread");
        setup.settle();
        let launches = setup.host.launches.lock().clone();
        let [request] = launches.as_slice() else {
            panic!("one click, one thread: {launches:?}");
        };
        assert_eq!(request.interaction_mode, Some(mode as i32));
        let stages = request.stages_ref.as_ref().map(|r| r.id.as_str());
        assert_eq!(stages, workflow);
        assert_defaults_kept(&setup);
    }
}

#[gpui::test]
fn new_thread_from_the_start_step_opens_in_the_chosen_mode(cx: &mut TestAppContext) {
    for (choices, mode) in [
        (vec![], v1::InteractionMode::Plan),
        (vec![DIRECT], v1::InteractionMode::Default),
        (vec![DIRECT, WORKFLOW_FIRST], v1::InteractionMode::Plan),
    ] {
        let mut setup = open_start(cx);
        for choice in choices {
            setup.click(choice);
        }
        setup.click("onboard-new-thread-popover");
        setup.session.read_with(&setup.vcx, |s, _| {
            assert!(s.new_thread_popover_open);
            assert_eq!(s.new_thread_open_mode, mode);
        });
        let chip = match mode {
            v1::InteractionMode::Plan => "new-thread-mode:workflow-first",
            v1::InteractionMode::Default => "new-thread-mode:direct",
        };
        assert!(setup.has(chip), "{chip}");
        assert_defaults_kept(&setup);
    }
}

#[gpui::test]
fn setting_up_again_starts_from_workflow_first(cx: &mut TestAppContext) {
    let mut setup = open_start(cx);
    setup.click(DIRECT);
    setup.show(Step::Project);
    setup.show(Step::Launch);
    assert!(setup.has(ONE_AGENT), "one setup keeps its choice");
    setup.session.update(&mut setup.vcx, |s, cx| {
        s.skip_setup(cx);
        s.set_up_akort(cx);
    });
    setup.settle();
    setup.show(Step::Launch);
    assert!(setup.has(PLANS) && !setup.has(ONE_AGENT));
}

#[gpui::test]
fn the_start_choice_fits_a_narrow_window(cx: &mut TestAppContext) {
    let mut setup = open_start(cx);
    setup.resize(640.0, 860.0);
    let card = setup.bounds("onboarding-card");
    for shown in [PLANS, ONE_AGENT] {
        let row = setup.bounds(shown);
        let (first, second) = (setup.bounds(WORKFLOW_FIRST), setup.bounds(DIRECT));
        assert!(card.left() <= row.left() && row.right() <= card.right());
        assert!(row.left() < first.left() && first.right() <= second.left());
        assert!(second.right() <= row.right());
        assert!(row.top() <= second.top() && second.bottom() <= row.bottom());
        setup.click(DIRECT);
    }
}

#[gpui::test]
fn a_launch_without_a_project_goes_back_to_workspaces(cx: &mut TestAppContext) {
    let mut setup = open_start(cx);
    setup.session.update(&mut setup.vcx, |s, cx| {
        let mut snap = (*s.snapshot).clone();
        Arc::make_mut(&mut snap.projects).clear();
        s.snapshot = Arc::new(snap);
        cx.notify();
    });
    setup.click("onboard-launch-thread");
    assert_eq!(setup.step(), Some(Step::Project));
    setup.session.read_with(&setup.vcx, |s, _| {
        assert_eq!(s.status_notice.as_deref(), Some(PICK_WORKSPACE_NOTICE));
    });
    assert!(setup.host.launches.lock().is_empty());
}

#[test]
fn copy_has_no_banned_terms() {
    let copy = all_onboarding_user_facing_copy()
        .join(" ")
        .to_ascii_lowercase();
    assert!(!"mission|shift+enter|snooze|settled|unsettle|barrier armed|hand-up|launch 4 + acp|origin wal".split('|').any(|t| copy.contains(t)));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../onboarding/src/onboarding");
    let files = [root.clone(), root.join("accounts")]
        .into_iter()
        .flat_map(|dir| fs::read_dir(dir).unwrap())
        .map(|e| e.unwrap().path());
    for p in files {
        if p.is_file() && !p.ends_with("tests.rs") {
            let s = fs::read_to_string(&p).unwrap();
            assert!(
                !s.contains("\"Mission") && !s.contains("Mission "),
                "{}",
                p.display()
            );
        }
    }
}

#[gpui::test]
fn every_capture_of_step_01_shows_its_own_state_and_leaves_nothing_behind(cx: &mut TestAppContext) {
    let (rt, _, _, sess, mut vcx) = build_shadow_root(cx);
    vcx.simulate_resize(size(px(1512.0), px(960.0)));
    let found = "onboarding-title:Akort found 4 accounts on this computer";
    let waits =
        |vcx: &mut VisualTestContext| sess.update(vcx, |s, cx| awaits_account_search(s, cx));
    let mut card = None;
    for (state, shown) in [
        (
            "-checking",
            "onboarding-title:Looking for accounts on this computer",
        ),
        ("-copying", "accounts-footer:1 of 2 done"),
        (
            "-failed",
            "onboarding-title:Claude was added. Codex was not",
        ),
        ("-none", "onboarding-title:Connect your first account"),
        ("-add", "onboarding-title:Add another account"),
        (
            "-signing-in",
            "accounts-detail-sign-in-codex-client-work:Finish signing in in your browser.",
        ),
        ("-paste-code", "accounts-row-sign-in-antigravity-work"),
        ("-returning", "onboarding-title:Your accounts are ready"),
        ("-many", "accounts-selected:9 of 10 selected"),
        (
            "-duplicate",
            "accounts-detail-sign-in-codex-client-work:Already connected as Personal. Sign in with a different account.",
        ),
        ("", found),
    ] {
        sess.update(&mut vcx, |s, cx| {
            s.apply_initial_view(&format!("w2-onboarding-connect{state}"))
                .unwrap();
            cx.notify();
        });
        vcx.run_until_parked();
        if state.is_empty() {
            pump_until(&rt, &mut vcx, |vcx| !waits(vcx));
            vcx.run_until_parked();
        }
        assert!(!waits(&mut vcx), "{state} can be captured");
        assert!(vcx.debug_bounds(shown).is_some(), "{state}: {shown}");
        let now = vcx.debug_bounds("onboarding-card");
        assert_eq!(now, *card.get_or_insert(now), "{state}");
    }
    sess.read_with(&vcx, |s, _| {
        assert!(s.named_sign_ins().is_empty());
        assert!(s.onboarding_accounts_batch.copies.is_empty());
    });
}
