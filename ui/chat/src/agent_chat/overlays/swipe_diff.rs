//! Draws the Before/After comparison.

use gpui::{
    AnyElement, ClickEvent, Context, CursorStyle, FocusHandle, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, StatefulInteractiveElement, Styled,
    WindowId, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::render::{
    icon_button, render_image_or_placeholder, stage_bounds_probe, viewport_tracker,
};
use super::state::SWIPE_NUDGE_STEP;
use super::{
    ChatMediaOverlayState, SwipeDiffState, capture_viewport, close_media_overlays_in_window,
    overlay_entry_mut,
};

pub(super) fn render_swipe_diff(
    window_id: Option<WindowId>,
    state: &SwipeDiffState,
    view_w: f32,
    view_h: f32,
    bump: f32,
    focus_handle: FocusHandle,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let before = state.before.clone();
    let after = state.after.clone();
    let split = SwipeDiffState::clamp_split(state.split);
    let percent = state.split_percent();
    let stage_w = (view_w - 48.0).max(1.0);
    let stage_h = ((view_h - 48.0) - 82.0).max(1.0);
    let clip_w = (stage_w * split).max(0.0);

    let after_layer = render_image_or_placeholder(&after, "After preview unavailable", bump);
    let before_layer = render_image_or_placeholder(&before, "Before preview unavailable", bump);

    let stage = div()
        .id("chat-media-swipe-stage")
        .relative()
        .flex_1()
        .w_full()
        .overflow_hidden()
        .cursor(CursorStyle::ResizeLeftRight)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                capture_viewport(window_id, window, cx);
                let (origin_x, width) = cx
                    .try_global::<ChatMediaOverlayState>()
                    .and_then(|state| state.by_window.get(&window_id))
                    .and_then(|entry| entry.stage_bounds)
                    .map_or((0.0, stage_w), |bounds| {
                        (f32::from(bounds.origin.x), f32::from(bounds.size.width))
                    });
                let local_x = f32::from(event.position.x) - origin_x;
                if let Some(swipe) = overlay_entry_mut(cx, window_id).swipe_diff.as_mut() {
                    swipe.dragging = true;
                    swipe.split_from_pointer(local_x, width);
                }
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(move |_, event: &MouseMoveEvent, _, cx| {
            let Some((dragging, origin_x, width, fallback_width)) = cx
                .try_global::<ChatMediaOverlayState>()
                .and_then(|state| state.by_window.get(&window_id))
                .and_then(|entry| {
                    entry.swipe_diff.as_ref().map(|swipe| {
                        let (origin_x, width) =
                            entry.stage_bounds.map_or((0.0, stage_w), |bounds| {
                                (f32::from(bounds.origin.x), f32::from(bounds.size.width))
                            });
                        (swipe.dragging, origin_x, width, stage_w)
                    })
                })
            else {
                return;
            };
            if !dragging {
                return;
            }
            let _ = fallback_width;
            if let Some(swipe) = overlay_entry_mut(cx, window_id).swipe_diff.as_mut() {
                if event.dragging() {
                    swipe.split_from_pointer(f32::from(event.position.x) - origin_x, width);
                } else {
                    swipe.dragging = false;
                }
            }
            cx.notify();
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |_, _, _, cx| {
                if let Some(swipe) = overlay_entry_mut(cx, window_id).swipe_diff.as_mut() {
                    swipe.dragging = false;
                }
                cx.notify();
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |_, _, _, cx| {
                if let Some(swipe) = overlay_entry_mut(cx, window_id).swipe_diff.as_mut() {
                    swipe.dragging = false;
                }
                cx.notify();
            }),
        )
        .child(stage_bounds_probe(window_id))
        .child(
            div()
                .absolute()
                .left(px(0.0))
                .top(px(0.0))
                .w(px(stage_w))
                .h(px(stage_h))
                .child(after_layer),
        )
        .child(
            div()
                .absolute()
                .left(px(0.0))
                .top(px(0.0))
                .w(px(clip_w))
                .h(px(stage_h))
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .left(px(0.0))
                        .top(px(0.0))
                        .w(px(stage_w))
                        .h(px(stage_h))
                        .child(before_layer),
                ),
        )
        .child(
            div()
                .absolute()
                .left(px(12.0))
                .top(px(10.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .bg(theme::PANEL.alpha(0.85))
                .child(components::metadata(
                    theme::size::TRAY_LABEL + bump,
                    "Before",
                )),
        )
        .child(
            div()
                .absolute()
                .right(px(12.0))
                .top(px(10.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .bg(theme::PANEL.alpha(0.85))
                .child(components::metadata(
                    theme::size::TRAY_LABEL + bump,
                    "After",
                )),
        )
        .child(
            div()
                .absolute()
                .left(px((clip_w - 1.0).max(0.0)))
                .top(px(0.0))
                .w(px(2.0))
                .h(px(stage_h))
                .bg(theme::ACCENT),
        )
        .child(
            div()
                .absolute()
                .left(px((clip_w - 14.0).max(0.0)))
                .top(px((stage_h * 0.5 - 14.0).max(0.0)))
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.0))
                .rounded(px(14.0))
                .bg(theme::PALETTE)
                .border_1()
                .border_color(theme::ACCENT)
                .child(components::icon("arrow-left-right", 13.0, theme::ACCENT)),
        );

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(48.0))
        .px(px(14.0))
        .gap(px(8.0))
        .border_b_1()
        .border_color(theme::LINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(components::icon("sliders-horizontal", 14.0, theme::ACCENT))
                .child(
                    components::title(theme::size::CHROME + bump, "Before / After".to_owned())
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_none()
                .child(
                    components::mono(theme::size::TRAY_LABEL, theme::MUTED, format!("{percent}%"))
                        .min_w(px(42.0)),
                )
                .child(
                    icon_button("chat-media-swipe-nudge-left", "minus", "Nudge left").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(swipe) =
                                overlay_entry_mut(cx, window_id).swipe_diff.as_mut()
                            {
                                swipe.nudge(-SWIPE_NUDGE_STEP);
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    icon_button("chat-media-swipe-reset", "rotate-ccw", "Reset to 50%").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(swipe) =
                                overlay_entry_mut(cx, window_id).swipe_diff.as_mut()
                            {
                                swipe.set_split(0.5);
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    icon_button("chat-media-swipe-nudge-right", "plus", "Nudge right").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(swipe) =
                                overlay_entry_mut(cx, window_id).swipe_diff.as_mut()
                            {
                                swipe.nudge(SWIPE_NUDGE_STEP);
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    components::secondary_button("chat-media-swipe-swap", "Swap")
                        .h(px(28.0))
                        .px(px(9.0))
                        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                        .child(components::icon("arrow-left-right", 12.0, theme::BODY))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(swipe) =
                                overlay_entry_mut(cx, window_id).swipe_diff.as_mut()
                            {
                                swipe.swap();
                            }
                            cx.notify();
                        })),
                )
                .child(
                    icon_button("chat-media-swipe-close", "x", "Close diff").on_click(cx.listener(
                        move |_, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            close_media_overlays_in_window(window_id, window, cx);
                            cx.notify();
                        },
                    )),
                ),
        );

    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(34.0))
        .px(px(14.0))
        .gap(px(8.0))
        .border_t_1()
        .border_color(theme::LINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon("shield-check", 12.0, theme::ACCENT))
                .child(components::metadata(
                    theme::size::TRAY_LABEL + bump,
                    "Drag divider or use ± to compare sanitized previews",
                )),
        )
        .child(components::mono(
            theme::size::TRAY_LABEL,
            theme::MUTED,
            format!(
                "{} vs {} · {}×{}",
                before.media_type, after.media_type, after.width, after.height
            ),
        ));

    let content = div()
        .id("chat-media-swipe-content")
        .relative()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::LIP)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(viewport_tracker(window_id, focus_handle))
        .child(header)
        .child(stage)
        .child(footer);

    div()
        .id("chat-media-swipe-diff")
        .absolute()
        .inset_0()
        .occlude()
        .child(
            components::scrim("chat-media-swipe-scrim", theme::SCRIM_ALPHA).on_click(cx.listener(
                move |_, _: &ClickEvent, window, cx| {
                    close_media_overlays_in_window(window_id, window, cx);
                    cx.notify();
                },
            )),
        )
        .child(
            div()
                .absolute()
                .left(px(24.0))
                .top(px(24.0))
                .w(px((view_w - 48.0).max(200.0)))
                .h(px((view_h - 48.0).max(160.0)))
                .child(content),
        )
        .into_any_element()
}
