//! A window with nothing to do draws no frame.

use std::sync::Arc;
use std::time::Duration;

use akort_gpui::components;
use akort_gpui::theme;
use akort_gpui::v1;
use gpui::{
    Animation, AnimationExt as _, Context, IntoElement, ParentElement, Render, TestAppContext,
    Window, div,
};

use super::startup::open_fresh_empty_root;

struct LoopingFrameControl {
    renders: u64,
}

impl Render for LoopingFrameControl {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.renders = self.renders.saturating_add(1);
        div().child(div().with_animation(
            "neg-ctrl-frame-loop",
            Animation::new(Duration::from_millis(400)).repeat(),
            |el, _| el,
        ))
    }
}

struct LoopingSteppedControl {
    renders: u64,
}

impl Render for LoopingSteppedControl {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.renders = self.renders.saturating_add(1);
        div().child(components::running_icon(
            "neg-ctrl-stepped-spinner",
            12.0,
            theme::RUNNING_DOT,
        ))
    }
}

#[gpui::test]
fn idle_shell_has_zero_continuous_repaints_over_ten_seconds(cx: &mut TestAppContext) {
    let (session, root, mut vcx) = open_fresh_empty_root(cx);
    session.update(&mut vcx, |s, cx| {
        s.open_management(None, cx);
        Arc::make_mut(&mut s.snapshot).update_status = Some(Arc::new(v1::UpdateStatus {
            current_version: "1.0.0".to_owned(),
            phase: Some(v1::UpdatePhase::Staging as i32),
            progress: Some(v1::UpdateProgress {
                downloaded_bytes: 40,
                total_bytes: 100,
            }),
            ..Default::default()
        }));
        cx.notify();
    });
    vcx.run_until_parked();

    let settled_frames = root.read_with(&vcx, |r, _| r.render_count());
    assert!(settled_frames >= 1, "shell must render at least once");

    for _ in 0..20 {
        let scheduled = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(
            scheduled, 0,
            "idle shell must schedule zero animation / next-frame callbacks"
        );
        vcx.executor().advance_clock(Duration::from_millis(500));
        vcx.run_until_parked();
    }
    let after_idle = root.read_with(&vcx, |r, _| r.render_count());
    assert_eq!(
        after_idle, settled_frames,
        "idle shell must emit zero continuous repaint frames over 10s"
    );

    // One explicit state mutation renders cleanly and then settles right back to 0 idle frames.
    session.update(&mut vcx, |s, cx| s.toggle_sidebar(cx));
    vcx.run_until_parked();
    let after_toggle = root.read_with(&vcx, |r, _| r.render_count());
    assert!(
        after_toggle > settled_frames,
        "deliberate state change must render"
    );
    for _ in 0..20 {
        let scheduled = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(
            scheduled, 0,
            "settled shell must schedule zero animation / next-frame callbacks"
        );
        vcx.executor().advance_clock(Duration::from_millis(500));
        vcx.run_until_parked();
    }
    assert_eq!(
        root.read_with(&vcx, |r, _| r.render_count()),
        after_toggle,
        "shell must remain completely idle after state change settles"
    );

    // Negative control 1: unthrottled repeating with_animation schedules next-frame callbacks caught by simulate_next_frame().
    let (frame_loop, frame_vcx) = cx.add_window_view(|_, _| LoopingFrameControl { renders: 0 });
    let mut frame_vcx = frame_vcx.clone();
    frame_vcx.run_until_parked();
    let initial_frame_renders = frame_loop.read_with(&frame_vcx, |v, _| v.renders);
    let mut detected_callbacks = 0usize;
    for _ in 0..3 {
        detected_callbacks += frame_vcx.update(|window, cx| window.simulate_next_frame(cx));
        frame_vcx.run_until_parked();
    }
    assert!(
        detected_callbacks > 0,
        "negative control: simulate_next_frame must detect per-frame looping animation callbacks"
    );
    assert!(
        frame_loop.read_with(&frame_vcx, |v, _| v.renders) > initial_frame_renders,
        "negative control: per-frame looping animation must advance render count"
    );

    // Negative control 2: timer-driven stepped spinner (running_icon) is caught by advance_clock().
    let (stepped, stepped_vcx) = cx.add_window_view(|_, _| LoopingSteppedControl { renders: 0 });
    let stepped_vcx = stepped_vcx.clone();
    stepped_vcx.run_until_parked();
    let initial_stepped_renders = stepped.read_with(&stepped_vcx, |v, _| v.renders);
    for _ in 0..4 {
        stepped_vcx
            .executor()
            .advance_clock(Duration::from_millis(100));
        stepped_vcx.run_until_parked();
    }
    assert!(
        stepped.read_with(&stepped_vcx, |v, _| v.renders) > initial_stepped_renders,
        "negative control: stepped timer-driven spinner must advance render count"
    );
}
