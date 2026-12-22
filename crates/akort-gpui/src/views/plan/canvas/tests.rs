//! Canvas input, camera and run-ready behaviour.

use std::sync::Arc;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use gpui::{KeyDownEvent, KeyUpEvent, MouseButton, point, px};

use crate::perf::{CAMERA_ZOOM_MAX, CAMERA_ZOOM_MIN};
use crate::session::{DesktopSession, PanelTab, bootstrap_store};
use crate::views::plan::camera::PlanCanvasRegistry;
use crate::views::plan::dag::layout_plan_dag_from_snapshot;
use crate::views::plan::dag::tests::assert_dag_edges_clear_intervening_cards;

#[gpui::test]
fn plan_canvas_uses_real_snapshot_edges_shared_camera_and_run_ready_toast(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{
        AppContext as _, Keystroke, Modifiers, PinchEvent, ScrollDelta, ScrollEvent,
        VisualContext as _, size,
    };

    use crate::RootView;
    use crate::views::shortcuts::register_keybindings;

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
    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store, shadow, "shadow", mission_id, false, cx));
    session.update(cx, |s, cx| {
        s.set_tab(PanelTab::Plan, cx);
    });

    let (_root, main_vcx) =
        cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let mut main_vcx = main_vcx.clone();
    main_vcx.simulate_resize(size(px(1440.0), px(900.0)));
    main_vcx.run_until_parked();
    let main_win_id = main_vcx.window_handle().window_id();

    // Real snapshot plan_edges and node.title are projected cleanly with zero intervening intersections.
    session.read_with(&main_vcx, |s, _| {
        assert!(
            !s.snapshot.plan_edges.is_empty(),
            "Seam A must project real snapshot.plan_edges"
        );
        let dag = layout_plan_dag_from_snapshot(&s.snapshot.plan_nodes, &s.snapshot.plan_edges);
        assert_eq!(dag.nodes.len(), s.snapshot.plan_nodes.len());
        assert_eq!(dag.edges.len(), s.snapshot.plan_edges.len());
        assert_dag_edges_clear_intervening_cards(&dag);
        for node in s.snapshot.plan_nodes.values() {
            assert!(
                node.title.as_deref().is_some_and(|t| !t.is_empty()),
                "plan node {} must carry real title",
                node.id
            );
        }
    });

    let stage_pt = point(px(950.0), px(300.0));
    // Two-finger scroll pans the plan canvas without changing zoom.
    main_vcx.simulate_event(ScrollEvent {
        position: stage_pt,
        delta: ScrollDelta::Pixels(point(px(30.0), px(-20.0))),
        modifiers: Modifiers::none(),
        ..Default::default()
    });
    main_vcx.run_until_parked();
    let cam_after_pan = main_vcx.update(|_, cx| {
        let slot = cx
            .default_global::<PlanCanvasRegistry>()
            .slot_mut(main_win_id);
        assert!(slot.camera_custom);
        slot.camera
    });

    // Ctrl+scroll zooms around cursor within 0.15..=1.5.
    main_vcx.simulate_event(ScrollEvent {
        position: stage_pt,
        delta: ScrollDelta::Pixels(point(px(0.0), px(120.0))),
        modifiers: Modifiers::control(),
        ..Default::default()
    });
    main_vcx.run_until_parked();
    let cam_after_ctrl = main_vcx.update(|_, cx| {
        cx.default_global::<PlanCanvasRegistry>()
            .slot_mut(main_win_id)
            .camera
    });
    assert!(cam_after_ctrl.zoom > cam_after_pan.zoom && cam_after_ctrl.zoom <= CAMERA_ZOOM_MAX);

    // Trackpad pinch zooms around cursor within 0.15..=1.5.
    main_vcx.simulate_event(PinchEvent {
        position: stage_pt,
        delta: -0.2,
        ..Default::default()
    });
    main_vcx.run_until_parked();
    let cam_after_pinch = main_vcx.update(|_, cx| {
        cx.default_global::<PlanCanvasRegistry>()
            .slot_mut(main_win_id)
            .camera
    });
    assert!(cam_after_pinch.zoom < cam_after_ctrl.zoom && cam_after_pinch.zoom >= CAMERA_ZOOM_MIN);

    // Space+drag over canvas pans without opening an inline agent, and blur clears space_held.
    main_vcx.update(|window, cx| {
        let handle = cx
            .default_global::<PlanCanvasRegistry>()
            .slot_mut(main_win_id)
            .focus_handle
            .clone()
            .expect("plan focus handle");
        handle.focus(window, cx);
    });
    main_vcx.simulate_event(KeyDownEvent {
        keystroke: Keystroke::parse("space").expect("space"),
        is_held: false,
        prefer_character_input: false,
    });
    main_vcx.simulate_mouse_down(stage_pt, MouseButton::Left, Modifiers::none());
    main_vcx.simulate_mouse_move(
        point(stage_pt.x + px(40.0), stage_pt.y + px(25.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    main_vcx.simulate_mouse_up(
        point(stage_pt.x + px(40.0), stage_pt.y + px(25.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    main_vcx.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("space").expect("space"),
    });
    main_vcx.run_until_parked();
    let cam_after_drag = main_vcx.update(|_, cx| {
        let slot = cx
            .default_global::<PlanCanvasRegistry>()
            .slot_mut(main_win_id);
        assert!(!slot.space_held);
        slot.camera
    });
    assert_ne!(cam_after_drag.pan, cam_after_pinch.pan);

    // Middle-mouse drag pans the plan canvas cleanly.
    main_vcx.simulate_mouse_down(stage_pt, MouseButton::Middle, Modifiers::none());
    main_vcx.simulate_mouse_move(
        point(stage_pt.x - px(50.0), stage_pt.y - px(20.0)),
        MouseButton::Middle,
        Modifiers::none(),
    );
    main_vcx.simulate_mouse_up(
        point(stage_pt.x - px(50.0), stage_pt.y - px(20.0)),
        MouseButton::Middle,
        Modifiers::none(),
    );
    main_vcx.run_until_parked();
    let cam_after_mid = main_vcx.update(|_, cx| {
        cx.default_global::<PlanCanvasRegistry>()
            .slot_mut(main_win_id)
            .camera
    });
    assert_ne!(cam_after_mid.pan, cam_after_drag.pan);

    // Run ready wired to session.run_ready_lanes produces toast feedback on receipts/errors.
    session.update(&mut main_vcx, |s, cx| {
        s.run_ready_lanes(Vec::new(), cx);
    });
    for _ in 0..8 {
        rt.block_on(async {
            tokio::task::yield_now().await;
        });
        main_vcx.run_until_parked();
        if !session.read_with(&main_vcx, |s, _| s.toasts.is_empty()) {
            break;
        }
    }
    session.read_with(&main_vcx, |s, _| {
        assert!(
            !s.toasts.is_empty(),
            "run_ready_lanes must surface receipt or error toast feedback"
        );
    });
}
