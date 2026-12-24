//! Pointer and key input on the tree of a main window, with and without a pop-out beside it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_MAP_VIEW, AGENT_PR_WATCH, AGENT_ROUTE_REPLAY, ENV_LOCAL,
};
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use gpui::{
    AppContext as _, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton, PinchEvent,
    ScrollDelta, ScrollEvent, VisualContext as _, point, px, size,
};

use crate::RootView;
use crate::views::popout::PopoutView;
use akort_ui_kit::layout::compute_layout_with_split;
use akort_ui_kit::perf::{CAMERA_ZOOM_MAX, CAMERA_ZOOM_MIN, layout_tree};
use akort_ui_kit::repaint;
use akort_ui_kit::shortcuts::register_keybindings;
use akort_ui_session::session::{DesktopSession, WindowKey, bootstrap_store};
use akort_ui_work::tree::test_support::{
    card_facts, handle_surface_hover, main_camera, wave_status_label,
};
use akort_ui_work::tree::{
    TreeInteractionTarget, build_topology_with_decks, hover, metrics_for_layout,
};

#[gpui::test]
fn other_window_context_menu_never_freezes_hover_or_blocks_tree_keys(
    cx: &mut gpui::TestAppContext,
) {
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
    let session = cx
        .new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id.clone(), false, cx));

    let (_root, main_vcx) =
        cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let mut main_vcx = main_vcx.clone();
    main_vcx.simulate_resize(size(px(1440.0), px(900.0)));
    main_vcx.run_until_parked();
    let main_win_id = main_vcx.window_handle().window_id();

    let (_popout, popout_vcx) = cx.add_window_view(|window, cx| {
        PopoutView::new(session.clone(), WindowKey::tree(mission_id), window, cx)
    });
    let mut popout_vcx = popout_vcx.clone();
    popout_vcx.simulate_resize(size(px(1100.0), px(820.0)));
    popout_vcx.run_until_parked();
    let popout_win_id = popout_vcx.window_handle().window_id();

    // Context menu opened in pop-out must not freeze hover keepalive in the main window.
    session.update(&mut popout_vcx, |s, cx| {
        s.open_context_menu_in_window(
            AGENT_MAP_VIEW.to_owned(),
            (260.0, 220.0),
            Some(popout_win_id),
            cx,
        );
    });
    let session_notify_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let notify_counter = Arc::clone(&session_notify_count);
    let _observe_session = main_vcx.update(|_, cx| {
        cx.observe(&session, move |_, _| {
            notify_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
    });
    main_vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_surface_hover(
                s,
                &TreeInteractionTarget::MainWindow,
                AGENT_MAP_VIEW,
                true,
                true,
                window,
                cx,
            );
        });
    });
    // Hover enter delay (120ms) keeps tray closed until the timer elapses.
    main_vcx.update(|_, cx| {
        let slot = cx
            .default_global::<hover::TreeWindowRegistry>()
            .slot(main_win_id)
            .expect("main window hover slot");
        assert_eq!(slot.hover.active_agent(), None);
        assert_eq!(
            slot.hover.pending_enter_agent.as_deref(),
            Some(AGENT_MAP_VIEW)
        );
    });
    main_vcx
        .executor()
        .advance_clock(Duration::from_millis(hover::ENTER_DELAY_MS + 10));
    main_vcx.run_until_parked();
    main_vcx.update(|window, cx| {
        session.update(cx, |s, cx| {
            handle_surface_hover(
                s,
                &TreeInteractionTarget::MainWindow,
                AGENT_MAP_VIEW,
                true,
                false,
                window,
                cx,
            );
        });
    });
    main_vcx.update(|_, cx| {
        let slot = cx
            .default_global::<hover::TreeWindowRegistry>()
            .slot(main_win_id)
            .expect("main window hover slot");
        assert_eq!(slot.hover.active_agent(), Some(AGENT_MAP_VIEW));
        assert!(
            slot.hover.pending_close_gen.is_some(),
            "pop-out context menu must not suppress main window hover close grace"
        );
    });
    // Zero cross-window invalidation: hovering never notifies DesktopSession.
    assert_eq!(
        session_notify_count.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "hovering a tree card must not invalidate DesktopSession or sibling windows"
    );

    // Main-window tree selection change must not clobber the pop-out's open context menu.
    main_vcx.update(|_, cx| {
        session.update(cx, |s, cx| {
            TreeInteractionTarget::MainWindow.update(s, cx, |v| {
                v.selected_agent_id = Some(AGENT_PR_WATCH.to_owned());
            });
        });
    });
    session.read_with(&main_vcx, |s, _| {
        assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_PR_WATCH));
        assert_eq!(
            s.context_menu.as_ref().and_then(|m| m.window_id),
            Some(popout_win_id),
            "main window selection update must not close pop-out context menu"
        );
    });
}

#[gpui::test]
fn figma_input_physics_and_reveal_tween_behave_smoothly(cx: &mut gpui::TestAppContext) {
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
    let (_root, main_vcx) =
        cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let mut main_vcx = main_vcx.clone();
    main_vcx.simulate_resize(size(px(1440.0), px(900.0)));
    main_vcx.run_until_parked();
    let main_win_id = main_vcx.window_handle().window_id();

    // Wave status copy uses Batch / Waiting on copy with zero Barrier jargon.
    session.read_with(&main_vcx, |s, _| {
        let label = wave_status_label(s, AGENT_COORDINATOR);
        assert!(
            label.contains("Batch 3") && label.contains("Waiting on 4/6 leads"),
            "unexpected wave status copy: {label}"
        );
        assert!(!label.contains("Barrier") && !label.contains("Wave"));

        let coord_agent = s.agent(AGENT_COORDINATOR).expect("coordinator agent");
        let coord_compact = card_facts(AGENT_COORDINATOR, coord_agent, s, true);
        assert_eq!(coord_compact.summary, "4/6 leads");
        assert!((coord_compact.progress.expect("wave progress") - 4.0 / 6.0).abs() < 1e-6);

        // The watcher has no usage, team or transcript rows, so nothing may be claimed for it.
        let pr_watch_agent = s.agent(AGENT_PR_WATCH).expect("pr watch agent");
        let pr_watch = card_facts(AGENT_PR_WATCH, pr_watch_agent, s, false);
        assert_eq!(pr_watch.summary, "Watcher");
        assert_eq!((pr_watch.tokens, pr_watch.progress), (None, None));
    });

    let stage_pt = point(px(900.0), px(300.0));
    // Plain two-finger scroll pans without changing zoom.
    main_vcx.simulate_event(ScrollEvent {
        position: stage_pt,
        delta: ScrollDelta::Pixels(point(px(40.0), px(-30.0))),
        modifiers: Modifiers::none(),
        ..Default::default()
    });
    main_vcx.run_until_parked();
    let (zoom_after_pan, pan_after_pan) =
        session.read_with(&main_vcx, |s, _| (s.tree_zoom, s.tree_pan));
    assert!(session.read_with(&main_vcx, |s, _| s.tree_camera_custom));

    // Ctrl+scroll zooms around cursor within 0.15..=1.5.
    main_vcx.simulate_event(ScrollEvent {
        position: stage_pt,
        delta: ScrollDelta::Pixels(point(px(0.0), px(120.0))),
        modifiers: Modifiers::control(),
        ..Default::default()
    });
    main_vcx.run_until_parked();
    let zoom_after_ctrl = session.read_with(&main_vcx, |s, _| s.tree_zoom);
    assert!(
        zoom_after_ctrl > zoom_after_pan && zoom_after_ctrl <= CAMERA_ZOOM_MAX,
        "Ctrl+scroll should zoom in: {zoom_after_pan} -> {zoom_after_ctrl}"
    );

    // Trackpad pinch zooms around cursor within 0.15..=1.5.
    main_vcx.simulate_event(PinchEvent {
        position: stage_pt,
        delta: -0.25,
        ..Default::default()
    });
    main_vcx.run_until_parked();
    let zoom_after_pinch = session.read_with(&main_vcx, |s, _| s.tree_zoom);
    assert!(
        zoom_after_pinch < zoom_after_ctrl && zoom_after_pinch >= CAMERA_ZOOM_MIN,
        "pinch out should decrease zoom: {zoom_after_ctrl} -> {zoom_after_pinch}"
    );

    // Space+drag over an agent card pans instead of opening the card inline.
    let card_center = session.read_with(&main_vcx, |s, _| {
        let layout = compute_layout_with_split(
            1440.0,
            900.0,
            s.sidebar_collapsed,
            false,
            akort_ui_kit::layout::PORTRAIT_TOP_FRACTION,
        );
        let metrics = metrics_for_layout(&layout);
        let topo = build_topology_with_decks(
            &s.snapshot.agents,
            AGENT_COORDINATOR,
            None,
            &s.tree_expanded_decks,
            false,
            None,
            layout.mode,
        );
        let tl = layout_tree(&topo.nodes, metrics);
        let cam = main_camera(s, &layout, tl.world);
        let card = tl.card(AGENT_MAP_VIEW).expect("map view card visible");
        let (sx, sy) = cam.world_to_screen((card.rect.x, card.rect.y));
        point(
            px(layout.panel_body.x + sx + card.rect.w * cam.zoom * 0.5),
            px(layout.panel_body.y + sy + card.rect.h * cam.zoom * 0.5),
        )
    });
    main_vcx.update(|window, cx| {
        let handle = cx
            .default_global::<hover::TreeWindowRegistry>()
            .slot_mut(main_win_id)
            .focus_handle
            .clone()
            .expect("canvas focus handle");
        handle.focus(window, cx);
    });
    main_vcx.run_until_parked();
    main_vcx.simulate_event(KeyDownEvent {
        keystroke: Keystroke::parse("space").expect("space keystroke"),
        is_held: false,
        prefer_character_input: false,
    });
    main_vcx.simulate_mouse_down(card_center, MouseButton::Left, Modifiers::none());
    main_vcx.simulate_mouse_move(
        point(card_center.x + px(60.0), card_center.y + px(30.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    main_vcx.simulate_mouse_up(
        point(card_center.x + px(60.0), card_center.y + px(30.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    main_vcx.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("space").expect("space keystroke"),
    });
    main_vcx.run_until_parked();
    session.read_with(&main_vcx, |s, _| {
        assert!(
            s.inline_agent.is_none(),
            "Space+drag over agent card must pan, not open card inline"
        );
        assert_ne!(s.tree_pan, pan_after_pan);
    });

    // Middle-mouse drag over an agent card also pans without opening it inline.
    let pan_before_middle = session.read_with(&main_vcx, |s, _| s.tree_pan);
    main_vcx.simulate_mouse_down(card_center, MouseButton::Middle, Modifiers::none());
    main_vcx.simulate_mouse_move(
        point(card_center.x - px(45.0), card_center.y - px(20.0)),
        MouseButton::Middle,
        Modifiers::none(),
    );
    main_vcx.simulate_mouse_up(
        point(card_center.x - px(45.0), card_center.y - px(20.0)),
        MouseButton::Middle,
        Modifiers::none(),
    );
    main_vcx.run_until_parked();
    session.read_with(&main_vcx, |s, _| {
        assert!(
            s.inline_agent.is_none(),
            "Middle-mouse drag over agent card must pan, not open card inline"
        );
        assert_ne!(s.tree_pan, pan_before_middle);
    });

    // Holding Space then losing focus clears space_held cleanly.
    main_vcx.simulate_event(KeyDownEvent {
        keystroke: Keystroke::parse("space").expect("space keystroke"),
        is_held: false,
        prefer_character_input: false,
    });
    main_vcx.update(|window, cx| {
        assert!(
            cx.default_global::<hover::TreeWindowRegistry>()
                .slot_mut(main_win_id)
                .space_held
        );
        window.blur(cx);
    });
    main_vcx.run_until_parked();
    main_vcx.update(|_, cx| {
        assert!(
            !cx.default_global::<hover::TreeWindowRegistry>()
                .slot_mut(main_win_id)
                .space_held,
            "focus blur must clear space_held"
        );
    });

    // Reveal agent starts finite 180ms CameraTween under normal motion and snaps under reduce_motion.
    session.update(&mut main_vcx, |s, cx| {
        s.request_reveal_agent(AGENT_ROUTE_REPLAY.to_owned(), cx);
    });
    main_vcx.run_until_parked();
    main_vcx.update(|_, cx| {
        let slot = cx
            .default_global::<hover::TreeWindowRegistry>()
            .slot(main_win_id)
            .expect("main window slot");
        assert!(
            slot.camera_tween.is_some(),
            "request_reveal_agent should start a 180ms CameraTween"
        );
    });
    session.read_with(&main_vcx, |s, _| {
        assert_eq!(s.pending_reveal_agent, None);
        assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_ROUTE_REPLAY));
    });
    // Wait for the finite 180ms tween duration, then trigger a frame so it completes and commits.
    main_vcx.update(|window, cx| {
        let slot = cx
            .default_global::<hover::TreeWindowRegistry>()
            .slot_mut(main_win_id);
        if let Some(tween) = &mut slot.camera_tween {
            tween.started_at = Instant::now() - Duration::from_millis(250);
        }
        repaint::panel(window, cx);
    });
    main_vcx.run_until_parked();
    main_vcx.update(|_, cx| {
        let slot = cx
            .default_global::<hover::TreeWindowRegistry>()
            .slot(main_win_id)
            .expect("main window slot");
        assert!(
            slot.camera_tween.is_none(),
            "CameraTween must terminate cleanly once t >= 1.0"
        );
        assert!(
            slot.pending_camera_commit.is_none(),
            "completed CameraTween must commit final camera"
        );
    });

    main_vcx.update(|_, cx| cx.set_reduce_motion(true));
    session.update(&mut main_vcx, |s, cx| {
        s.request_reveal_agent(AGENT_PR_WATCH.to_owned(), cx);
    });
    main_vcx.run_until_parked();
    main_vcx.update(|_, cx| {
        let slot = cx
            .default_global::<hover::TreeWindowRegistry>()
            .slot(main_win_id)
            .expect("main window slot");
        assert!(
            slot.camera_tween.is_none(),
            "reduce_motion must snap reveal camera without starting a tween"
        );
    });
    session.read_with(&main_vcx, |s, _| {
        assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_PR_WATCH));
    });
}
