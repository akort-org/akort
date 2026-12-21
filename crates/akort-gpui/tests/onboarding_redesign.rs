use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, ShadowControls, connect};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, ManagementView, OnboardingStep, bootstrap_store};
use akort_gpui::views::import_wizard::{
    discover_workspaces_from_session, reset_import_wizard_ui_state, trigger_workspace_import,
    workspace_picker_summary,
};
use akort_gpui::views::onboarding::{
    ProviderFilter, WorkflowMode, add_custom_v1_provider, add_named_sub_for_provider,
    all_onboarding_user_facing_copy, enabled_workflow_stages, filtered_provider_ids,
    import_selected_onboarding_accounts, onboarding_provider_summary, reset_onboarding_ui_state,
    set_named_sub_slug, set_provider_filter, set_provider_search_query, set_workflow_mode,
    toggle_provider_checked, toggle_workflow_stage, validate_custom_v1_url,
    validate_selected_onboarding_accounts, workflow_mode,
};
use akort_gpui::views::shortcuts::register_keybindings;
use akort_proto::onboarding::RecencyBucket;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

fn build_shadow_root(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    AkortStore,
    ShadowControls,
    Entity<DesktopSession>,
    VisualTestContext,
) {
    reset_onboarding_ui_state();
    reset_import_wizard_ui_state();
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let shadow = connected.shadow.clone().expect("shadow controls");
        let store = AkortStore::new(connected.client.clone(), scope());
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, shadow, mission_id)
    });
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            Some(shadow.clone()),
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (rt, store, shadow, session, vcx)
}

fn pump_until_settled(
    rt: &Arc<tokio::runtime::Runtime>,
    store: &AkortStore,
    vcx: &mut VisualTestContext,
    pred: impl Fn(&akort_client::StoreSnapshot) -> bool + Send + 'static,
) {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), store.wait_for(pred))
            .await
            .expect("timed out waiting for store snapshot")
            .expect("store stream alive");
    });
    for _ in 0..24 {
        vcx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
    }
    vcx.run_until_parked();
}

#[gpui::test]
fn renders_all_four_onboarding_stems_and_imports_across_desktop_and_portrait(
    cx: &mut TestAppContext,
) {
    let (_rt, _store, _shadow, session, mut vcx) = build_shadow_root(cx);

    let stems = [
        (
            "w2-onboarding-connect",
            Some(ManagementView::Onboarding(OnboardingStep::Connect)),
            false,
        ),
        (
            "w2-onboarding-project",
            Some(ManagementView::Onboarding(OnboardingStep::Project)),
            false,
        ),
        (
            "w2-onboarding-stages",
            Some(ManagementView::Onboarding(OnboardingStep::Stages)),
            false,
        ),
        (
            "w2-onboarding-launch",
            Some(ManagementView::Onboarding(OnboardingStep::Launch)),
            false,
        ),
        ("imports", None, true),
    ];

    for (stem, expected_mgmt, expected_import_modal) in stems {
        session.update(&mut vcx, |s, cx| {
            s.apply_initial_view(stem).expect("known view stem");
            cx.notify();
        });
        vcx.simulate_resize(size(px(1440.0), px(900.0)));
        vcx.run_until_parked();
        vcx.simulate_resize(size(px(640.0), px(860.0)));
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert_eq!(s.active_management, expected_mgmt, "stem `{stem}`");
            assert_eq!(
                s.import_modal_open, expected_import_modal,
                "import_modal_open for stem `{stem}`"
            );
        });
    }
}

#[gpui::test]
fn step_01_filtering_multi_subs_slug_validation_custom_v1_and_import(cx: &mut TestAppContext) {
    let (rt, store, _shadow, session, mut vcx) = build_shadow_root(cx);
    session.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-onboarding-connect").unwrap();
        cx.notify();
    });
    vcx.run_until_parked();

    session.read_with(&vcx, |s, _| {
        let summary = onboarding_provider_summary(s);
        assert_eq!(summary.total_providers, 14);
        assert_eq!(summary.detected_providers, 6);
        assert_eq!(summary.other_providers, 8);
        assert_eq!(summary.checked_providers, 5);
        assert_eq!(summary.named_accounts, 6);

        assert_eq!(filtered_provider_ids(s).len(), 14);
        set_provider_filter(ProviderFilter::Detected);
        assert_eq!(filtered_provider_ids(s).len(), 6);
        set_provider_filter(ProviderFilter::Other);
        assert_eq!(filtered_provider_ids(s).len(), 8);
        set_provider_filter(ProviderFilter::All);
        set_provider_search_query("bedrock");
        assert_eq!(filtered_provider_ids(s), vec!["bedrock".to_owned()]);
        set_provider_search_query("");
    });

    // + Add named sub and strict slug validation.
    session.read_with(&vcx, |s, _| {
        let (_, added) = add_named_sub_for_provider(s, "codex", Some("team-eu")).unwrap();
        assert_eq!(added, "team-eu");
        assert_eq!(onboarding_provider_summary(s).named_accounts, 7);

        // Reject invalid slugs explicitly (never silently normalize/swallow).
        for bad in ["../etc", "UPPER", "con", "has space", "-leading", ""] {
            assert!(
                set_named_sub_slug(s, "codex", 1, bad).is_err(),
                "reject `{bad}`"
            );
            assert!(
                validate_selected_onboarding_accounts(s).is_err(),
                "validation must block invalid slug `{bad}`"
            );
        }
        assert!(set_named_sub_slug(s, "codex", 1, "team_eu").is_ok());
        assert_eq!(validate_selected_onboarding_accounts(s).unwrap(), 7);

        // Toggle Cursor on then back off.
        assert!(toggle_provider_checked(s, "cursor"));
        assert_eq!(onboarding_provider_summary(s).checked_providers, 6);
        assert!(!toggle_provider_checked(s, "cursor"));
        assert_eq!(onboarding_provider_summary(s).checked_providers, 5);

        // + Custom /v1 endpoint validation & creation.
        assert!(validate_custom_v1_url("ftp://bad").is_err());
        assert!(validate_custom_v1_url("https://user:pass@host/v1").is_err());
        assert!(add_custom_v1_provider(s, "../bad", "http://127.0.0.1:8080/v1").is_err());
        assert!(add_custom_v1_provider(s, "vllm-box", "not-a-url").is_err());
        let custom_id = add_custom_v1_provider(s, "vllm-box", "http://127.0.0.1:8080/v1").unwrap();
        assert_eq!(custom_id, "local_v1-vllm-box");
        assert_eq!(onboarding_provider_summary(s).total_providers, 15);
        assert_eq!(onboarding_provider_summary(s).named_accounts, 8);
    });

    // Import all valid named accounts through DesktopSession into Shadow store.
    let before_receipts = store.snapshot().receipts.len();
    let before_count = store.snapshot().account_sources.len();
    let dispatched = session.update(&mut vcx, |s, cx| {
        import_selected_onboarding_accounts(s, cx).expect("import dispatches")
    });
    assert!(
        dispatched >= 8,
        "expected >= 8 named accounts, got {dispatched}"
    );
    pump_until_settled(&rt, &store, &mut vcx, move |snap| {
        snap.receipts.len() >= before_receipts + dispatched
    });
    pump_until_settled(&rt, &store, &mut vcx, move |snap| {
        snap.account_sources.len() >= before_count + dispatched
    });
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.last_error, None, "import must succeed without errors");
    });

    let snap = store.snapshot();
    for expected_id in [
        "claude-personal",
        "claude-work",
        "antigravity-primary",
        "codex-personal",
        "codex-team_eu",
        "opencode-default-cli",
        "local_v1-local-gpu",
        "local_v1-vllm-box",
    ] {
        assert!(
            snap.account_sources.contains_key(expected_id),
            "expected imported account source `{expected_id}` in {:?}",
            snap.account_sources.keys().collect::<Vec<_>>()
        );
    }

    // Re-running import is idempotent and skips already-registered account ids.
    let second_pass = session.update(&mut vcx, |s, cx| {
        import_selected_onboarding_accounts(s, cx).expect("idempotent second pass")
    });
    assert_eq!(second_pass, 0);
}

#[gpui::test]
fn step_02_workspaces_dedup_buckets_and_import_dispatch(cx: &mut TestAppContext) {
    let (rt, store, _shadow, session, mut vcx) = build_shadow_root(cx);
    session.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-onboarding-project").unwrap();
        s.refresh_imports(cx);
        cx.notify();
    });
    pump_until_settled(&rt, &store, &mut vcx, |snap| {
        !snap.import_manifests.is_empty()
    });
    session.update(&mut vcx, |s, cx| {
        let refs: Vec<_> = s
            .import_manifests()
            .into_iter()
            .filter_map(|m| m.r#ref.clone())
            .collect();
        for m_ref in refs {
            s.refresh_import_items(m_ref, cx);
        }
    });
    pump_until_settled(&rt, &store, &mut vcx, |snap| {
        snap.import_items
            .values()
            .any(|i| i.manifest_id == "imp-shadow-t3")
            && snap
                .import_items
                .values()
                .any(|i| i.manifest_id == "imp-shadow-claude")
            && snap
                .import_items
                .values()
                .any(|i| i.manifest_id == "imp-shadow-codex")
    });
    vcx.run_until_parked();

    session.read_with(&vcx, |s, _| {
        let workspaces = discover_workspaces_from_session(s);
        let summary = workspace_picker_summary(s);
        assert_eq!(summary.total_discovered, workspaces.len());
        assert_eq!(summary.total_discovered, 11);
        assert_eq!(summary.active_count, 6);
        assert_eq!(summary.older_count, 3);
        assert_eq!(summary.stale_count, 2);
        assert_eq!(summary.selected_count, 6);
        assert_eq!(summary.selected_threads, 118);
        let akort = workspaces
            .iter()
            .find(|w| w.display_name == "akort")
            .expect("akort workspace");
        assert_eq!(akort.bucket, RecencyBucket::Active14d);
        assert_eq!(akort.sources.len(), 3);
        assert_eq!(akort.thread_count, 42);
    });

    // Dispatch import from Step 02 CTA path and advance to Step 03.
    let imported = session.update(&mut vcx, |s, cx| {
        let count = trigger_workspace_import(s, cx);
        s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Stages)), cx);
        count
    });
    assert_eq!(imported, 6);
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(
            s.active_management,
            Some(ManagementView::Onboarding(OnboardingStep::Stages))
        );
    });
}

#[gpui::test]
fn step_03_workflow_step_04_start_and_skip_setup_transitions(cx: &mut TestAppContext) {
    let (_rt, _store, _shadow, session, mut vcx) = build_shadow_root(cx);

    session.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-onboarding-stages").unwrap();
        cx.notify();
    });
    vcx.run_until_parked();

    assert_eq!(workflow_mode(), WorkflowMode::OrchestrationFirst);
    set_workflow_mode(WorkflowMode::Direct);
    assert_eq!(workflow_mode(), WorkflowMode::Direct);

    // Toggle 5 stages off; the 6th must remain enabled (min-1 invariant).
    for idx in 0..6 {
        toggle_workflow_stage(idx);
    }
    let stages = enabled_workflow_stages();
    assert_eq!(stages.iter().filter(|&&b| b).count(), 1);
    assert!(stages[5], "last remaining stage must stay enabled");

    // Advance to Step 04 Start and render cleanly.
    session.update(&mut vcx, |s, cx| {
        s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Launch)), cx);
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(
            s.active_management,
            Some(ManagementView::Onboarding(OnboardingStep::Launch))
        );
    });

    // Skip setup exits onboarding cleanly.
    session.update(&mut vcx, |s, cx| {
        s.open_management(None, cx);
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, None);
        assert!(s.fresh_onboarding_dismissed);
    });
}

#[test]
fn onboarding_user_facing_copy_has_zero_mission_jargon_or_banned_terms() {
    let banned = [
        "mission",
        "shift+enter",
        "snooze",
        "settled",
        "unsettle",
        "barrier armed",
        "hand-up",
        "launch 4 + acp",
        "origin wal",
    ];
    let joined = all_onboarding_user_facing_copy()
        .join(" ")
        .to_ascii_lowercase();
    for term in banned {
        assert!(
            !joined.contains(term),
            "banned term `{term}` in onboarding copy"
        );
    }

    // Also scan all onboarding source files for any quoted "Mission" UI copy.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views/onboarding");
    for entry in fs::read_dir(&dir).expect("read onboarding dir") {
        let path = entry.expect("entry").path();
        if path.file_name().and_then(|n| n.to_str()) == Some("tests.rs") {
            continue;
        }
        let src = fs::read_to_string(&path).expect("read file");
        for (idx, line) in src.lines().enumerate() {
            assert!(
                !line.contains("\"Mission") && !line.contains("Mission "),
                "{}:{}: unexpected Mission copy in `{}`",
                path.display(),
                idx + 1,
                line.trim()
            );
        }
    }
}
