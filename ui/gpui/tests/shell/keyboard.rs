use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{
    ACCOUNT_CLAUDE_MAX, ACCOUNT_CODEX_TEAM, AGENT_CLIENT, AGENT_COORDINATOR, AGENT_MAP_VIEW,
    AGENT_PR_WATCH, ENV_LOCAL, HARNESS_CLAUDE, HARNESS_CODEX, MISSION_LIVE, MODEL_CLAUDE_OPUS,
    POOL_CLAUDE, THREAD_MAP_VIEW,
};
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use akort_gpui::perf::{cull, layout_tree};
use akort_gpui::session::{
    DesktopSession, HandoffContextMode, HandoffTiming, ManagementView, MenuAnchor, PanelTab,
    StagedHandoff, bootstrap_store, default_context_mode,
};
use akort_gpui::text_input::input_for;
use akort_gpui::v1;
use akort_gpui::views::agent_chat::overlays::{
    MediaPreviewItem, is_media_overlay_open_for_window, open_lightbox_for_window,
};
use akort_gpui::views::agent_chat::{
    StagedComposerAttachment, stage_pasted_image, staged_attachments,
};
use akort_gpui::views::coordinator::coordinator_composer_focus_handle;
use akort_gpui::views::overlays::{MENU_H, is_lightbox_open_for_window, menu_rect};
use akort_gpui::views::popout::PopoutView;
use akort_gpui::views::shell::{ShellRegion, layout_for};
use akort_gpui::views::shortcuts::{TogglePalette, register_keybindings};
use akort_gpui::views::tree::{self, TreeViewState};
use akort_gpui::{RootView, TextInput, TextInputConfig, TextInputEvent, WindowKey};
use gpui::{
    AppContext as _, Entity, FocusHandle, Image, ImageFormat, Modifiers, TestAppContext,
    VisualContext as _, VisualTestContext, point, px, size,
};

use crate::harness::PNG_1X1;

struct Harness {
    session: Entity<DesktopSession>,
    root: Entity<RootView>,
    vcx: VisualTestContext,
}

fn open_root(cx: &mut TestAppContext) -> Harness {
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
    let (root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    Harness { session, root, vcx }
}

impl Harness {
    fn palette_open(&mut self) -> bool {
        self.session
            .read_with(&self.vcx, |s, _| s.command_palette_open)
    }

    fn query(&mut self) -> String {
        self.session
            .read_with(&self.vcx, |s, _| s.command_palette_query.clone())
    }

    fn palette_focused(&mut self) -> bool {
        let handle = self
            .root
            .read_with(&self.vcx, |r, _| r.palette_focus_handle().clone());
        self.vcx.update(|window, _| handle.is_focused(window))
    }

    fn root_focused(&mut self) -> bool {
        let handle = self
            .root
            .read_with(&self.vcx, |r, _| r.root_focus_handle().clone());
        self.vcx.update(|window, _| handle.is_focused(window))
    }

    fn focused_handle(&mut self) -> Option<FocusHandle> {
        self.vcx.update(|window, cx| window.focused(cx))
    }
}

#[gpui::test]
fn ctrl_k_opens_palette_with_focus_before_any_click(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    assert!(!h.palette_open());
    assert!(h.root_focused(), "root owns focus on first paint");

    h.vcx.simulate_keystrokes("ctrl-k");
    assert!(h.palette_open());
    assert!(h.palette_focused());

    h.vcx.simulate_input("rou");
    assert_eq!(h.query(), "rou");

    h.vcx.simulate_keystrokes("escape");
    assert!(!h.palette_open());
    assert_eq!(h.query(), "");
    assert!(!h.palette_focused());
    assert!(h.root_focused(), "focus returns to the root after Escape");
}

#[gpui::test]
fn toggle_palette_action_opens_palette_with_focus(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    h.vcx.dispatch_action(TogglePalette);
    h.vcx.run_until_parked();
    assert!(h.palette_open());
    assert!(h.palette_focused());

    h.vcx.dispatch_action(TogglePalette);
    h.vcx.run_until_parked();
    assert!(!h.palette_open());
    assert!(!h.palette_focused());
}

#[gpui::test]
fn ctrl_k_from_inline_chat_opens_palette_and_escape_keeps_chat(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    h.session.update(&mut h.vcx, |s, cx| {
        assert!(s.open_agent_inline_by_id(AGENT_CLIENT, cx));
    });
    h.vcx.run_until_parked();
    h.vcx.simulate_input("draft");

    h.vcx.simulate_keystrokes("ctrl-k");
    assert!(
        h.palette_open(),
        "Ctrl+K opens the palette over inline chat"
    );
    assert!(h.palette_focused());

    h.vcx.simulate_keystrokes("escape");
    assert!(!h.palette_open());
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.inline_agent.is_some(),
            "Escape must not close inline chat"
        );
        assert_eq!(s.window_registry.len(), 0);
    });
}

#[gpui::test]
fn ctrl_b_and_ctrl_digits_work_without_prior_click(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    let collapsed = |h: &mut Harness| h.session.read_with(&h.vcx, |s, _| s.sidebar_collapsed);
    let tab = |h: &mut Harness| h.session.read_with(&h.vcx, |s, _| s.active_tab);

    assert!(!collapsed(&mut h));
    h.vcx.simulate_keystrokes("ctrl-b");
    assert!(collapsed(&mut h));
    h.vcx.simulate_keystrokes("ctrl-b");
    assert!(!collapsed(&mut h));

    h.vcx.simulate_keystrokes("ctrl-2");
    assert_eq!(tab(&mut h), PanelTab::Grid);
    h.vcx.simulate_keystrokes("ctrl-3");
    assert_eq!(tab(&mut h), PanelTab::Plan);
    h.vcx.simulate_keystrokes("ctrl-6");
    assert_eq!(tab(&mut h), PanelTab::Details);
    h.vcx.simulate_keystrokes("ctrl-1");
    assert_eq!(tab(&mut h), PanelTab::Tree);
}

#[gpui::test]
fn ctrl_b_toggles_drawer_in_portrait(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    h.vcx.simulate_resize(size(px(900.0), px(1200.0)));
    h.vcx.run_until_parked();

    h.vcx.simulate_keystrokes("ctrl-b");
    h.session.read_with(&h.vcx, |s, _| {
        assert!(s.drawer_open);
        assert!(
            !s.sidebar_collapsed,
            "portrait toggles the drawer, not the rail"
        );
    });
    h.vcx.simulate_keystrokes("ctrl-b");
    h.session.read_with(&h.vcx, |s, _| assert!(!s.drawer_open));
}

#[gpui::test]
fn escape_unwinds_one_layer_per_press(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    h.vcx.simulate_resize(size(px(899.0), px(1200.0)));
    h.session.update(&mut h.vcx, |s, cx| {
        assert!(s.open_agent_inline_by_id(AGENT_CLIENT, cx));
        s.tree_focused_subtree = Some(AGENT_CLIENT.to_owned());
        s.set_drawer_open(true, cx);
        s.queue_editor_open = true;
        s.recovery_drawer_open = true;
        cx.notify();
    });
    h.vcx.run_until_parked();

    h.vcx.simulate_keystrokes("ctrl-shift-.");
    h.vcx.run_until_parked();

    h.session.update(&mut h.vcx, |s, cx| {
        s.command_palette_open = true;
        s.route_picker_open = true;
        s.new_thread_popover_open = true;
        s.account_popover_open = true;
        s.open_context_menu_in_window(AGENT_CLIENT.to_owned(), (100.0, 100.0), None, cx);
    });
    h.vcx.run_until_parked();

    let snapshot_layers = |h: &mut Harness| {
        h.session.read_with(&h.vcx, |s, _| {
            (
                s.context_menu.is_some(),
                s.account_popover_open,
                s.new_thread_popover_open,
                s.route_picker_open,
                s.command_palette_open,
                s.recovery_drawer_open,
                s.queue_editor_open,
                s.drawer_open,
                s.inline_agent.is_some(),
                s.tree_focused_subtree.is_some(),
                s.selected_agent_id.is_some(),
            )
        })
    };
    assert_eq!(
        snapshot_layers(&mut h),
        (
            true, true, true, true, true, true, true, true, true, true, true
        )
    );

    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, true, true, true, true, true, true, true, true, true, true
        ),
        "1: context menu"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, true, true, true, true, true, true, true, true, true
        ),
        "2: account popover"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, true, true, true, true, true, true, true, true
        ),
        "3: new thread popover"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, false, true, true, true, true, true, true, true
        ),
        "4: route picker"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, false, false, true, true, true, true, true, true
        ),
        "5: command palette"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, false, false, true, true, true, true, true, true
        ),
        "6: shell dropdown closes before recovery drawer while inline chat stays open"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, false, false, false, true, true, true, true, true
        ),
        "7: recovery drawer"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, false, false, false, false, true, true, true, true
        ),
        "8: queue editor"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, false, false, false, false, false, true, true, true
        ),
        "9: portrait sidebar drawer closes while inline chat stays open"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, false, false, false, false, false, false, true, true
        ),
        "10: inline agent chat closes when no overlay remains"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, false, false, false, false, false, false, false, true
        ),
        "11: focused subtree"
    );
    h.vcx.simulate_keystrokes("escape");
    assert_eq!(
        snapshot_layers(&mut h),
        (
            false, false, false, false, false, false, false, false, false, false, false
        ),
        "12: selected agent"
    );

    h.session.update(&mut h.vcx, |s, cx| {
        s.open_management(Some(ManagementView::Usage), cx);
        s.reopen_settings(cx);
    });
    h.vcx.run_until_parked();
    h.vcx.simulate_keystrokes("escape");
    h.session.read_with(&h.vcx, |s, _| {
        assert!(!s.settings_open, "13: settings closes first");
        assert!(s.active_management.is_some());
    });
    h.vcx.simulate_keystrokes("escape");
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.active_management.is_none(),
            "14: management view closes last"
        );
        assert_eq!(s.window_registry.len(), 0);
    });
}

#[gpui::test]
fn inline_composer_click_type_ctrl_k_escape_switch_tab_ctrl_k(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    let thread_id = h.session.update(&mut h.vcx, |s, cx| {
        assert!(s.open_agent_inline_by_id(AGENT_CLIENT, cx));
        s.inline_agent
            .as_ref()
            .expect("inline agent open")
            .thread_id
            .clone()
    });
    h.vcx.run_until_parked();

    let inline_input_pos = h.session.read_with(&h.vcx, |s, _| {
        let layout = layout_for(s, 1440.0, 900.0);
        point(
            px(layout.panel.x + layout.panel.w * 0.5),
            px(layout.panel.bottom() - 74.0),
        )
    });
    h.vcx.simulate_click(inline_input_pos, Modifiers::none());
    h.vcx.run_until_parked();
    assert!(
        !h.root_focused(),
        "clicking the inline composer moves focus off root"
    );
    let inline_focus = h
        .focused_handle()
        .expect("inline composer owns focus after click");

    h.vcx.simulate_input("hello");
    let draft = h
        .session
        .read_with(&h.vcx, |s, _| s.thread_draft(&thread_id));
    assert_eq!(
        draft, "hello",
        "typing into the focused inline composer updates the thread draft"
    );

    h.vcx.simulate_keystrokes("ctrl-k");
    assert!(
        h.palette_open(),
        "Ctrl+K opens palette from inline composer"
    );
    assert!(
        h.palette_focused(),
        "palette takes focus when opened over inline composer"
    );

    h.vcx.simulate_keystrokes("escape");
    assert!(!h.palette_open(), "Escape closes palette");
    assert!(!h.palette_focused());
    h.session.read_with(&h.vcx, |s, _| {
        assert!(s.inline_agent.is_some(), "Escape preserves inline chat");
    });
    assert_eq!(
        h.focused_handle(),
        Some(inline_focus),
        "Escape restores focus to the inline composer"
    );

    h.vcx.simulate_keystrokes("ctrl-2");
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.active_tab, PanelTab::Grid);
        assert!(s.inline_agent.is_none());
    });
    assert!(
        h.root_focused(),
        "switching tabs out of inline chat restores root focus instead of stranding focus on an unmounted composer"
    );

    h.vcx.simulate_keystrokes("ctrl-k");
    assert!(
        h.palette_open(),
        "Ctrl+K still opens Command Palette after switching away from focused inline chat"
    );
    assert!(h.palette_focused());
}

#[gpui::test]
fn context_menu_keyboard_nav_and_occlusion(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), (832.0, 468.0), None, cx);
    });
    h.vcx.run_until_parked();

    let selected_index = |h: &mut Harness| {
        h.session.read_with(&h.vcx, |s, _| {
            s.context_menu.as_ref().map(|menu| menu.selected_index)
        })
    };
    assert_eq!(selected_index(&mut h), Some(0));

    h.vcx.simulate_keystrokes("down");
    assert_eq!(selected_index(&mut h), Some(1));
    h.vcx.simulate_keystrokes("down");
    assert_eq!(selected_index(&mut h), Some(2));
    h.vcx.simulate_keystrokes("up");
    assert_eq!(selected_index(&mut h), Some(1));

    h.vcx.simulate_keystrokes("escape");
    assert_eq!(selected_index(&mut h), None, "Escape closes context menu");

    let (pr_watch_center, layout) = h.session.read_with(&h.vcx, |s, _| {
        let layout = layout_for(s, 1440.0, 900.0);
        let metrics = tree::metrics_for_layout(&layout);
        let root_id = s
            .coordinator_agent_id()
            .expect("mission has coordinator root");
        let topo = tree::build_topology_with_decks(
            &s.snapshot.agents,
            &root_id,
            s.tree_focused_subtree.as_deref(),
            &s.tree_expanded_decks,
            false,
            s.selected_agent_id.as_deref(),
            layout.mode,
        );
        let tree_layout = layout_tree(&topo.nodes, metrics);
        let camera = tree::effective_camera(&TreeViewState::default(), &layout, tree_layout.world);
        let visible = cull(
            &tree_layout,
            &camera,
            layout.panel_body.w,
            layout.panel_body.h,
        );
        let projected = tree::project_visible_cards(&tree_layout, &visible, &camera);
        let (_, rect) = projected
            .into_iter()
            .find(|(idx, _)| tree_layout.cards[*idx].id == AGENT_PR_WATCH)
            .expect("PR watch card is visible in default dense tree");
        (
            point(
                px(layout.panel_body.x + rect.x + rect.w * 0.5),
                px(layout.panel_body.y + rect.y + rect.h * 0.5),
            ),
            layout,
        )
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), (200.0, 200.0), None, cx);
    });
    h.vcx.run_until_parked();
    h.vcx.simulate_click(pr_watch_center, Modifiers::none());
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.context_menu.is_none(),
            "backdrop click dismisses context menu"
        );
        assert!(
            s.inline_agent.is_none(),
            "context menu backdrop must occlude underlying PR watch Tree card"
        );
    });

    let anchor = (
        (f32::from(pr_watch_center.x) - 12.0).max(0.0),
        (f32::from(pr_watch_center.y) - 3.0).max(0.0),
    );
    let menu_bounds = menu_rect(&layout, anchor, MENU_H);
    let card_padding_hit = point(px(menu_bounds.x + 2.0), px(menu_bounds.y + 2.0));
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), anchor, None, cx);
    });
    h.vcx.run_until_parked();
    h.vcx.simulate_click(card_padding_hit, Modifiers::none());
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.inline_agent.is_none(),
            "context menu surface must occlude underlying PR watch Tree card"
        );
    });

    h.vcx.simulate_keystrokes("escape");
    h.vcx.simulate_click(pr_watch_center, Modifiers::none());
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(
            s.inline_agent.as_ref().map(|t| t.agent_id.as_str()),
            Some(AGENT_PR_WATCH),
            "clicking PR watch when uncovered opens PR watch inline"
        );
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.back_to_tree(cx);
        s.open_context_menu_in_window(AGENT_MAP_VIEW.to_owned(), (200.0, 200.0), None, cx);
    });
    h.vcx.run_until_parked();
    assert_eq!(selected_index(&mut h), Some(0));
    h.vcx.simulate_keystrokes("enter");
    h.session.read_with(&h.vcx, |s, _| {
        assert!(s.context_menu.is_none(), "Enter closes context menu");
        assert_eq!(
            s.inline_agent.as_ref().map(|t| t.agent_id.as_str()),
            Some(AGENT_MAP_VIEW),
            "Enter executes the selected context menu action (Open inline)"
        );
    });
}

#[gpui::test]
fn coordinator_composer_focus_type_and_ctrl_k(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    let (before_draft, coord_input_pos) = h.session.read_with(&h.vcx, |s, _| {
        let layout = layout_for(s, 1440.0, 900.0);
        (
            s.composer_draft.clone(),
            point(
                px(layout.composer.x + layout.composer.w * 0.5),
                px(layout.composer.y + 18.0),
            ),
        )
    });

    h.vcx.simulate_click(coord_input_pos, Modifiers::none());
    h.vcx.run_until_parked();
    let coord_focus = h.vcx.update(|_, cx| coordinator_composer_focus_handle(cx));
    assert!(
        h.vcx.update(|window, _| coord_focus.is_focused(window)),
        "clicking Coordinator composer focuses it"
    );

    h.vcx.simulate_input("ship it");
    let after_draft = h.session.read_with(&h.vcx, |s, _| s.composer_draft.clone());
    assert_eq!(
        after_draft,
        format!("{before_draft}ship it"),
        "typing into the focused Coordinator composer updates composer_draft"
    );

    h.vcx.simulate_keystrokes("ctrl-k");
    assert!(
        h.palette_open(),
        "Ctrl+K opens Command Palette from focused Coordinator composer"
    );
    assert!(h.palette_focused());

    h.vcx.simulate_keystrokes("escape");
    assert!(!h.palette_open());
    assert!(
        h.vcx.update(|window, _| coord_focus.is_focused(window)),
        "Escape returns focus to the Coordinator composer"
    );

    h.vcx.simulate_keystrokes("ctrl-2");
    h.session
        .read_with(&h.vcx, |s, _| assert_eq!(s.active_tab, PanelTab::Grid));
    assert!(
        h.vcx.update(|window, _| coord_focus.is_focused(window)),
        "switching panel tabs in the same mission preserves Coordinator composer focus"
    );

    h.vcx.simulate_keystrokes("ctrl-k");
    assert!(h.palette_open());
    assert!(h.palette_focused());
}

#[gpui::test]
fn detached_context_menu_stays_scoped_to_originating_window(cx: &mut TestAppContext) {
    let h = open_root(cx);
    let session = h.session.clone();
    let mission_id = session.read_with(&h.vcx, |s, _| s.active_mission_id.clone());
    let (popout, popout_vcx) = cx.add_window_view(|window, cx| {
        PopoutView::new(session.clone(), WindowKey::tree(mission_id), window, cx)
    });
    let mut main_window = h.vcx;
    let mut popout_window = popout_vcx.clone();
    popout_window.simulate_resize(size(px(1100.0), px(820.0)));
    popout_window.run_until_parked();

    let main_window_id = main_window.update(|window, _| window.window_handle().window_id());
    let popout_window_id = popout_window.update(|window, _| window.window_handle().window_id());
    assert_ne!(main_window_id, popout_window_id);

    let target = session.read_with(&main_window, |s, _| {
        s.resolve_agent_target(AGENT_MAP_VIEW)
            .expect("map-view target resolves")
    });

    session.update(&mut popout_window, |s, cx| {
        s.open_context_menu_for_target_in_window(
            target.clone(),
            MenuAnchor::new(240.0, 220.0),
            Some(popout_window_id),
            cx,
        );
    });
    main_window.refresh().expect("refresh windows");
    main_window.run_until_parked();
    popout_window.run_until_parked();

    let menu_state = |vcx: &VisualTestContext| {
        session.read_with(vcx, |s, _| {
            s.context_menu
                .as_ref()
                .map(|menu| (menu.selected_index, menu.window_id))
        })
    };
    assert_eq!(menu_state(&main_window), Some((0, Some(popout_window_id))));
    assert!(
        !session.read_with(&main_window, |s, _| s.main_window_overlay_open()),
        "detached pop-out context menu must not demote main-window primary CTAs"
    );

    main_window.simulate_click(point(px(1436.0), px(883.0)), Modifiers::none());
    main_window.run_until_parked();
    assert_eq!(
        menu_state(&main_window),
        Some((0, Some(popout_window_id))),
        "main window must not render a backdrop for a pop-out context menu"
    );

    main_window.simulate_keystrokes("down");
    assert_eq!(
        menu_state(&main_window),
        Some((0, Some(popout_window_id))),
        "Down in main window must not drive a detached pop-out context menu"
    );
    main_window.simulate_keystrokes("escape");
    assert_eq!(
        menu_state(&main_window),
        Some((0, Some(popout_window_id))),
        "Escape in main window must not dismiss a detached pop-out context menu"
    );

    session.update(&mut main_window, |s, cx| {
        s.select_agent(Some(AGENT_CLIENT.to_owned()), cx);
    });
    main_window.run_until_parked();
    main_window.simulate_keystrokes("escape");
    assert_eq!(
        session.read_with(&main_window, |s, _| s.selected_agent_id.clone()),
        None,
        "Escape in main window still clears main-window selection"
    );
    assert_eq!(
        menu_state(&main_window),
        Some((0, Some(popout_window_id))),
        "clearing main-window selection on Escape must preserve detached pop-out context menu"
    );

    main_window.simulate_keystrokes("ctrl-k");
    assert!(session.read_with(&main_window, |s, _| s.command_palette_open));
    main_window.simulate_keystrokes("escape");
    assert!(
        !session.read_with(&main_window, |s, _| s.command_palette_open),
        "Escape in main window still unwinds its own Command Palette"
    );
    assert_eq!(
        menu_state(&main_window),
        Some((0, Some(popout_window_id))),
        "unwinding main-window palette must preserve the detached pop-out context menu"
    );

    popout_window.simulate_keystrokes("down");
    assert_eq!(
        menu_state(&popout_window),
        Some((1, Some(popout_window_id))),
        "Down in pop-out window advances its own context menu"
    );
    popout_window.simulate_keystrokes("escape");
    assert_eq!(
        menu_state(&popout_window),
        None,
        "Escape in pop-out window dismisses its own context menu"
    );

    session.update(&mut main_window, |s, cx| {
        s.open_context_menu_for_target_in_window(
            target,
            MenuAnchor::new(240.0, 220.0),
            Some(main_window_id),
            cx,
        );
    });
    main_window.refresh().expect("refresh windows");
    main_window.run_until_parked();
    popout_window.run_until_parked();
    assert_eq!(menu_state(&main_window), Some((0, Some(main_window_id))));

    popout_window.simulate_click(point(px(120.0), px(20.0)), Modifiers::none());
    popout_window.run_until_parked();
    assert_eq!(
        menu_state(&popout_window),
        Some((0, Some(main_window_id))),
        "pop-out window must not render a backdrop for a main-window context menu"
    );

    popout_window.simulate_keystrokes("down");
    assert_eq!(
        menu_state(&popout_window),
        Some((0, Some(main_window_id))),
        "Down in pop-out window must not drive a main-window context menu"
    );
    popout_window.simulate_keystrokes("escape");
    assert_eq!(
        menu_state(&popout_window),
        Some((0, Some(main_window_id))),
        "Escape in pop-out window must not dismiss a main-window context menu"
    );

    main_window.simulate_keystrokes("down");
    assert_eq!(
        menu_state(&main_window),
        Some((1, Some(main_window_id))),
        "Down in main window advances its own context menu"
    );
    main_window.simulate_keystrokes("escape");
    assert_eq!(
        menu_state(&main_window),
        None,
        "Escape in main window dismisses its own context menu"
    );

    main_window.simulate_keystrokes("ctrl-k");
    assert!(session.read_with(&main_window, |s, _| s.command_palette_open));
    popout
        .read_with(&popout_window, |view, _| view.local_state().clone())
        .update(&mut popout_window, |local, _| {
            local.tree.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
        });
    main_window.refresh().expect("refresh windows");
    main_window.run_until_parked();
    popout_window.run_until_parked();

    popout_window.simulate_keystrokes("escape");
    assert!(
        session.read_with(&main_window, |s, _| s.command_palette_open),
        "Escape in pop-out window must not dismiss main-window Command Palette"
    );
    let popout_selection = popout.read_with(&popout_window, |view, cx| {
        view.local_state().read(cx).tree.selected_agent_id.clone()
    });
    assert_eq!(
        popout_selection, None,
        "Escape in pop-out window still dismisses pop-out local selection"
    );

    main_window.simulate_keystrokes("escape");
    assert!(
        !session.read_with(&main_window, |s, _| s.command_palette_open),
        "Escape in main window dismisses Command Palette"
    );

    // Closing a detached pop-out window while its context menu is open clears that menu cleanly.
    let target_again = session.read_with(&main_window, |s, _| {
        s.resolve_agent_target(AGENT_MAP_VIEW)
            .expect("map-view target resolves")
    });
    session.update(&mut popout_window, |s, cx| {
        s.open_context_menu_for_target_in_window(
            target_again,
            MenuAnchor::new(240.0, 220.0),
            Some(popout_window_id),
            cx,
        );
    });
    assert_eq!(
        menu_state(&main_window),
        Some((0, Some(popout_window_id))),
        "detached menu opened before closing pop-out"
    );
    popout_window.update(|window, _| window.remove_window());
    main_window.run_until_parked();
    assert_eq!(
        menu_state(&main_window),
        None,
        "closing a detached pop-out clears any context menu owned by that window"
    );
}

#[gpui::test]
fn text_input_editing_shift_enter_newline_enter_submit_and_ctrl_enter_steer(
    cx: &mut TestAppContext,
) {
    let (standalone, svcx) = cx
        .add_window_view(|_window, cx| TextInput::new(TextInputConfig::composer("Composer…"), cx));
    let mut events = svcx.events(&standalone);
    svcx.update(|window, cx| {
        standalone.update(cx, |ti, cx| ti.focus(window, cx));
    });
    svcx.run_until_parked();

    svcx.simulate_input("alpha beta!");
    svcx.simulate_keystrokes("backspace");
    assert_eq!(
        standalone.read_with(svcx, |i, _| i.text().to_owned()),
        "alpha beta"
    );

    while events.try_recv().is_ok() {}
    svcx.simulate_keystrokes("shift-enter");
    assert_eq!(
        standalone.read_with(svcx, |i, _| i.text().to_owned()),
        "alpha beta\n"
    );
    let shift_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    assert_eq!(
        shift_events,
        vec![TextInputEvent::Change("alpha beta\n".into())],
        "Shift+Enter must insert a newline and never emit Submit or SecondarySubmit"
    );

    svcx.simulate_keystrokes("enter");
    let enter_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    assert_eq!(enter_events, vec![TextInputEvent::Submit]);

    let steer_key = if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    };
    svcx.simulate_keystrokes(steer_key);
    let steer_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    assert_eq!(steer_events, vec![TextInputEvent::SecondarySubmit]);

    let mut h = open_root(cx);
    let (rt, store) = h
        .session
        .read_with(&h.vcx, |s, _| (s.rt.clone(), s.store.clone()));
    h.session.update(&mut h.vcx, |s, cx| {
        assert!(s.open_agent_inline_by_id(AGENT_MAP_VIEW, cx));
    });
    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.transcript
                    .values()
                    .any(|item| item.thread_id == THREAD_MAP_VIEW)
            }),
        )
        .await
        .expect("inline map-view transcript arrives")
        .expect("store stream alive");
    });
    h.vcx.run_until_parked();

    let inline_input_pos = h.session.read_with(&h.vcx, |s, _| {
        let layout = layout_for(s, 1440.0, 900.0);
        point(
            px(layout.panel.x + layout.panel.w * 0.5),
            px(layout.panel.bottom() - 74.0),
        )
    });
    h.vcx.simulate_click(inline_input_pos, Modifiers::none());
    h.vcx.run_until_parked();

    let initial_queue = store
        .snapshot()
        .queue
        .values()
        .filter(|q| q.thread_id == THREAD_MAP_VIEW)
        .count();
    let initial_transcript = store
        .snapshot()
        .transcript
        .values()
        .filter(|t| t.thread_id == THREAD_MAP_VIEW)
        .count();

    h.vcx.simulate_input("first linex");
    h.vcx.simulate_keystrokes("backspace");
    h.vcx.simulate_keystrokes("shift-enter");
    h.vcx.run_until_parked();
    assert_eq!(
        h.session
            .read_with(&h.vcx, |s, _| s.thread_draft(THREAD_MAP_VIEW)),
        "first line\n",
        "Shift+Enter in live composer inserts newline"
    );
    assert_eq!(
        store
            .snapshot()
            .queue
            .values()
            .filter(|q| q.thread_id == THREAD_MAP_VIEW)
            .count(),
        initial_queue,
        "Shift+Enter must never enqueue or submit"
    );
    assert_eq!(
        store
            .snapshot()
            .transcript
            .values()
            .filter(|t| t.thread_id == THREAD_MAP_VIEW)
            .count(),
        initial_transcript,
        "Shift+Enter must never steer"
    );

    h.vcx.simulate_input("second line");
    assert_eq!(
        h.session
            .read_with(&h.vcx, |s, _| s.thread_draft(THREAD_MAP_VIEW)),
        "first line\nsecond line"
    );
    h.vcx.simulate_keystrokes("enter");
    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.queue.values().any(|q| {
                    q.thread_id == THREAD_MAP_VIEW && q.text_preview == "first line\nsecond line"
                })
            }),
        )
        .await
        .expect("Enter enqueues multi-line message in store")
        .expect("store stream alive");
    });
    h.vcx.run_until_parked();
    assert_eq!(
        h.session
            .read_with(&h.vcx, |s, _| s.thread_draft(THREAD_MAP_VIEW)),
        "",
        "draft clears after Enter submit receipt"
    );

    h.vcx.simulate_input("pivot to cached tiles");
    h.vcx.simulate_keystrokes(steer_key);
    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.transcript.values().any(|item| {
                    item.thread_id == THREAD_MAP_VIEW
                        && matches!(
                            item.body.as_ref(),
                            Some(v1::transcript_item::Body::Text(t)) if t.text == "pivot to cached tiles"
                        )
                })
            }),
        )
        .await
        .expect("Ctrl+Enter steers current turn via real store RPC")
        .expect("store stream alive");
    });
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_eq!(s.thread_draft(THREAD_MAP_VIEW), "");
    });
    store.close();
}

#[gpui::test]
fn ctrl_n_new_thread_popover_preserves_active_thread_dismisses_on_esc_and_creates_via_rpc(
    cx: &mut TestAppContext,
) {
    let mut h = open_root(cx);
    let (rt, store, initial_mission, initial_count) = h.session.update(&mut h.vcx, |s, cx| {
        s.set_composer_draft("keep current draft".to_owned(), cx);
        (
            s.rt.clone(),
            s.store.clone(),
            s.active_mission_id.clone(),
            s.snapshot.missions.len(),
        )
    });
    assert_eq!(initial_mission, MISSION_LIVE);

    h.vcx.simulate_keystrokes("ctrl-n");
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(s.new_thread_popover_open);
        assert_eq!(s.active_mission_id, MISSION_LIVE);
        assert_eq!(s.composer_draft, "keep current draft");
    });

    h.vcx.simulate_input("Temporary draft prompt");
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.active_mission_id, MISSION_LIVE);
        assert_eq!(s.composer_draft, "keep current draft");
    });

    h.vcx.simulate_keystrokes("escape");
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(!s.new_thread_popover_open);
        assert_eq!(s.active_mission_id, MISSION_LIVE);
        assert_eq!(s.composer_draft, "keep current draft");
        assert_eq!(s.snapshot.missions.len(), initial_count);
    });

    h.vcx.simulate_keystrokes("ctrl-n");
    h.vcx.run_until_parked();
    h.vcx.simulate_input("Ship offline tile cache");
    h.vcx.simulate_keystrokes("enter");
    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.missions
                    .values()
                    .any(|m| m.title.contains("Ship offline tile cache"))
            }),
        )
        .await
        .expect("created thread arrives via CreateMission RPC")
        .expect("store stream alive");
    });
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(!s.new_thread_popover_open);
        assert_eq!(s.last_error, None);
        assert_ne!(s.active_mission_id, MISSION_LIVE);
        assert!(
            s.active_mission()
                .is_some_and(|m| m.title.contains("Ship offline tile cache"))
        );
    });
    store.close();
}

#[gpui::test]
fn ctrl_m_route_picker_searches_auto_selects_context_mode_and_dispatches_handoff(
    cx: &mut TestAppContext,
) {
    assert_eq!(
        default_context_mode(HARNESS_CLAUDE, HARNESS_CLAUDE),
        HandoffContextMode::FullContext
    );
    assert_eq!(
        default_context_mode(HARNESS_CLAUDE, HARNESS_CODEX),
        HandoffContextMode::SmartSummary
    );

    let mut h = open_root(cx);
    let (rt, store) = h
        .session
        .read_with(&h.vcx, |s, _| (s.rt.clone(), s.store.clone()));

    h.vcx.simulate_keystrokes("ctrl-m");
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(s.route_picker_open);
        assert_eq!(
            s.route_picker_target_agent.as_deref(),
            Some(AGENT_COORDINATOR)
        );
    });

    // Coordinator starts pinned on Claude; searching another Claude route auto-selects Full context.
    h.vcx.simulate_input("claude opus max");
    h.vcx.simulate_keystrokes("enter");
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(!s.route_picker_open);
        let staged = s
            .staged_handoffs
            .get(AGENT_COORDINATOR)
            .expect("same-provider route staged for Coordinator");
        assert_eq!(staged.account_key, ACCOUNT_CLAUDE_MAX);
        assert_eq!(staged.context_mode, HandoffContextMode::FullContext);
    });

    // Cross-provider switch from Claude -> Codex auto-selects Smart summary.
    h.vcx.simulate_keystrokes("ctrl-m");
    h.vcx.run_until_parked();
    h.vcx.simulate_input("codex team");
    h.vcx.simulate_keystrokes("enter");
    h.vcx.run_until_parked();
    let staged = h.session.read_with(&h.vcx, |s, _| {
        assert!(!s.route_picker_open);
        s.staged_handoffs
            .get(AGENT_COORDINATOR)
            .expect("cross-provider route staged for Coordinator")
            .clone()
    });
    assert_eq!(staged.account_key, ACCOUNT_CODEX_TEAM);
    assert_eq!(staged.context_mode, HandoffContextMode::SmartSummary);

    // Sending the next message commits SetAgentRoute with SmartSummary (Compact) via real store RPC.
    let coord_target = h.session.read_with(&h.vcx, |s, _| {
        s.resolve_agent_target(AGENT_COORDINATOR)
            .expect("coordinator target")
    });
    h.session.update(&mut h.vcx, |s, cx| {
        StagedComposerAttachment::submit_for_target(s, &coord_target, "Continue on Codex", cx);
    });
    h.vcx.run_until_parked();
    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.pins
                    .get(AGENT_COORDINATOR)
                    .is_some_and(|p| p.account_key == ACCOUNT_CODEX_TEAM)
                    && snap.route_events.values().any(|ev| {
                        ev.agent_id == AGENT_COORDINATOR
                            && ev.to_account_key == ACCOUNT_CODEX_TEAM
                            && ev.kind == Some(v1::RouteEventKind::ManualSwitch as i32)
                    })
                    && snap.transcript.values().any(|item| {
                        matches!(
                            item.body.as_ref(),
                            Some(v1::transcript_item::Body::Handoff(h))
                                if h.to_account_key == ACCOUNT_CODEX_TEAM
                                    && h.context_policy == Some(v1::ContextPolicy::Compact as i32)
                        )
                    })
            }),
        )
        .await
        .expect("SetAgentRoute handoff committed in store")
        .expect("store stream alive");
    });
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        assert!(!s.staged_handoffs.contains_key(AGENT_COORDINATOR));
    });
    store.close();
}

#[gpui::test]
fn compact_sidebar_account_avatar_opens_anchored_popover_and_esc_dismisses(
    cx: &mut TestAppContext,
) {
    let mut h = open_root(cx);
    assert!(!h.session.read_with(&h.vcx, |s, _| s.account_popover_open));

    // Expanded rail footer Usage/Account button (#rail-usage, 4th of 5 flex_1 tiles) inside 232px Laptop rail at 1440x900: x=137..177, y=862..894.
    h.vcx
        .simulate_click(point(px(157.0), px(877.0)), Modifiers::none());
    h.vcx.run_until_parked();
    assert!(
        h.session.read_with(&h.vcx, |s, _| s.account_popover_open),
        "clicking sidebar Usage & Accounts footer icon opens anchored Account Popover"
    );

    h.vcx.simulate_keystrokes("escape");
    h.vcx.run_until_parked();
    assert!(
        !h.session.read_with(&h.vcx, |s, _| s.account_popover_open),
        "Escape dismisses Account Popover cleanly"
    );

    h.vcx.simulate_keystrokes("ctrl-b");
    h.vcx.run_until_parked();
    assert!(h.session.read_with(&h.vcx, |s, _| s.sidebar_collapsed));

    // Folded rail bottom avatar button (#folded-account-avatar): centered in 60px rail above 30px settings icon.
    h.vcx
        .simulate_click(point(px(30.0), px(839.0)), Modifiers::none());
    h.vcx.run_until_parked();
    assert!(
        h.session.read_with(&h.vcx, |s, _| s.account_popover_open),
        "clicking folded sidebar account avatar opens anchored Account Popover"
    );

    h.vcx.simulate_keystrokes("escape");
    h.vcx.run_until_parked();
    assert!(
        !h.session.read_with(&h.vcx, |s, _| s.account_popover_open),
        "Escape dismisses Account Popover opened from folded rail"
    );
}

#[gpui::test]
fn new_thread_popover_keeps_open_and_preserves_draft_edited_mid_submit(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    let (rt, store) = h
        .session
        .read_with(&h.vcx, |s, _| (s.rt.clone(), s.store.clone()));

    h.vcx.simulate_keystrokes("ctrl-n");
    h.vcx.run_until_parked();
    assert!(
        h.session
            .read_with(&h.vcx, |s, _| s.new_thread_popover_open)
    );

    h.vcx.simulate_input("First thread draft");
    h.vcx.simulate_keystrokes("enter");
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(s.new_thread_popover_open);
        assert!(
            s.new_thread_submitting,
            "current_thread tokio runtime keeps CreateMission in flight until driven"
        );
    });

    h.vcx.simulate_input(" — edited mid submit");
    h.vcx.run_until_parked();
    let new_thread_input = h.vcx.update(|_, cx| {
        input_for(
            "new-thread-prompt",
            TextInputConfig::composer("What do you want to work on? (optional)"),
            cx,
        )
    });
    assert_eq!(
        h.vcx
            .update(|_, cx| new_thread_input.read(cx).text().to_owned()),
        "First thread draft — edited mid submit"
    );

    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.missions
                    .values()
                    .any(|m| m.title.contains("First thread draft"))
            }),
        )
        .await
        .expect("first submission arrives via CreateMission RPC")
        .expect("store stream alive");
    });
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |_, cx| cx.notify());
    h.vcx.run_until_parked();

    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.new_thread_popover_open,
            "popover must remain open when prompt was edited while submission was in flight"
        );
        assert!(!s.new_thread_submitting);
        assert_eq!(s.active_mission_id, MISSION_LIVE);
        assert!(
            s.toasts
                .iter()
                .any(|t| t.title.as_ref() == "Thread created"),
            "expected Thread created toast, got {:?}",
            s.toasts
        );
    });
    assert_eq!(
        h.vcx
            .update(|_, cx| new_thread_input.read(cx).text().to_owned()),
        "First thread draft — edited mid submit",
        "newer mid-submit draft must stay intact after completion and subsequent renders"
    );

    h.vcx.simulate_keystrokes("enter");
    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.missions
                    .values()
                    .any(|m| m.title.contains("First thread draft — edited mid submit"))
            }),
        )
        .await
        .expect("edited draft submits cleanly as second thread")
        .expect("store stream alive");
    });
    h.vcx.run_until_parked();

    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            !s.new_thread_popover_open,
            "unchanged second submission closes popover cleanly"
        );
        assert!(!s.new_thread_submitting);
        assert!(
            s.active_mission()
                .is_some_and(|m| m.title.contains("First thread draft — edited mid submit"))
        );
    });
    assert_eq!(
        h.vcx
            .update(|_, cx| new_thread_input.read(cx).text().to_owned()),
        ""
    );

    store.close();
}

#[gpui::test]
fn create_empty_with_prefilled_text_closes_popover_and_selects_new_thread(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    let (rt, store) = h
        .session
        .read_with(&h.vcx, |s, _| (s.rt.clone(), s.store.clone()));
    let before_count = store.snapshot().missions.len();

    h.vcx.simulate_keystrokes("ctrl-n");
    h.vcx.run_until_parked();
    h.vcx
        .simulate_input("Prefilled text ignored by Create empty");
    h.vcx.run_until_parked();

    h.vcx.simulate_keystrokes("ctrl-shift-enter");
    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(move |snap| snap.missions.len() > before_count),
        )
        .await
        .expect("create empty thread arrives via CreateMission RPC")
        .expect("store stream alive");
    });
    h.vcx.run_until_parked();

    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            !s.new_thread_popover_open,
            "Create empty with prefilled text must close popover when draft was not edited mid-submit"
        );
        assert_ne!(
            s.active_mission_id, MISSION_LIVE,
            "Create empty must select the newly created thread"
        );
    });
    store.close();
}

#[gpui::test]
fn f6_cycles_shell_regions_and_shift_f6_reverses(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    assert_eq!(
        h.root.read_with(&h.vcx, |r, _| r.focused_region()),
        ShellRegion::Panel
    );

    h.vcx.simulate_keystrokes("f6");
    h.vcx.run_until_parked();
    assert_eq!(
        h.root.read_with(&h.vcx, |r, _| r.focused_region()),
        ShellRegion::Rail
    );

    h.vcx.simulate_keystrokes("f6");
    h.vcx.run_until_parked();
    assert_eq!(
        h.root.read_with(&h.vcx, |r, _| r.focused_region()),
        ShellRegion::Coordinator
    );
    let coord_focus = h.vcx.update(|_, cx| coordinator_composer_focus_handle(cx));
    assert_eq!(
        h.focused_handle(),
        Some(coord_focus),
        "F6 moving into Coordinator must focus the coordinator composer"
    );

    h.vcx.simulate_keystrokes("f6");
    h.vcx.run_until_parked();
    assert_eq!(
        h.root.read_with(&h.vcx, |r, _| r.focused_region()),
        ShellRegion::Panel
    );
    assert!(h.root_focused());

    h.vcx.simulate_keystrokes("shift-f6");
    h.vcx.run_until_parked();
    assert_eq!(
        h.root.read_with(&h.vcx, |r, _| r.focused_region()),
        ShellRegion::Coordinator
    );

    h.vcx.simulate_keystrokes("shift-f6");
    h.vcx.run_until_parked();
    assert_eq!(
        h.root.read_with(&h.vcx, |r, _| r.focused_region()),
        ShellRegion::Rail
    );

    // Management views hide Coordinator, so F6 cycles Rail <-> Panel directly.
    h.vcx.simulate_keystrokes("ctrl-shift-d");
    h.vcx.run_until_parked();
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.active_management),
        Some(ManagementView::Docs)
    );
    h.vcx.simulate_keystrokes("f6");
    h.vcx.run_until_parked();
    assert_eq!(
        h.root.read_with(&h.vcx, |r, _| r.focused_region()),
        ShellRegion::Panel
    );
    h.vcx.simulate_keystrokes("f6");
    h.vcx.run_until_parked();
    assert_eq!(
        h.root.read_with(&h.vcx, |r, _| r.focused_region()),
        ShellRegion::Rail
    );
}

#[gpui::test]
fn ctrl_shift_g_toggles_agent_pin_in_grid(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    h.session.update(&mut h.vcx, |s, cx| {
        s.select_agent(Some(AGENT_MAP_VIEW.to_owned()), cx);
    });
    h.vcx.run_until_parked();
    assert!(
        h.session
            .read_with(&h.vcx, |s, _| s.is_pinned_to_grid(AGENT_MAP_VIEW))
    );

    h.vcx.simulate_keystrokes("ctrl-shift-g");
    h.vcx.run_until_parked();
    assert!(
        !h.session
            .read_with(&h.vcx, |s, _| s.is_pinned_to_grid(AGENT_MAP_VIEW)),
        "Ctrl+Shift+G unpins an already-pinned selected agent"
    );

    h.vcx.simulate_keystrokes("ctrl-shift-g");
    h.vcx.run_until_parked();
    assert!(
        h.session
            .read_with(&h.vcx, |s, _| s.is_pinned_to_grid(AGENT_MAP_VIEW)),
        "Ctrl+Shift+G pins the selected agent back to Grid"
    );
}

#[gpui::test]
fn ctrl_f_searches_focused_record_and_focuses_docs_input(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    assert!(!h.palette_open());

    h.vcx.simulate_keystrokes("ctrl-f");
    h.vcx.run_until_parked();
    assert!(h.palette_open(), "Ctrl+F opens search on workspace");
    assert!(h.palette_focused());

    h.vcx.simulate_keystrokes("escape");
    h.vcx.run_until_parked();
    assert!(!h.palette_open());

    h.vcx.simulate_keystrokes("ctrl-shift-d");
    h.vcx.run_until_parked();
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.active_management),
        Some(ManagementView::Docs)
    );

    h.vcx.simulate_keystrokes("ctrl-f");
    h.vcx.run_until_parked();
    assert!(
        !h.palette_open(),
        "Ctrl+F inside Docs focuses Docs search instead of opening palette"
    );
    let docs_input = h.vcx.update(|_, cx| {
        input_for(
            "docs-search-query",
            TextInputConfig::single_line("Search docs…"),
            cx,
        )
    });
    assert!(
        h.vcx
            .update(|window, cx| docs_input.read(cx).is_focused(window)),
        "Docs search input must be focused by Ctrl+F"
    );
}

#[gpui::test]
fn docs_import_modal_design_inspector_and_lightbox_reverse_states(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    let win_id = h.vcx.window_handle().window_id();

    // Docs shortcut + toggle reverse state.
    h.vcx.simulate_keystrokes("ctrl-shift-d");
    h.vcx.run_until_parked();
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.active_management),
        Some(ManagementView::Docs)
    );

    // Lightbox registered in overlays.rs works over ManagementView::Docs and closes cleanly on Escape.
    let preview = MediaPreviewItem {
        id: "shot-docs".to_owned(),
        title: "shot-docs.png".to_owned(),
        media_type: "image/png".to_owned(),
        width: 800,
        height: 600,
        byte_size: 4096,
        image: None,
    };
    h.vcx
        .update(|_, cx| open_lightbox_for_window(None, preview, cx));
    h.vcx.refresh().expect("refresh after lightbox open");
    h.vcx.run_until_parked();
    assert!(
        h.vcx
            .update(|_, cx| is_lightbox_open_for_window(Some(win_id), true, cx))
    );
    h.vcx.simulate_keystrokes("escape");
    h.vcx.run_until_parked();
    assert!(
        !h.vcx
            .update(|_, cx| is_media_overlay_open_for_window(None, cx)),
        "Escape must close lightbox first"
    );
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.active_management),
        Some(ManagementView::Docs),
        "Escape closing lightbox must preserve Docs surface underneath"
    );

    // Toggle Docs off.
    h.vcx.simulate_keystrokes("ctrl-shift-d");
    h.vcx.run_until_parked();
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.active_management),
        None
    );

    // Import modal: open via Ctrl+Shift+I, close via Escape, reopen and close via backdrop click.
    h.vcx.simulate_keystrokes("ctrl-shift-i");
    h.vcx.run_until_parked();
    assert!(h.session.read_with(&h.vcx, |s, _| s.import_modal_open));
    h.vcx.simulate_keystrokes("escape");
    h.vcx.run_until_parked();
    assert!(!h.session.read_with(&h.vcx, |s, _| s.import_modal_open));

    h.vcx.simulate_keystrokes("ctrl-shift-i");
    h.vcx.run_until_parked();
    assert!(h.session.read_with(&h.vcx, |s, _| s.import_modal_open));
    h.vcx
        .simulate_click(point(px(10.0), px(10.0)), Modifiers::default());
    h.vcx.run_until_parked();
    assert!(
        !h.session.read_with(&h.vcx, |s, _| s.import_modal_open),
        "backdrop scrim click must close Import modal"
    );

    // Design Inspector shortcut + return to Tree.
    h.vcx.simulate_keystrokes("ctrl-shift-e");
    h.vcx.run_until_parked();
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.active_tab),
        PanelTab::Details
    );
    h.vcx.simulate_keystrokes("ctrl-1");
    h.vcx.run_until_parked();
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.active_tab),
        PanelTab::Tree
    );
}

#[gpui::test]
fn command_palette_queries_live_search_service_with_single_flight(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    let rt = h.session.read_with(&h.vcx, |s, _| s.rt.clone());

    h.vcx.simulate_keystrokes("ctrl-k");
    h.vcx.run_until_parked();
    h.vcx.simulate_input("map");
    for _ in 0..16 {
        rt.block_on(tokio::task::yield_now());
        h.vcx.run_until_parked();
    }

    h.session.read_with(&h.vcx, |s, _| {
        assert!(!s.palette_search_loading);
        assert_eq!(s.palette_search_error, None);
        assert!(
            s.palette_search_hits
                .iter()
                .any(|hit| hit.r#ref.as_ref().is_some_and(|r| r.id == AGENT_MAP_VIEW)),
            "SearchService must return live Map view hit, got: {:?}",
            s.palette_search_hits
        );
    });

    // Rapid follow-up edits coalesce via single-flight and settle on the latest query.
    h.session.update(&mut h.vcx, |s, cx| {
        s.command_palette_query = "co".to_owned();
        s.schedule_palette_search(cx);
        s.command_palette_query = "courier".to_owned();
        s.schedule_palette_search(cx);
    });
    for _ in 0..24 {
        rt.block_on(tokio::task::yield_now());
        h.vcx.run_until_parked();
    }
    h.session.read_with(&h.vcx, |s, _| {
        assert!(!s.palette_search_loading);
        assert_eq!(s.palette_search_error, None);
        assert!(
            s.palette_search_hits
                .iter()
                .any(|hit| hit.r#ref.as_ref().is_some_and(|r| r.id == MISSION_LIVE)),
            "coalesced SearchService query must resolve to live courier thread hit"
        );
    });

    h.vcx.simulate_keystrokes("escape");
    h.vcx.run_until_parked();
    assert!(!h.palette_open());
}

#[gpui::test]
fn f904_attachment_send_trims_text_and_honors_staged_handoff(cx: &mut TestAppContext) {
    let mut h = open_root(cx);
    let (rt, store) = h
        .session
        .read_with(&h.vcx, |s, _| (s.rt.clone(), s.store.clone()));

    let target = h.session.read_with(&h.vcx, |s, _| {
        s.resolve_agent_target(AGENT_PR_WATCH)
            .expect("idle PR watch agent present")
    });
    let thread_id = target.thread_id.clone();
    let stage = |h: &mut Harness| {
        h.vcx.update(|_, cx| {
            let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
            stage_pasted_image(&thread_id, &png, cx).expect("stage png");
        });
    };
    stage(&mut h);

    let handoff = StagedHandoff {
        target_route: v1::RouteTarget {
            environment_id: ENV_LOCAL.to_owned(),
            harness_key: HARNESS_CLAUDE.to_owned(),
            model_key: MODEL_CLAUDE_OPUS.to_owned(),
            pool_key: POOL_CLAUDE.to_owned(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        },
        account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
        context_mode: HandoffContextMode::SmartSummary,
        timing: HandoffTiming::AfterCurrentTurn,
        display_label: "Claude Opus (Max)".to_owned(),
    };

    h.session.update(&mut h.vcx, |s, cx| {
        s.staged_handoffs
            .insert(AGENT_PR_WATCH.to_owned(), handoff.clone());
        s.set_thread_draft(&thread_id, "   inspect attached png   ".to_owned(), cx);
        StagedComposerAttachment::submit_for_target(s, &target, "   inspect attached png   ", cx);
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !store
        .snapshot()
        .pins
        .get(AGENT_PR_WATCH)
        .is_some_and(|p| p.account_key == ACCOUNT_CLAUDE_MAX)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "staged handoff repins agent before attachment send"
        );
        rt.block_on(tokio::task::yield_now());
        h.vcx.run_until_parked();
    }
    for _ in 0..16 {
        rt.block_on(tokio::task::yield_now());
        h.vcx.run_until_parked();
    }

    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        assert!(
            !s.staged_handoffs.contains_key(AGENT_PR_WATCH),
            "staged handoff must be consumed on successful attachment send"
        );
        assert_eq!(s.thread_draft(&thread_id), "");
        assert!(
            s.toasts
                .iter()
                .any(|t| t.title.as_ref() == "Switched to Claude Opus (Max) and sent"),
            "expected handoff confirmation toast, got {:?}",
            s.toasts
        );
    });

    // Verify trimmed message body reached the thread (not untrimmed leading/trailing spaces).
    fn item_text(item: &v1::TranscriptItem) -> Option<&str> {
        match item.body.as_ref() {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.as_str()),
            _ => None,
        }
    }
    let raw_bytes = rt.block_on(async {
        store.open_interest(akort_client::InterestSpec {
            interest_id: "f904-transcript".to_owned(),
            collection: akort_client::Collection::Transcript,
            target: v1::Target {
                thread_id: Some(thread_id.clone()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 200,
        });
        let tid = thread_id.clone();
        let tx = tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(move |snap| {
                snap.transcript.values().any(|item| {
                    item.thread_id == tid
                        && item_text(item).is_some_and(|t| t.contains("inspect attached png"))
                })
            }),
        )
        .await
        .expect("transcript item arrives")
        .expect("store alive");
        tx.transcript
            .values()
            .filter(|item| item.thread_id == thread_id)
            .filter_map(|item| item_text(item).map(str::to_owned))
            .collect::<Vec<_>>()
    });
    assert!(
        raw_bytes.iter().any(|text| text == "inspect attached png"),
        "expected exact trimmed text in transcript, got {raw_bytes:?}"
    );

    // Failure path: a refused route switch restores the handoff, the draft and the attachment.
    let mut refused = handoff;
    refused.target_route.model_key = "model-missing".to_owned();
    refused.account_key = "account-missing".to_owned();
    stage(&mut h);
    h.session.update(&mut h.vcx, |s, cx| {
        s.staged_handoffs.insert(AGENT_PR_WATCH.to_owned(), refused);
        s.set_thread_draft(&thread_id, "  keep me  ".to_owned(), cx);
        StagedComposerAttachment::submit_for_target(s, &target, "  keep me  ", cx);
    });
    for _ in 0..16 {
        rt.block_on(tokio::task::yield_now());
        h.vcx.run_until_parked();
    }
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("switch route:")),
            "unexpected error: {:?}",
            s.last_error
        );
        assert!(
            s.staged_handoffs.contains_key(AGENT_PR_WATCH),
            "failed attachment send must restore staged handoff"
        );
        assert_eq!(s.thread_draft(&thread_id), "  keep me  ");
    });
    let kept = h
        .vcx
        .update(|_, cx| staged_attachments(&thread_id, cx).len());
    assert_eq!(kept, 1, "failed send must restore the attachment");

    store.close();
}
