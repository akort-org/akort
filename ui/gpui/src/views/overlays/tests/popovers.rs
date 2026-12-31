//! Command palette, popover and window-scoped overlay tests.

use akort_client::shadow::atlas::{
    ACCOUNT_CLAUDE_MAX, ACCOUNT_NORTH, AGENT_MAP_VIEW, AGENT_PR_WATCH, ENV_LOCAL, HARNESS_CLAUDE,
    HARNESS_CODEX, MISSION_LIVE,
};
use akort_ui_kit::layout::compute_layout;
use akort_ui_kit::shortcuts::chord;
use akort_ui_session::session::{HandoffContextMode, HandoffTiming, ThreadLaunch, ToastUndoAction};
use gpui::{Modifiers, TestAppContext, VisualContext as _, point};

use super::super::*;
use super::{key_down, open_test_session};

#[gpui::test]
fn command_palette_defaults_include_needs_you_prs_commands_and_zero_mission_jargon(
    cx: &mut TestAppContext,
) {
    let (session, vcx) = open_test_session(cx);
    let (sections, _) = session.read_with(&vcx, |s, _| build_palette_sections(s));
    let headers: Vec<&str> = sections.iter().map(|(h, _, _)| h.as_str()).collect();
    assert!(headers.contains(&"RECENT"));
    assert!(headers.contains(&"NEEDS YOU"));
    assert!(headers.contains(&"PRS"));
    assert!(headers.contains(&"COMMANDS"));

    let recent_entries = &sections
        .iter()
        .find(|(h, _, _)| h == "RECENT")
        .expect("RECENT section")
        .1;
    assert_eq!(
        recent_entries[0].action,
        PaletteAction::SelectThread(MISSION_LIVE.to_owned())
    );

    let cmd_entries = &sections
        .iter()
        .find(|(h, _, _)| h == "COMMANDS")
        .expect("COMMANDS section")
        .1;
    assert!(cmd_entries.iter().any(|e| {
        e.title == "New thread"
            && e.shortcut.as_ref() == Some(&chord("N"))
            && e.action == PaletteAction::OpenNewThread
    }));
    assert!(cmd_entries.iter().any(|e| {
        e.title == "Switch model / hand off"
            && e.shortcut.as_ref() == Some(&chord("M"))
            && e.action == PaletteAction::OpenRoutePicker
    }));

    for (header, entries, _) in &sections {
        assert!(!header.to_ascii_lowercase().contains("mission"));
        for entry in entries {
            assert!(!entry.title.to_ascii_lowercase().contains("mission"));
            assert!(!entry.metric.to_ascii_lowercase().contains("mission"));
            assert!(!entry.breadcrumb.to_ascii_lowercase().contains("mission"));
        }
    }
}

#[gpui::test]
fn command_palette_text_input_handles_typing_tab_scope_and_enter_execution(
    cx: &mut TestAppContext,
) {
    let (session, mut vcx) = open_test_session(cx);
    session.update(&mut vcx, |s, cx| s.toggle_command_palette(cx));
    vcx.run_until_parked();

    vcx.update(|window, cx| {
        let input = input_for(
            PALETTE_INPUT_KEY,
            TextInputConfig::single_line("Search threads, agents, PRs, or commands…"),
            cx,
        );
        input.update(cx, |i, cx| i.focus(window, cx));
    });
    vcx.run_until_parked();

    vcx.simulate_input("new thread");
    assert_eq!(
        session.read_with(&vcx, |s, _| s.command_palette_query.clone()),
        "new thread"
    );

    vcx.simulate_keystrokes("tab");
    assert_eq!(
        session.read_with(&vcx, |s, _| s.command_palette_query.clone()),
        "> new thread"
    );

    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.command_palette_open);
        assert!(s.new_thread_popover_open);
    });
}

#[gpui::test]
fn new_thread_popover_auto_focuses_dismisses_on_scrim_and_creates_thread(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_test_session(cx);
    let initial_missions = session.read_with(&vcx, |s, _| s.snapshot.missions.len());

    session.read_with(&vcx, |s, _| {
        let projects = new_thread::available_projects(s);
        assert_eq!(projects[0].label, "Atlas");
        assert!(projects.iter().any(|p| p.label == "Beacon"));
        let worktrees = new_thread::available_worktrees(s);
        assert_eq!(worktrees.len(), 2);
        assert_eq!(worktrees[0].label, "New worktree");
        assert_eq!(worktrees[0].policy, v1::WorktreePolicy::IsolatedPerLane);
        assert_eq!(worktrees[1].label, "Current branch");
        assert_eq!(worktrees[1].policy, v1::WorktreePolicy::SharedCheckout);
        let envs = new_thread::available_environments(s);
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].label, "Local");
        assert_eq!(envs[0].id, s.snapshot.environment_id);
        let routes = new_thread::available_starting_routes(s, &envs[0].id);
        assert!(routes[0].label.starts_with("Default · "));
        assert!(routes[0].route.is_some());
    });

    session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
    vcx.run_until_parked();

    let prompt_focused = vcx.update(|window, cx| {
        let input = input_for(
            new_thread::NEW_THREAD_INPUT_KEY,
            TextInputConfig::composer("What do you want to work on? (optional)"),
            cx,
        );
        input.read(cx).is_focused(window)
    });
    assert!(prompt_focused, "new-thread-prompt must auto-focus on open");

    vcx.simulate_click(point(px(20.0), px(20.0)), Modifiers::default());
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.new_thread_popover_open);
        assert_eq!(s.snapshot.missions.len(), initial_missions);
    });

    session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
    vcx.run_until_parked();
    vcx.simulate_input("Wire handoff metrics");
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    let (rt, store) = session.read_with(&vcx, |s, _| {
        assert!(s.new_thread_popover_open);
        assert!(s.new_thread_submitting);
        (s.rt.clone(), s.store.clone())
    });
    let prompt_preserved_in_flight = vcx.update(|_, cx| {
        input_for(
            new_thread::NEW_THREAD_INPUT_KEY,
            TextInputConfig::composer("What do you want to work on? (optional)"),
            cx,
        )
        .read(cx)
        .text()
        .to_owned()
    });
    assert_eq!(prompt_preserved_in_flight, "Wire handoff metrics");
    rt.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.missions
                    .values()
                    .any(|m| m.title.contains("Wire handoff metrics"))
            }),
        )
        .await
        .expect("created thread arrives in store")
        .expect("store stream alive");
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.new_thread_popover_open);
        assert!(!s.new_thread_submitting);
        assert!(
            s.toasts
                .iter()
                .any(|t| t.title.as_ref() == "Thread created"),
            "creating a thread should push a confirmation toast"
        );
    });

    session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
    vcx.run_until_parked();
    assert!(session.read_with(&vcx, |s, _| s.new_thread_popover_open));
    let tertiary = if cfg!(target_os = "macos") {
        "cmd-shift-enter"
    } else {
        "ctrl-shift-enter"
    };
    vcx.simulate_keystrokes(tertiary);
    vcx.run_until_parked();
    rt.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            store.wait_for(move |snap| snap.missions.len() >= initial_missions + 2),
        )
        .await
        .expect("empty thread arrives in store")
        .expect("store stream alive");
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.new_thread_popover_open);
        assert!(!s.new_thread_submitting);
        assert!(
            s.snapshot
                .missions
                .values()
                .any(|m| m.title == "New thread"),
            "an empty prompt must create a thread with the placeholder title"
        );
    });

    // Verify rejected CreateMission preserves both popover and prompt input text.
    session.update(&mut vcx, |s, cx| s.open_new_thread_popover(cx));
    vcx.run_until_parked();
    vcx.simulate_input("Keep this prompt on failure");
    let input_for_err = vcx.update(|_, cx| {
        input_for(
            new_thread::NEW_THREAD_INPUT_KEY,
            TextInputConfig::composer("What do you want to work on? (optional)"),
            cx,
        )
    });
    let input_for_cb = input_for_err.clone();
    session.update(&mut vcx, |s, cx| {
        s.create_thread_with_callback(
            "proj-nonexistent".to_owned(),
            v1::WorktreePolicy::IsolatedPerLane,
            s.default_interaction_mode,
            ENV_LOCAL.to_owned(),
            "Keep this prompt on failure".to_owned(),
            None,
            cx,
            move |launch, cx| {
                let accepted = launch == ThreadLaunch::Accepted;
                if accepted {
                    input_for_cb.update(cx, |i, cx| i.sync_external("", cx));
                }
                accepted
            },
        );
    });
    rt.block_on(async {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(s.new_thread_popover_open);
        assert!(!s.new_thread_submitting);
        assert!(
            s.toasts
                .iter()
                .any(|t| t.kind == akort_ui_session::session::ToastKind::Error),
            "rejected thread creation must show Error toast"
        );
    });
    assert_eq!(
        vcx.update(|_, cx| input_for_err.read(cx).text().to_owned()),
        "Keep this prompt on failure"
    );
    store.close();
}

#[gpui::test]
fn route_picker_lists_live_quotas_auto_selects_context_mode_and_dispatches_handoff(
    cx: &mut TestAppContext,
) {
    let (session, mut vcx) = open_test_session(cx);
    let candidates = session.read_with(&vcx, |s, _| {
        route_picker::build_route_candidates(&s.snapshot, Some(AGENT_MAP_VIEW), "")
    });
    assert!(
        candidates.len() >= 5,
        "expected live connected routes, got {}",
        candidates.len()
    );

    let north = candidates
        .iter()
        .find(|c| c.account_key == ACCOUNT_NORTH)
        .expect("codex north candidate");
    assert_eq!(north.quota_remaining_pct, Some(62));
    assert!(
        north.quota_label.starts_with("62% left · resets "),
        "unexpected quota label: {}",
        north.quota_label
    );
    assert!(north.is_current);

    let claude_max = candidates
        .iter()
        .find(|c| c.harness_key == HARNESS_CLAUDE && c.account_key == ACCOUNT_CLAUDE_MAX)
        .expect("claude max candidate");
    assert_eq!(claude_max.quota_remaining_pct, Some(88));
    assert!(
        claude_max.quota_label.starts_with("88% left · resets "),
        "unexpected quota label: {}",
        claude_max.quota_label
    );

    let now = 1_800_000_000_i64;
    let mut future_quota = v1::QuotaWindow {
        used_fraction: 0.38,
        ..Default::default()
    };
    future_quota.measured_at.get_or_insert_default().seconds = now - 7_200;
    future_quota.resets_at.get_or_insert_default().seconds = now + 3 * 3600 + 13 * 60;
    assert_eq!(
        route_picker::format_quota_window_at(&future_quota, now),
        (62, "62% left · resets 3h 13m".to_owned())
    );
    let mut past_quota = v1::QuotaWindow {
        used_fraction: 0.38,
        ..Default::default()
    };
    past_quota.measured_at.get_or_insert_default().seconds = now - 7_200;
    past_quota.resets_at.get_or_insert_default().seconds = now - 60;
    let (past_pct, past_label) = route_picker::format_quota_window_at(&past_quota, now);
    assert_eq!(past_pct, 62);
    assert!(past_label.contains("UTC") && !past_label.contains("1h"));

    let laptop = compute_layout(1440.0, 900.0, false, false);
    let clamped = route_picker::clamped_route_picker_rect(&laptop);
    assert_eq!(clamped.x, 244.0);
    assert_eq!(clamped.w, 464.0);
    assert!(
        clamped.right() <= laptop.panel.x,
        "clamped route picker ({}) must not overlap right panel ({})",
        clamped.right(),
        laptop.panel.x
    );

    let ag = candidates
        .iter()
        .find(|c| c.harness_key == "antigravity")
        .expect("antigravity candidate");
    assert_eq!(
        ag.quota_remaining_pct, None,
        "must never fabricate quota when snapshot has no QuotaWindow"
    );

    session.update(&mut vcx, |s, cx| {
        s.open_route_picker_for(Some(AGENT_MAP_VIEW.to_owned()), cx);
    });
    vcx.run_until_parked();

    let search_focused = vcx.update(|window, cx| {
        let input = input_for(
            route_picker::ROUTE_PICKER_INPUT_KEY,
            TextInputConfig::single_line("Search models, harnesses, or accounts…"),
            cx,
        );
        input.read(cx).is_focused(window)
    });
    assert!(
        search_focused,
        "route-picker-search must auto-focus on open"
    );

    vcx.simulate_keystrokes("down");
    vcx.run_until_parked();
    let after_down = vcx.update(|_, cx| {
        cx.global::<OverlayUiStore>()
            .sessions
            .get(&session.entity_id())
            .map(|s| s.route_picker.selected_index)
    });
    assert_eq!(after_down, Some(1));
    assert_eq!(
        route_picker::route_list_child_index(&candidates, 0),
        Some(1)
    );

    vcx.simulate_input("codex team");
    let mode_same_harness = vcx.update(|_, cx| {
        cx.global::<OverlayUiStore>()
            .sessions
            .get(&session.entity_id())
            .map(|s| s.route_picker.context_mode)
    });
    assert_eq!(
        mode_same_harness,
        Some(HandoffContextMode::FullContext),
        "same-harness target auto-selects FullContext"
    );

    vcx.update(|_, cx| {
        let input = input_for(
            route_picker::ROUTE_PICKER_INPUT_KEY,
            TextInputConfig::single_line("Search models, harnesses, or accounts…"),
            cx,
        );
        input.update(cx, |i, cx| i.clear(cx));
    });
    vcx.run_until_parked();
    vcx.simulate_input("claude opus max");
    let mode_cross_harness = vcx.update(|_, cx| {
        cx.global::<OverlayUiStore>()
            .sessions
            .get(&session.entity_id())
            .map(|s| s.route_picker.context_mode)
    });
    assert_eq!(
        mode_cross_harness,
        Some(HandoffContextMode::SmartSummary),
        "cross-harness target auto-selects SmartSummary"
    );

    let filtered = session.read_with(&vcx, |s, _| {
        route_picker::build_route_candidates(&s.snapshot, Some(AGENT_MAP_VIEW), "claude opus max")
    });
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].harness_key, HARNESS_CLAUDE);

    session.update(&mut vcx, |s, cx| {
        route_picker::confirm_candidate(
            s,
            &filtered[0],
            HandoffTiming::Immediate,
            HandoffContextMode::SmartSummary,
            cx,
        );
    });
    vcx.run_until_parked();
    let (rt, store) = session.read_with(&vcx, |s, _| {
        assert!(!s.route_picker_open);
        assert!(s.route_picker_target_agent.is_none());
        (s.rt.clone(), s.store.clone())
    });
    rt.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.pins
                    .get(AGENT_MAP_VIEW)
                    .is_some_and(|p| p.account_key == ACCOUNT_CLAUDE_MAX)
            }),
        )
        .await
        .expect("immediate handoff repins agent in store")
        .expect("store stream alive");
    });
    store.close();

    let _ = HARNESS_CODEX;
}

#[gpui::test]
fn account_popover_renders_and_dismisses_on_outside_click(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_test_session(cx);
    session.update(&mut vcx, |s, cx| {
        s.toggle_account_popover(cx);
    });
    vcx.run_until_parked();
    assert!(session.read_with(&vcx, |s, _| s.account_popover_open));

    vcx.simulate_click(point(px(1200.0), px(200.0)), Modifiers::default());
    vcx.run_until_parked();
    assert!(!session.read_with(&vcx, |s, _| s.account_popover_open));

    session.update(&mut vcx, |s, cx| {
        s.toggle_account_popover(cx);
        s.open_settings(SettingsPage::Machines, cx);
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.account_popover_open);
        assert!(s.settings_open);
        assert_eq!(s.settings_page, SettingsPage::Machines);
    });
}

#[gpui::test]
fn toasts_render_and_support_hover_undo_and_dismiss(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_test_session(cx);
    let (info_id, undo_id, err_id) = session.update(&mut vcx, |s, cx| {
        let a = s.push_info_toast("Thread created", None, cx);
        let b = s.push_undo_toast(
            "Staged switch to Claude Opus",
            "Undo",
            ToastUndoAction::CancelStagedHandoff {
                agent_id: AGENT_MAP_VIEW.to_owned(),
            },
            cx,
        );
        s.push_error_toast("Sync failed", Some("Timeout".into()), cx);
        let c = s
            .toasts
            .iter()
            .find(|t| t.title == "Sync failed")
            .expect("error toast")
            .id;
        (a, b, c)
    });
    vcx.run_until_parked();

    vcx.update(|window, _| window.activate_window());
    vcx.run_until_parked();
    let card: &'static str = Box::leak(format!("toast-card-{info_id}").into_boxed_str());
    let place = vcx.debug_bounds(card).expect("the toast").center();
    vcx.simulate_mouse_move(place, None, gpui::Modifiers::default());
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(s.toasts.iter().any(|t| t.id == info_id && t.hovered));
    });

    session.update(&mut vcx, |s, cx| {
        s.trigger_toast_action(undo_id, cx);
        s.dismiss_toast(err_id, cx);
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.toasts.iter().any(|t| t.id == undo_id));
        assert!(!s.toasts.iter().any(|t| t.id == err_id));
        assert!(s.toasts.iter().any(|t| t.id == info_id));
    });
}

#[gpui::test]
fn window_scoped_context_menu_keys_and_palette_index_are_isolated_per_window(
    cx: &mut TestAppContext,
) {
    use crate::views::popout::PopoutView;
    use akort_ui_session::session::WindowKey;

    let (session, mut main_vcx) = open_test_session(cx);
    let session_id = session.entity_id();
    let main_win_id = main_vcx.window_handle().window_id();
    let mission_id = session.read_with(&main_vcx, |s, _| s.active_mission_id.clone());
    let (_popout, popout_vcx) = cx.add_window_view(|window, cx| {
        PopoutView::new(session.clone(), WindowKey::tree(mission_id), window, cx)
    });
    let mut popout_vcx = popout_vcx.clone();
    let popout_win_id = popout_vcx.window_handle().window_id();
    assert_ne!(main_win_id, popout_win_id);

    session.update(&mut main_vcx, |s, cx| {
        s.command_palette_open = true;
        cx.notify();
    });
    main_vcx.run_until_parked();
    session.update(&mut main_vcx, |_, cx| {
        set_palette_selected_index(session_id, 2, cx);
    });
    popout_vcx.run_until_parked();
    let preserved = main_vcx.update(|_, cx| {
        cx.global::<OverlayUiStore>()
            .sessions
            .get(&session_id)
            .map(|s| s.palette_selected_index)
    });
    assert_eq!(preserved, Some(2));
    session.update(&mut main_vcx, |s, cx| {
        s.command_palette_open = false;
        cx.notify();
    });

    session.update(&mut main_vcx, |s, cx| {
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), (300.0, 200.0), None, cx);
    });
    let popout_handled_unscoped = popout_vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_context_menu_key_for_window(s, &key_down("down"), false, window, cx)
        })
    });
    assert!(!popout_handled_unscoped);
    assert_eq!(
        session.read_with(&main_vcx, |s, _| s
            .context_menu
            .as_ref()
            .map(|m| m.selected_index)),
        Some(0)
    );
    let main_handled_unscoped = main_vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_context_menu_key_for_window(s, &key_down("down"), true, window, cx)
        })
    });
    assert!(main_handled_unscoped);
    assert_eq!(
        session.read_with(&main_vcx, |s, _| s
            .context_menu
            .as_ref()
            .map(|m| m.selected_index)),
        Some(1)
    );

    session.update(&mut popout_vcx, |s, cx| {
        s.open_context_menu_in_window(
            AGENT_PR_WATCH.to_owned(),
            (260.0, 220.0),
            Some(popout_win_id),
            cx,
        );
    });
    let main_handled_popout_menu = main_vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_context_menu_key_for_window(s, &key_down("down"), true, window, cx)
        })
    });
    assert!(!main_handled_popout_menu);
    assert_eq!(
        session.read_with(&popout_vcx, |s, _| s
            .context_menu
            .as_ref()
            .map(|m| m.selected_index)),
        Some(0)
    );
    let popout_handled_own_menu = popout_vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_context_menu_key_for_window(s, &key_down("up"), false, window, cx)
        })
    });
    assert!(popout_handled_own_menu);
    assert_eq!(
        session.read_with(&popout_vcx, |s, _| s
            .context_menu
            .as_ref()
            .map(|m| m.selected_index)),
        Some(9)
    );
}
