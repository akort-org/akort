//! Plan canvas zoom controls.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use super::PLAN_ZOOM_STEP;
use super::camera::{
    PlanCanvasRegistry, move_plan_camera, plan_effective_camera, plan_fit_camera, plan_zoom_at,
    start_plan_camera_tween,
};
use akort_ui_kit::components;
use akort_ui_kit::layout::Rect;
use akort_ui_kit::perf::Camera;
use akort_ui_kit::shortcuts;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

pub(super) fn render_plan_camera_controls(
    world: Rect,
    vp_w: f32,
    vp_h: f32,
    camera: Camera,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let center = (vp_w * 0.5, vp_h * 0.5);
    let pct = format!("{}%", (camera.zoom * 100.0).round() as i32);

    div()
        .absolute()
        .right(px(16.0))
        .bottom(px(14.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()),
        )
        .child(
            components::icon_button("plan-fit", "scan", false)
                .bg(theme::NAV)
                .border_color(theme::CARD_EDGE)
                .tooltip(components::tooltip_with_shortcut(
                    "Fit plan to view",
                    shortcuts::chord("0"),
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                    let to = plan_fit_camera(world, vp_w, vp_h);
                    start_plan_camera_tween(window, world, vp_w, vp_h, to, false, cx);
                })),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .h(px(28.0))
                .rounded(px(theme::radius::BTN))
                .bg(theme::NAV)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .id("plan-zoom-out")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(28.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::RAISED))
                        .tooltip(components::tooltip_with_shortcut(
                            "Zoom out",
                            shortcuts::chord("-"),
                        ))
                        .child(components::icon("minus", 12.0, theme::BODY))
                        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                                plan_zoom_at(cam, center, cam.zoom / PLAN_ZOOM_STEP);
                            });
                        })),
                )
                .child(
                    div()
                        .id("plan-zoom-reset")
                        .flex()
                        .items_center()
                        .justify_center()
                        .h_full()
                        .min_w(px(44.0))
                        .px(px(4.0))
                        .border_x_1()
                        .border_color(theme::HAIRLINE)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::RAISED))
                        .tooltip(components::text_tooltip("Reset zoom to 100%"))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            pct,
                        ))
                        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                            let win_id = window.window_handle().window_id();
                            let from = {
                                let slot =
                                    cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                                plan_effective_camera(slot, world, vp_w, vp_h)
                            };
                            let mut to = from;
                            plan_zoom_at(&mut to, center, 1.0);
                            start_plan_camera_tween(window, world, vp_w, vp_h, to, true, cx);
                        })),
                )
                .child(
                    div()
                        .id("plan-zoom-in")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(28.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::RAISED))
                        .tooltip(components::tooltip_with_shortcut(
                            "Zoom in",
                            shortcuts::chord("+"),
                        ))
                        .child(components::icon("plus", 12.0, theme::BODY))
                        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                                plan_zoom_at(cam, center, cam.zoom * PLAN_ZOOM_STEP);
                            });
                        })),
                ),
        )
        .into_any_element()
}
