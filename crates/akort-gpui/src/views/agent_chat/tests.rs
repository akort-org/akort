use gpui::AssetSource;
use std::collections::BTreeMap;

use super::header::*;
use super::*;
use crate::views::agent_chat::input::{focus_handle_for_test, tracked_composer_count_for_test};

mod handoff_divider;

fn make_agent(id: &str, role_key: &str, child_count: u64) -> v1::Agent {
    v1::Agent {
        r#ref: Some(v1::Ref {
            kind: "agent".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        parent_id: None,
        thread_id: format!("thread-{id}"),
        title: id.to_owned(),
        role_key: role_key.to_owned(),
        state: Some(v1::AgentState::Running as i32),
        overlay: None,
        pin_ref: None,
        stage_ref: None,
        child_count,
        wave_id: None,
        execution_environment_id: "env-local".to_owned(),
    }
}

#[test]
fn role_aware_stop_spec_matches_worker_lead_and_watcher_states() {
    let mut active_watcher = make_agent("agent-pr-watch", "watcher", 0);
    active_watcher.state = Some(v1::AgentState::Running as i32);

    let mut paused_watcher_queued = make_agent("agent-pr-watch-q", "watcher", 0);
    paused_watcher_queued.state = Some(v1::AgentState::Queued as i32);

    let mut paused_watcher_stopped = make_agent("agent-pr-watch-s", "watcher", 0);
    paused_watcher_stopped.state = Some(v1::AgentState::Stopped as i32);

    let lead = make_agent("agent-map-view", "lead", 3);
    let coordinator = make_agent("agent-coordinator", "coordinator", 5);
    let worker_with_children = make_agent("agent-builder", "implementer", 2);
    let leaf_worker = make_agent("agent-android-tests", "tester", 0);

    let w = stop_spec(Some(&active_watcher));
    assert_eq!(
        (w.icon, w.label, w.action, w.is_resume()),
        ("pause", "Pause", AgentAction::StopAgentOrSubtree, false)
    );

    let wq = stop_spec(Some(&paused_watcher_queued));
    assert_eq!(
        (wq.icon, wq.label, wq.action, wq.is_resume()),
        ("play", "Resume", AgentAction::StopAgentOrSubtree, true)
    );

    let ws = stop_spec(Some(&paused_watcher_stopped));
    assert_eq!(
        (ws.icon, ws.label, ws.action, ws.is_resume()),
        ("play", "Resume", AgentAction::StopAgentOrSubtree, true)
    );

    let l = stop_spec(Some(&lead));
    assert_eq!(
        (l.icon, l.label, l.action),
        ("square", "Stop subtree", AgentAction::StopAgentOrSubtree)
    );

    let c = stop_spec(Some(&coordinator));
    assert_eq!(
        (c.icon, c.label, c.action),
        ("square", "Stop subtree", AgentAction::StopAgentOrSubtree)
    );

    let p = stop_spec(Some(&worker_with_children));
    assert_eq!(
        (p.icon, p.label, p.action),
        ("square", "Stop subtree", AgentAction::StopAgentOrSubtree)
    );

    let leaf = stop_spec(Some(&leaf_worker));
    assert_eq!(
        (leaf.icon, leaf.label, leaf.action),
        ("square", "Stop", AgentAction::StopAgentOrSubtree)
    );

    let missing = stop_spec(None);
    assert_eq!(
        (missing.icon, missing.label, missing.action),
        ("square", "Stop", AgentAction::StopAgentOrSubtree)
    );
}

#[gpui::test]
fn stop_spec_for_session_reflects_watcher_override_for_header_and_composer(
    cx: &mut gpui::TestAppContext,
) {
    use akort_client::shadow::atlas::{AGENT_PR_WATCH, ENV_LOCAL};
    use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
    use gpui::AppContext as _;

    use crate::session::bootstrap_store;

    let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client.clone(), scope).without_automatic_prefetch();
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    let session =
        cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));

    session.update(cx, |s, _| {
        let raw = stop_spec(s.agent(AGENT_PR_WATCH));
        assert_eq!(
            (raw.icon, raw.label, raw.is_resume()),
            ("pause", "Pause", false)
        );

        let initial = stop_spec_for_session(s, AGENT_PR_WATCH);
        assert_eq!(
            (initial.icon, initial.label, initial.is_resume()),
            ("pause", "Pause", false)
        );
        assert_eq!(input::composer_stop_spec(s, AGENT_PR_WATCH), initial);

        s.watcher_enabled_overrides
            .insert(AGENT_PR_WATCH.to_owned(), false);
        assert_eq!(stop_spec(s.agent(AGENT_PR_WATCH)), raw);
        let paused = stop_spec_for_session(s, AGENT_PR_WATCH);
        assert_eq!(
            (paused.icon, paused.label, paused.is_resume()),
            ("play", "Resume", true)
        );
        assert_eq!(input::composer_stop_spec(s, AGENT_PR_WATCH), paused);

        s.watcher_enabled_overrides
            .insert(AGENT_PR_WATCH.to_owned(), true);
        let resumed = stop_spec_for_session(s, AGENT_PR_WATCH);
        assert_eq!(
            (resumed.icon, resumed.label, resumed.is_resume()),
            ("pause", "Pause", false)
        );
        assert_eq!(input::composer_stop_spec(s, AGENT_PR_WATCH), resumed);
    });
}

#[test]
fn detached_header_omits_duplicate_return_and_inline_nav_buttons() {
    let inline = header_nav_visibility(AgentPresentation::Inline);
    assert!(inline.show_back_to_tree);
    assert!(inline.show_pop_out);
    assert!(!inline.show_return_to_main);

    let detached = header_nav_visibility(AgentPresentation::Detached);
    assert!(!detached.show_back_to_tree);
    assert!(!detached.show_pop_out);
    assert!(!detached.show_return_to_main);
}

#[gpui::test]
fn composer_focus_detection_and_pruning_respect_presentation(cx: &mut gpui::TestAppContext) {
    let (_view, vcx) = cx.add_window_view(|_, _| gpui::Empty);
    let inline_handle = vcx.update(|_, cx| {
        let h = focus_handle_for_test(AgentPresentation::Inline, "thread-a", cx);
        let _ = focus_handle_for_test(AgentPresentation::Detached, "thread-b", cx);
        h
    });
    vcx.update(|window, cx| {
        assert!(!is_any_composer_focused(window, cx));
        window.focus(&inline_handle, cx);
        assert!(is_any_composer_focused(window, cx));
        assert_eq!(
            tracked_composer_count_for_test(AgentPresentation::Inline, cx),
            1
        );
        assert_eq!(
            tracked_composer_count_for_test(AgentPresentation::Detached, cx),
            1
        );

        prune_unmounted_composers(AgentPresentation::Inline, None, cx);
        assert!(!is_any_composer_focused(window, cx));
        assert_eq!(
            tracked_composer_count_for_test(AgentPresentation::Inline, cx),
            0
        );
        assert_eq!(
            tracked_composer_count_for_test(AgentPresentation::Detached, cx),
            1
        );
    });
}

#[gpui::test]
fn inline_composer_live_editing_caret_and_clipboard_paste(cx: &mut gpui::TestAppContext) {
    use akort_client::shadow::atlas::{AGENT_CLIENT, ENV_LOCAL};
    use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
    use gpui::{AppContext as _, ClipboardItem, size};

    use crate::RootView;
    use crate::session::bootstrap_store;
    use crate::views::shortcuts::register_keybindings;

    let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client.clone(), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    cx.update(register_keybindings);
    let session =
        cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    session.update(&mut vcx, |s, cx| {
        assert!(s.open_agent_inline_by_id(AGENT_CLIENT, cx));
    });
    vcx.run_until_parked();

    let thread_id = session.read_with(&vcx, |s, _| {
        s.inline_agent
            .as_ref()
            .expect("inline agent open")
            .thread_id
            .clone()
    });
    vcx.update(|window, cx| {
        let handle = focus_handle_for_test(AgentPresentation::Inline, &thread_id, cx);
        window.focus(&handle, cx);
        assert!(is_any_composer_focused(window, cx));
    });
    vcx.run_until_parked();

    vcx.simulate_keystrokes("a b d left c");
    assert_eq!(
        session.read_with(&vcx, |s, _| s.thread_draft(&thread_id)),
        "abcd"
    );

    vcx.simulate_keystrokes("home delete end backspace");
    assert_eq!(
        session.read_with(&vcx, |s, _| s.thread_draft(&thread_id)),
        "bc"
    );

    vcx.update(|_, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("XY".to_owned()));
    });
    vcx.simulate_keystrokes("left ctrl-v");
    assert_eq!(
        session.read_with(&vcx, |s, _| s.thread_draft(&thread_id)),
        "bXYc"
    );

    vcx.simulate_keystrokes("ctrl-k");
    assert!(session.read_with(&vcx, |s, _| s.command_palette_open));
}

#[test]
fn route_pill_derives_model_and_account_from_store_snapshot() {
    let mut pins = BTreeMap::new();
    pins.insert(
        "agent-map-view".to_owned(),
        v1::Pin {
            r#ref: Some(v1::Ref {
                kind: "pins".to_owned(),
                id: "agent-map-view".to_owned(),
                revision: 2,
                environment_id: "env-local".to_owned(),
            }),
            agent_id: "agent-map-view".to_owned(),
            route: Some(v1::RouteTarget {
                environment_id: "env-local".to_owned(),
                harness_key: "codex".to_owned(),
                model_key: "gpt-5".to_owned(),
                pool_key: "pool-codex".to_owned(),
                effort_key: None,
                execution_mode: None,
            }),
            account_key: "codex-north".to_owned(),
            generation: 2,
            checkpoint_ref: None,
            inference_slot_lease_id: None,
        },
    );
    let mut accounts = BTreeMap::new();
    accounts.insert(
        "codex-north".to_owned(),
        v1::Account {
            r#ref: None,
            harness_key: "codex".to_owned(),
            label: "North".to_owned(),
            health: None,
            resets_at: None,
            slots_used: None,
            slots_total: None,
            cache_rate: None,
            measured_at: None,
            quotas_ref: None,
            status: None,
            pending_status: None,
        },
    );
    let snapshot = StoreSnapshot {
        pins: Arc::new(pins),
        accounts: Arc::new(accounts),
        ..StoreSnapshot::default()
    };

    assert_eq!(
        agent_route_pill_in_snapshot(&snapshot, None, "agent-map-view", "mission-live").as_deref(),
        Some("GPT-5 · North")
    );
    assert_eq!(
        agent_route_pill_in_snapshot(&snapshot, None, "agent-unpinned", "mission-live"),
        None
    );
}

#[test]
fn agent_chat_lucide_icons_exist_in_assets() {
    let assets = crate::AkortAssets;
    for name in [
        "arrow-down",
        "arrow-left",
        "arrow-left-right",
        "arrow-up",
        "chevron-down",
        "external-link",
        "square",
        "pause",
        "play",
        "orbit",
        "wrench",
        "file-code",
        "code-xml",
        "circle-check",
        "loader",
        "circle-x",
        "triangle",
        "list-plus",
        "list-ordered",
        "zap",
        "shield-check",
        "file-text",
        "chevron-right",
        "messages-square",
        "info",
        "x",
    ] {
        let path = components::icon_path(name);
        assert!(
            assets.load(&path).unwrap().is_some(),
            "missing agent_chat icon: {path}"
        );
    }
}
