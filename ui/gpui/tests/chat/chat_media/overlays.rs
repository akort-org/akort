use akort_gpui::session::DesktopSession;
use akort_gpui::views::agent_chat::overlays;
use akort_ui_session::test_support::shadow_session;
use gpui::TestAppContext;

fn item(id: &str, width: u32, height: u32) -> overlays::MediaPreviewItem {
    overlays::MediaPreviewItem {
        id: id.to_owned(),
        title: format!("{id}.png"),
        media_type: "image/png".to_owned(),
        width,
        height,
        byte_size: 1024,
        image: None,
    }
}

#[test]
fn lightbox_zoom_and_pan_stay_clamped_and_nan_safe() {
    let mut lightbox = overlays::LightboxState::new(item("before", 400, 300));
    assert_eq!(lightbox.zoom, 1.0);
    assert_eq!(lightbox.zoom_percent(), 100);

    assert_eq!(overlays::LightboxState::clamp_zoom(f32::NAN), 1.0);
    assert_eq!(
        overlays::LightboxState::clamp_zoom(-5.0),
        overlays::LIGHTBOX_MIN_ZOOM
    );
    assert_eq!(
        overlays::LightboxState::clamp_zoom(100.0),
        overlays::LIGHTBOX_MAX_ZOOM
    );
    assert_eq!(
        overlays::LightboxState::clamp_zoom(f32::INFINITY),
        overlays::LIGHTBOX_MAX_ZOOM
    );
    assert_eq!(
        overlays::LightboxState::clamp_zoom(f32::NEG_INFINITY),
        overlays::LIGHTBOX_MIN_ZOOM
    );

    lightbox.set_zoom(0.01);
    assert_eq!(lightbox.zoom, 0.25);
    assert_eq!(lightbox.zoom_percent(), 25);
    lightbox.set_zoom(99.0);
    assert_eq!(lightbox.zoom, 8.0);
    assert_eq!(lightbox.zoom_percent(), 800);
    lightbox.set_zoom(f32::NAN);
    assert_eq!(lightbox.zoom, 1.0);
    lightbox.set_zoom(f32::INFINITY);
    assert_eq!(lightbox.zoom, 8.0);
    lightbox.set_zoom(f32::NEG_INFINITY);
    assert_eq!(lightbox.zoom, 0.25);

    lightbox.reset();
    for _ in 0..20 {
        lightbox.zoom_in();
    }
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MAX_ZOOM);
    for _ in 0..60 {
        lightbox.zoom_out();
    }
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MIN_ZOOM);

    lightbox.reset();
    lightbox.zoom_by_wheel(120.0);
    assert!(lightbox.zoom > 1.0 && lightbox.zoom <= overlays::LIGHTBOX_MAX_ZOOM);
    let before_invalid = lightbox.zoom;
    lightbox.zoom_by_wheel(f32::NAN);
    assert_eq!(lightbox.zoom, before_invalid);
    lightbox.zoom_by_wheel(f32::INFINITY);
    assert_eq!(lightbox.zoom, before_invalid);
    lightbox.zoom_by_wheel(0.0);
    assert_eq!(lightbox.zoom, before_invalid);
    lightbox.zoom_by_wheel(50_000.0);
    assert!(lightbox.zoom <= overlays::LIGHTBOX_MAX_ZOOM);
    lightbox.zoom_by_wheel(5_000.0);
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MAX_ZOOM);
    lightbox.zoom_by_wheel(-50_000.0);
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MIN_ZOOM);
    lightbox.zoom_by_wheel(5_000.0);
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MAX_ZOOM);

    lightbox.reset();
    assert_eq!(lightbox.pan_bounds(), (0.0, 0.0));
    lightbox.pan_by(10_000.0, -10_000.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (0.0, 0.0));

    lightbox.set_zoom(2.0);
    let (max_x, max_y) = lightbox.pan_bounds();
    assert!(max_x > 0.0 && max_y > 0.0);
    lightbox.pan_by(10_000.0, -10_000.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (max_x, -max_y));
    lightbox.pan_by(f32::NAN, 0.0);
    assert_eq!(lightbox.pan_x, max_x);
    assert!(lightbox.pan_x.abs() <= max_x && lightbox.pan_y.abs() <= max_y);

    lightbox.reset();
    lightbox.set_zoom(2.0);
    lightbox.drag_to(50.0, 50.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (0.0, 0.0));
    lightbox.begin_drag(100.0, 100.0);
    lightbox.drag_to(110.0, 90.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (10.0, -10.0));
    lightbox.drag_to(f32::NAN, 0.0);
    assert_eq!(lightbox.pan_x, 10.0);
    lightbox.drag_to(99_999.0, -99_999.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (max_x, -max_y));
    lightbox.end_drag();
    assert!(!lightbox.dragging);
    lightbox.drag_to(0.0, 0.0);
    assert_eq!(lightbox.pan_x, max_x);
}

#[test]
fn swipe_diff_split_is_clamped_nan_safe_and_swaps_sides() {
    let mut swipe = overlays::SwipeDiffState::new(item("before", 10, 10), item("after", 10, 10));
    assert_eq!(swipe.split, 0.5);
    assert_eq!(swipe.split_percent(), 50);
    assert_eq!(overlays::SwipeDiffState::clamp_split(f32::NAN), 0.5);
    assert_eq!(overlays::SwipeDiffState::clamp_split(f32::INFINITY), 1.0);
    assert_eq!(
        overlays::SwipeDiffState::clamp_split(f32::NEG_INFINITY),
        0.0
    );

    swipe.set_split(2.0);
    assert_eq!(swipe.split, 1.0);
    swipe.set_split(-1.0);
    assert_eq!(swipe.split, 0.0);
    swipe.set_split(f32::NAN);
    assert_eq!(swipe.split, 0.5);
    swipe.set_split(f32::INFINITY);
    assert_eq!(swipe.split, 1.0);
    swipe.set_split(f32::NEG_INFINITY);
    assert_eq!(swipe.split, 0.0);

    swipe.set_split(0.5);
    swipe.nudge(0.1);
    assert!((swipe.split - 0.6).abs() < 1e-5);
    swipe.nudge(f32::NAN);
    assert!((swipe.split - 0.6).abs() < 1e-5);
    swipe.nudge(f32::INFINITY);
    assert!((swipe.split - 0.6).abs() < 1e-5);
    swipe.nudge(10.0);
    assert_eq!(swipe.split, 1.0);

    swipe.split_from_pointer(250.0, 1000.0);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    swipe.split_from_pointer(250.0, 0.0);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    swipe.split_from_pointer(250.0, -10.0);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    swipe.split_from_pointer(250.0, f32::NAN);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    swipe.split_from_pointer(2_000.0, 1000.0);
    assert_eq!(swipe.split, 1.0);
    swipe.split_from_pointer(-10.0, 1000.0);
    assert_eq!(swipe.split, 0.0);
    assert_eq!(swipe.split_percent(), 0);

    swipe.swap();
    assert_eq!(swipe.before.id, "after");
    assert_eq!(swipe.after.id, "before");
    swipe.swap();
    assert_eq!(swipe.before.id, "before");
    assert_eq!(swipe.after.id, "after");
}

#[test]
fn lightbox_pan_allows_panning_small_image_at_800_percent() {
    let mut lightbox = overlays::LightboxState::new(item("icon", 64, 64));
    lightbox.set_zoom(overlays::LIGHTBOX_MAX_ZOOM);
    lightbox.pan_by(10_000.0, 10_000.0);
    assert!(
        lightbox.pan_x > 256.0 && lightbox.pan_y > 256.0,
        "small image at 800% must pan across scaled on-screen extent, got ({}, {})",
        lightbox.pan_x,
        lightbox.pan_y
    );
}

#[gpui::test]
fn overlays_are_isolated_per_window_and_clipped_host_handles_scrim_and_close_clicks(
    cx: &mut TestAppContext,
) {
    use gpui::{
        Context, InteractiveElement as _, IntoElement, Modifiers, MouseButton, ParentElement as _,
        Render, StatefulInteractiveElement as _, Styled as _, VisualContext as _, Window, div,
        point, px, size,
    };

    struct ShellLikeHost {
        session: gpui::Entity<DesktopSession>,
        panel_clicks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Render for ShellLikeHost {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let win_id = Some(window.window_handle().window_id());
            let overlay = self.session.update(cx, |_, cx| {
                overlays::render_active_media_overlay_for_window(win_id, 0.0, cx)
            });
            let panel_clicks = self.panel_clicks.clone();
            div()
                .flex()
                .flex_row()
                .size_full()
                .child(
                    div()
                        .relative()
                        .w(px(600.0))
                        .h_full()
                        .overflow_hidden()
                        .children(overlay),
                )
                .child(div().id("sibling-inline-panel").flex_1().h_full().on_click(
                    move |_, _, _| {
                        panel_clicks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    },
                ))
        }
    }

    let (.., session) = shadow_session(cx);
    let panel_clicks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let clicks_for_host = panel_clicks.clone();
    let session_for_host = session.clone();
    let (_host, vcx) = cx.add_window_view(move |_window, cx| {
        cx.observe(&session_for_host, |_, _, cx| cx.notify())
            .detach();
        ShellLikeHost {
            session: session_for_host,
            panel_clicks: clicks_for_host,
        }
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    let id_a = Some(vcx.window_handle().window_id());
    let win_b = cx.add_empty_window();
    let id_b = Some(win_b.window_handle().window_id());

    // Open overlay on window A: isolated from window B.
    vcx.update(|_, cx| {
        overlays::open_lightbox_for_window(id_a, item("win-a-shot", 800, 600), cx);
        assert!(overlays::is_media_overlay_open_for_window(id_a, cx));
        assert!(!overlays::is_media_overlay_open_for_window(id_b, cx));
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh 1");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh 2");
    vcx.run_until_parked();

    // Viewport must stay stable at 1440x900 (no self-shrinking feedback loop).
    let viewport = vcx.update(|_, cx| {
        cx.try_global::<overlays::ChatMediaOverlayState>()
            .and_then(|s| s.by_window.get(&id_a))
            .map(|e| e.viewport_size)
            .expect("viewport cached")
    });
    assert!(
        (viewport.0 - 1440.0).abs() < 1.0 && (viewport.1 - 900.0).abs() < 1.0,
        "expected stable 1440x900 viewport, got {viewport:?}"
    );

    // Clicking the scrim at (5, 5) closes the overlay.
    vcx.simulate_click(point(px(5.0), px(5.0)), Modifiers::default());
    vcx.run_until_parked();
    assert!(!vcx.update(|_, cx| overlays::is_media_overlay_open_for_window(id_a, cx)));

    // Re-open and click the close button on the right half (x > 600, over sibling panel).
    vcx.update(|_, cx| {
        overlays::open_lightbox_for_window(id_a, item("win-a-shot", 800, 600), cx);
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh 3");
    vcx.run_until_parked();
    // Lightbox occupies [24..1416] x [24..876]; header height is 40px, close button is at far right (px(12) padding, 24px button -> center ~(1392, 44)).
    vcx.simulate_mouse_down(
        point(px(1392.0), px(44.0)),
        MouseButton::Left,
        Modifiers::default(),
    );
    vcx.simulate_mouse_up(
        point(px(1392.0), px(44.0)),
        MouseButton::Left,
        Modifiers::default(),
    );
    vcx.run_until_parked();
    assert!(
        !vcx.update(|_, cx| overlays::is_media_overlay_open_for_window(id_a, cx)),
        "close button on right half of clipped 600px host must close the overlay"
    );
    assert_eq!(
        panel_clicks.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "clicks on the overlay must not bleed through to the sibling panel underneath"
    );
}

#[test]
fn lightbox_pan_bounds_track_viewport_not_raw_image_pixels_f894() {
    let mut small = overlays::LightboxState::new(item("small", 400, 300));
    let mut huge = overlays::LightboxState::new(item("huge", 4000, 3000));

    small.pan_by(10_000.0, -10_000.0);
    huge.pan_by(10_000.0, -10_000.0);
    assert_eq!(
        (small.pan_x, small.pan_y),
        (0.0, 0.0),
        "at 100% fit zoom the whole image fits inside the stage so pan must clamp to zero"
    );
    assert_eq!(
        (huge.pan_x, huge.pan_y),
        (0.0, 0.0),
        "large image at 100% fit zoom must not allow panning off-screen by raw image pixels"
    );

    small.set_zoom(2.0);
    huge.set_zoom(2.0);
    small.pan_by(10_000.0, -10_000.0);
    huge.pan_by(10_000.0, -10_000.0);
    assert!(
        (small.pan_x - huge.pan_x).abs() < 0.01 && (small.pan_y - huge.pan_y).abs() < 0.01,
        "same aspect ratio at same zoom must share viewport-derived pan bounds: small=({}, {}) vs huge=({}, {})",
        small.pan_x,
        small.pan_y,
        huge.pan_x,
        huge.pan_y
    );
    assert!(small.pan_x > 0.0 && small.pan_y < 0.0);

    let prev_bounds = small.pan_bounds();
    small.set_viewport_size(2048.0, 1536.0);
    let larger_bounds = small.pan_bounds();
    assert!(
        larger_bounds.0 > prev_bounds.0 && larger_bounds.1 > prev_bounds.1,
        "proportionally larger viewport scales display dimensions and pan bounds: prev={prev_bounds:?} larger={larger_bounds:?}"
    );
    small.pan_by(10_000.0, 10_000.0);
    small.set_viewport_size(640.0, 480.0);
    let smaller_bounds = small.pan_bounds();
    assert!(
        small.pan_x.abs() <= smaller_bounds.0 + 1e-4
            && small.pan_y.abs() <= smaller_bounds.1 + 1e-4,
        "shrinking viewport must re-clamp pan to the smaller viewport bounds"
    );
}

#[gpui::test]
fn media_overlay_restores_prior_focus_on_close_f894(cx: &mut TestAppContext) {
    use gpui::{
        Context, FocusHandle, InteractiveElement as _, IntoElement, Keystroke, Modifiers,
        ParentElement as _, Render, Styled as _, VisualContext as _, Window, div, point, px, size,
    };

    struct FocusHost {
        session: gpui::Entity<DesktopSession>,
        composer_focus: FocusHandle,
    }

    impl Render for FocusHost {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let win_id = Some(window.window_handle().window_id());
            let overlay = self.session.update(cx, |_, cx| {
                overlays::render_active_media_overlay_for_window(win_id, 0.0, cx)
            });
            div()
                .relative()
                .size_full()
                .child(
                    div()
                        .id("focus-host-composer")
                        .track_focus(&self.composer_focus)
                        .size_full(),
                )
                .children(overlay)
        }
    }

    let (.., session) = shadow_session(cx);
    let session_for_host = session.clone();
    let (host, vcx) = cx.add_window_view(move |_window, cx| {
        cx.observe(&session_for_host, |_, _, cx| cx.notify())
            .detach();
        FocusHost {
            session: session_for_host,
            composer_focus: cx.focus_handle(),
        }
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1200.0), px(800.0)));
    vcx.run_until_parked();

    let win_id = Some(vcx.window_handle().window_id());
    let composer_focus = host.read_with(&vcx, |h, _| h.composer_focus.clone());

    vcx.update(|window, cx| {
        window.focus(&composer_focus, cx);
        assert!(composer_focus.is_focused(window));
        overlays::open_lightbox_for_window(win_id, item("focus-shot", 800, 600), cx);
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh after open");
    vcx.run_until_parked();

    vcx.update(|window, _| {
        assert!(
            !composer_focus.is_focused(window),
            "lightbox must take focus while open"
        );
    });

    // Close via scrim click -> focus must return to composer.
    vcx.simulate_click(point(px(5.0), px(5.0)), Modifiers::default());
    vcx.run_until_parked();
    vcx.refresh().expect("refresh after scrim close");
    vcx.update(|window, cx| {
        assert!(!overlays::is_media_overlay_open_for_window(win_id, cx));
        assert!(
            composer_focus.is_focused(window),
            "closing lightbox via scrim must restore prior focus"
        );
    });

    // Re-open swipe diff and close via Escape -> focus must return to composer.
    vcx.update(|window, cx| {
        assert!(composer_focus.is_focused(window));
        overlays::open_swipe_diff_for_window(
            win_id,
            item("before", 400, 300),
            item("after", 400, 300),
            cx,
        );
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh after swipe open");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.refresh().expect("refresh after escape close");
    vcx.update(|window, cx| {
        assert!(!overlays::is_media_overlay_open_for_window(win_id, cx));
        assert!(
            composer_focus.is_focused(window),
            "closing swipe diff via Escape must restore prior focus"
        );
    });
    let _ = Keystroke::parse("escape");
}
