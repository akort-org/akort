use std::sync::Arc;

use akort_client::shadow::atlas::{AGENT_MAP_VIEW, AGENT_PR_WATCH, ENV_LOCAL};
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use gpui::{
    AppContext as _, AssetSource, KeyDownEvent, Keystroke, Modifiers, TestAppContext,
    VisualContext as _, point, size,
};

use super::context_menu::{context_menu_specs, step_context_menu_index};
use super::recovery_banner::outcome_badge;
use super::*;
use crate::RootView;
use akort_ui_kit::layout::compute_layout;
use akort_ui_kit::perf::layout_tree;
use akort_ui_kit::shortcuts::register_keybindings;
use akort_ui_session::session::{
    AgentAction, OperationalStopKind, bootstrap_store, is_watcher_paused, operational_stop_kind,
};
use akort_ui_work::tree::{
    TreeViewState, build_topology, effective_camera, metrics_for_layout,
};

mod popovers;

const UNBOUND_SHORTCUTS: [&str; 7] = ["⇧⌘O", "⇧⌘G", "⇧↵", "Z", "D", "⇧⌘C", "⌘."];

fn key_down(stroke: &'static str) -> KeyDownEvent {
    KeyDownEvent {
        keystroke: Keystroke::parse(stroke).expect("valid keystroke"),
        is_held: false,
        prefer_character_input: false,
    }
}

fn open_test_session(
    cx: &mut TestAppContext,
) -> (gpui::Entity<DesktopSession>, gpui::VisualTestContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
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
    let (_root, vcx) =
        cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (session, vcx)
}

#[test]
fn context_menu_exposes_exact_ten_actions_with_zero_unbound_shortcuts() {
    let specs = context_menu_specs(false, true, OperationalStopKind::SingleAgent, false, 0);
    assert_eq!(specs.len(), 10);
    let actions: Vec<AgentAction> = specs.iter().map(|s| s.action).collect();
    assert_eq!(actions, AgentAction::ALL);

    assert!(specs[..8].iter().all(|s| !s.destructive));
    assert!(specs[8..].iter().all(|s| s.destructive));
    assert_eq!(specs[0].label, "Open inline");
    assert_eq!(specs[0].shortcut, Some("↵"));
    assert!(specs[1..].iter().all(|s| s.shortcut.is_none()));
    assert_eq!(specs[2].label, "Pin to Grid");
    assert_eq!(specs[4].action, AgentAction::SwitchModel);
    assert_eq!(specs[4].label, "Switch model / hand off…");
    assert_eq!(specs[8].label, "Restart (fresh context)");
    assert_eq!(specs[9].label, "Stop agent");
    assert_eq!(specs[9].icon, "square");

    for selected in 0..AgentAction::ALL.len() {
        for is_pinned in [false, true] {
            for can_pin in [false, true] {
                for stop_kind in [
                    OperationalStopKind::Watcher,
                    OperationalStopKind::Subtree,
                    OperationalStopKind::SingleAgent,
                ] {
                    for paused in [false, true] {
                        let rows =
                            context_menu_specs(is_pinned, can_pin, stop_kind, paused, selected);
                        for (idx, row) in rows.iter().enumerate() {
                            if let Some(shortcut) = row.shortcut {
                                assert!(
                                    !UNBOUND_SHORTCUTS.contains(&shortcut),
                                    "unbound shortcut `{shortcut}` advertised on row {idx}"
                                );
                                assert!(
                                    shortcut == "↵" || shortcut == "4/4",
                                    "unexpected shortcut badge `{shortcut}` on row {idx}"
                                );
                            }
                        }
                        let pin_full = !is_pinned && !can_pin && selected == 2;
                        if !pin_full {
                            assert_eq!(rows[selected].shortcut, Some("↵"));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn context_menu_adapts_pin_state_and_reversible_watcher_labels() {
    let active_watcher_agent = v1::Agent {
        role_key: "watcher".to_owned(),
        state: Some(v1::AgentState::Waiting as i32),
        ..Default::default()
    };
    let paused_watcher_agent = v1::Agent {
        role_key: "watcher".to_owned(),
        state: Some(v1::AgentState::Stopped as i32),
        ..Default::default()
    };
    let queued_watcher_agent = v1::Agent {
        role_key: "watcher".to_owned(),
        state: Some(v1::AgentState::Queued as i32),
        ..Default::default()
    };

    let active = context_menu_specs(
        true,
        false,
        operational_stop_kind(Some(&active_watcher_agent)),
        is_watcher_paused(&active_watcher_agent),
        0,
    );
    assert_eq!(active[2].label, "Unpin from Grid");
    assert_eq!(active[2].shortcut, None);
    assert_eq!(active[9].label, "Pause watcher");
    assert_eq!(active[9].icon, "pause");
    assert!(active[9].destructive);

    for agent in [&paused_watcher_agent, &queued_watcher_agent] {
        let paused = context_menu_specs(
            false,
            true,
            operational_stop_kind(Some(agent)),
            is_watcher_paused(agent),
            9,
        );
        assert_eq!(paused[9].label, "Resume watcher");
        assert_eq!(paused[9].icon, "play");
        assert!(!paused[9].destructive);
        assert_eq!(paused[9].shortcut, Some("↵"));
    }

    let lead_at_limit =
        context_menu_specs(false, false, OperationalStopKind::Subtree, false, 0);
    assert_eq!(lead_at_limit[2].label, "Pin to Grid");
    assert_eq!(lead_at_limit[2].shortcut, Some("4/4"));
    assert_eq!(lead_at_limit[9].label, "Stop subtree");
    assert_eq!(lead_at_limit[9].icon, "square");
    assert!(lead_at_limit[9].destructive);
}

#[test]
fn context_menu_index_stepping_wraps_cleanly() {
    assert_eq!(step_context_menu_index(0, -1, 10), 9);
    assert_eq!(step_context_menu_index(9, 1, 10), 0);
    assert_eq!(step_context_menu_index(3, 1, 10), 4);
    assert_eq!(step_context_menu_index(3, -1, 10), 2);
    assert_eq!(step_context_menu_index(99, 1, 10), 0);
    assert_eq!(step_context_menu_index(99, -1, 10), 8);
}

#[gpui::test]
fn handle_context_menu_key_wraps_ignores_other_keys_and_executes_enter(
    cx: &mut TestAppContext,
) {
    let (session, mut vcx) = open_test_session(cx);

    let handled_closed = vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_context_menu_key_for_window(s, &key_down("down"), true, window, cx)
        })
    });
    assert!(!handled_closed);

    session.update(&mut vcx, |s, cx| {
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), (500.0, 300.0), None, cx);
    });
    vcx.run_until_parked();

    assert_eq!(
        session.read_with(&vcx, |s, _| s
            .context_menu
            .as_ref()
            .map(|m| m.selected_index)),
        Some(0)
    );

    let up_handled = vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_context_menu_key_for_window(s, &key_down("up"), true, window, cx)
        })
    });
    assert!(up_handled);
    assert_eq!(
        session.read_with(&vcx, |s, _| s
            .context_menu
            .as_ref()
            .map(|m| m.selected_index)),
        Some(9)
    );

    let down_handled = vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_context_menu_key_for_window(s, &key_down("down"), true, window, cx)
        })
    });
    assert!(down_handled);
    assert_eq!(
        session.read_with(&vcx, |s, _| s
            .context_menu
            .as_ref()
            .map(|m| m.selected_index)),
        Some(0)
    );

    for ignored in ["escape", "ctrl-k", "a"] {
        let handled = vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_context_menu_key_for_window(s, &key_down(ignored), true, window, cx)
            })
        });
        assert!(!handled, "key `{ignored}` must fall through to root");
    }
    assert!(session.read_with(&vcx, |s, _| s.context_menu.is_some()));

    for _ in 0..7 {
        vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                assert!(handle_context_menu_key_for_window(
                    s,
                    &key_down("down"),
                    true,
                    window,
                    cx
                ));
            })
        });
    }
    assert_eq!(
        session.read_with(&vcx, |s, _| s
            .context_menu
            .as_ref()
            .map(|m| m.selected_index)),
        Some(7)
    );

    let enter_handled = vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_context_menu_key_for_window(s, &key_down("enter"), true, window, cx)
        })
    });
    assert!(enter_handled);
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(s.context_menu.is_none());
        assert_eq!(s.status_notice.as_deref(), Some("Copied thread link"));
    });
}

#[gpui::test]
fn context_menu_switch_model_opens_route_picker_for_target_agent(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_test_session(cx);
    session.update(&mut vcx, |s, cx| {
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), (500.0, 300.0), None, cx);
    });
    vcx.run_until_parked();

    for _ in 0..4 {
        vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                assert!(handle_context_menu_key_for_window(
                    s,
                    &key_down("down"),
                    true,
                    window,
                    cx
                ));
            });
        });
    }
    vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            assert!(handle_context_menu_key_for_window(
                s,
                &key_down("enter"),
                true,
                window,
                cx
            ));
        });
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(s.context_menu.is_none());
        assert!(s.route_picker_open);
        assert_eq!(s.route_picker_target_agent.as_deref(), Some(AGENT_MAP_VIEW));
    });
}

#[gpui::test]
fn overlay_backdrops_and_cards_occlude_mouse_down_over_tree_cards(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_test_session(cx);

    let (pr_watch_center, scrim_card_center, picker_backdrop_card_center) =
        session.read_with(&vcx, |s, _| {
            let layout = compute_layout(1440.0, 900.0, s.sidebar_collapsed, false);
            let root_id = s
                .active_mission()
                .map(|m| m.root_id.clone())
                .unwrap_or_default();
            let metrics = metrics_for_layout(&layout);
            let topo =
                build_topology(&s.snapshot.agents, &root_id, None, false, None, layout.mode);
            let tree_layout = layout_tree(&topo.nodes, metrics);
            let camera =
                effective_camera(&TreeViewState::default(), &layout, tree_layout.world);
            let card_center = |id: &str| {
                let card = tree_layout.card(id).expect("tree card visible");
                let (sx, sy) = camera.world_to_screen((card.rect.x, card.rect.y));
                (
                    layout.panel_body.x + sx + (card.rect.w * camera.zoom) * 0.5,
                    layout.panel_body.y + sy + (card.rect.h * camera.zoom) * 0.5,
                )
            };
            let pal_rect = palette_rect(&layout);
            let rp_rect = route_picker_rect(&layout);
            let contains = |r: Rect, p: (f32, f32)| {
                p.0 >= r.x && p.0 <= r.right() && p.1 >= r.y && p.1 <= r.bottom()
            };
            let pr_watch = card_center(AGENT_PR_WATCH);
            let scrim_card = tree_layout
                .cards
                .iter()
                .map(|c| card_center(&c.id))
                .find(|&p| !contains(pal_rect, p))
                .expect("tree card behind palette scrim");
            let picker_card = tree_layout
                .cards
                .iter()
                .map(|c| card_center(&c.id))
                .find(|&p| !contains(rp_rect, p))
                .expect("tree card behind route picker backdrop");
            (pr_watch, scrim_card, picker_card)
        });

    session.update(&mut vcx, |s, cx| {
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), (24.0, 60.0), None, cx);
    });
    vcx.run_until_parked();
    vcx.simulate_click(
        point(px(pr_watch_center.0), px(pr_watch_center.1)),
        Modifiers::default(),
    );
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(s.context_menu.is_none());
        assert!(s.inline_agent.is_none());
        assert_ne!(s.selected_agent_id.as_deref(), Some(AGENT_PR_WATCH));
    });

    let copy_row_y_offset = 1.0 + 6.0 + 7.0 * 28.0 + 14.0;
    let menu_anchor = (
        (pr_watch_center.0 - 40.0).max(0.0),
        (pr_watch_center.1 - copy_row_y_offset).max(0.0),
    );
    session.update(&mut vcx, |s, cx| {
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), menu_anchor, None, cx);
    });
    vcx.run_until_parked();
    vcx.simulate_click(
        point(px(pr_watch_center.0), px(pr_watch_center.1)),
        Modifiers::default(),
    );
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(s.context_menu.is_none());
        assert_eq!(s.status_notice.as_deref(), Some("Copied thread link"));
        assert!(s.inline_agent.is_none());
        assert_ne!(s.selected_agent_id.as_deref(), Some(AGENT_PR_WATCH));
    });

    session.update(&mut vcx, |s, cx| {
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), (24.0, 60.0), None, cx);
    });
    vcx.run_until_parked();
    vcx.simulate_mouse_down(
        point(px(pr_watch_center.0), px(pr_watch_center.1)),
        MouseButton::Right,
        Modifiers::default(),
    );
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(
            s.context_menu.as_ref().map(|m| m.agent_id.as_str()),
            Some(AGENT_MAP_VIEW)
        );
    });
    session.update(&mut vcx, |s, cx| {
        s.context_menu = None;
        cx.notify();
    });
    vcx.run_until_parked();

    session.update(&mut vcx, |s, cx| {
        s.command_palette_open = true;
        cx.notify();
    });
    vcx.run_until_parked();
    vcx.simulate_click(
        point(px(scrim_card_center.0), px(scrim_card_center.1)),
        Modifiers::default(),
    );
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.command_palette_open);
        assert!(s.inline_agent.is_none());
    });

    session.update(&mut vcx, |s, cx| {
        s.route_picker_open = true;
        cx.notify();
    });
    vcx.run_until_parked();
    vcx.simulate_click(
        point(
            px(picker_backdrop_card_center.0),
            px(picker_backdrop_card_center.1),
        ),
        Modifiers::default(),
    );
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.route_picker_open);
        assert!(s.inline_agent.is_none());
    });
}

#[test]
fn context_menu_bounds_flip_and_clamp_inside_viewport() {
    let layout = compute_layout(1440.0, 900.0, false, false);
    let normal = menu_rect(&layout, (400.0, 200.0), MENU_H);
    assert_eq!(normal, Rect::new(400.0, 200.0, MENU_W, MENU_H));

    let flipped = menu_rect(&layout, (1400.0, 860.0), MENU_H);
    assert_eq!(
        flipped,
        Rect::new(1400.0 - MENU_W, 860.0 - MENU_H, MENU_W, MENU_H)
    );
    assert!(flipped.right() <= layout.window.w);
    assert!(flipped.bottom() <= layout.window.h);

    let overflow = menu_rect(&layout, (1900.0, 1400.0), MENU_H);
    assert!(overflow.x >= 0.0 && overflow.right() <= layout.window.w);
    assert!(overflow.y >= 0.0 && overflow.bottom() <= layout.window.h);

    let negative = menu_rect(&layout, (-50.0, -30.0), MENU_H);
    assert_eq!(negative.x, 0.0);
    assert_eq!(negative.y, 0.0);
}

#[test]
fn overlay_lucide_icons_exist_in_bundled_assets() {
    let assets = akort_ui_kit::assets::AkortAssets;
    let mut icons = vec![
        "search",
        "layers",
        "arrow-right",
        "arrow-left-right",
        "git-pull-request",
        "git-branch",
        "folder-git-2",
        "monitor",
        "cpu",
        "play",
        "pause",
        "plus",
        "inbox",
        "x",
        "chevron-down",
        "chevron-right",
        "user-round",
        "shield-check",
        "info",
        "settings",
        "check",
        "circle-check",
        "circle-x",
        "rotate-ccw",
        theme::RECONNECTING.glyph,
    ];
    for stop_kind in [
        OperationalStopKind::Watcher,
        OperationalStopKind::Subtree,
        OperationalStopKind::SingleAgent,
    ] {
        for paused in [false, true] {
            for spec in context_menu_specs(false, true, stop_kind, paused, 0) {
                icons.push(spec.icon);
            }
        }
    }
    for name in icons {
        let path = components::icon_path(name);
        assert!(
            assets.load(&path).unwrap().is_some(),
            "missing bundled overlay icon: {path}"
        );
    }
}

#[test]
fn palette_selection_and_scope_cycling_behave_predictably() {
    assert_eq!(step_palette_index(0, 1, 3), 1);
    assert_eq!(step_palette_index(1, 1, 3), 2);
    assert_eq!(step_palette_index(2, 1, 3), 0);
    assert_eq!(step_palette_index(0, -1, 3), 2);
    assert_eq!(step_palette_index(0, 1, 0), 0);

    assert_eq!(active_scope("/slash-cmd"), (None, "/slash-cmd"));
    assert_eq!(active_scope("t: courier"), (Some("t:"), "courier"));
    assert_eq!(active_scope("T:courier"), (Some("t:"), "courier"));

    let mut query = "map".to_owned();
    cycle_palette_scope(&mut query, false);
    assert_eq!(query, "> map");
    cycle_palette_scope(&mut query, false);
    assert_eq!(query, "@ map");
    cycle_palette_scope(&mut query, false);
    assert_eq!(query, "# map");
    cycle_palette_scope(&mut query, false);
    assert_eq!(query, "t: map");
    cycle_palette_scope(&mut query, true);
    assert_eq!(query, "# map");
    cycle_palette_scope(&mut query, true);
    assert_eq!(query, "@ map");
    cycle_palette_scope(&mut query, true);
    assert_eq!(query, "> map");
    cycle_palette_scope(&mut query, true);
    assert_eq!(query, "map");
}

#[test]
fn recovery_outcome_badges_use_plain_human_labels() {
    assert_eq!(
        outcome_badge(Some(
            v1::RecoveryOutcomeStatus::RecoveryOutcomeResumed as i32
        ))
        .0,
        "Resumed"
    );
    assert_eq!(
        outcome_badge(Some(
            v1::RecoveryOutcomeStatus::RecoveryOutcomeStillPaused as i32
        ))
        .0,
        "Paused"
    );
    assert_eq!(
        outcome_badge(Some(
            v1::RecoveryOutcomeStatus::RecoveryOutcomeFailedRetryable as i32
        ))
        .0,
        "Needs retry"
    );
    assert_eq!(
        outcome_badge(Some(
            v1::RecoveryOutcomeStatus::RecoveryOutcomeSkipped as i32
        ))
        .0,
        "Skipped"
    );
    assert_eq!(outcome_badge(None).0, "Paused");
}

