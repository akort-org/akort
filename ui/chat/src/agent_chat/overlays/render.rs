//! Draws the open preview and takes its keys.

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, CursorStyle, FocusHandle, ImageSource,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    ObjectFit, ParentElement, Pixels, ScrollDelta, ScrollEvent, StatefulInteractiveElement, Styled,
    StyledImage as _, WindowId, div, img, px,
};

use akort_ui_kit::components;
use akort_ui_kit::shortcuts::DismissTopLayer;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::state::SWIPE_NUDGE_STEP;
use super::swipe_diff::render_swipe_diff;
use super::{
    ChatMediaOverlayState, LightboxState, MediaPreviewItem, cache_viewport, capture_viewport,
    close_media_overlays_in_window, fallback_viewport, overlay_entry_mut, save_prior_focus,
};

fn format_byte_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub(super) fn viewport_tracker(
    window_id: Option<WindowId>,
    focus_handle: FocusHandle,
) -> AnyElement {
    gpui::canvas(
        move |_bounds: Bounds<Pixels>, window, cx| {
            let size = window.viewport_size();
            let actual = (f32::from(size.width), f32::from(size.height));
            let changed = cache_viewport(window_id, actual, cx);
            let should_focus = cx
                .try_global::<ChatMediaOverlayState>()
                .and_then(|s| s.by_window.get(&window_id))
                .is_some_and(|entry| entry.needs_focus);
            if should_focus {
                let current_focus = window.focused(cx);
                let entry = overlay_entry_mut(cx, window_id);
                entry.needs_focus = false;
                save_prior_focus(entry, current_focus, Some(&focus_handle));
                if !focus_handle.is_focused(window) {
                    window.focus(&focus_handle, cx);
                }
            }
            if changed {
                // A notify during draw schedules no frame, so it waits until the draw is over.
                let view = window.current_view();
                cx.defer(move |cx| cx.notify(view));
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
    .into_any_element()
}

pub(super) fn stage_bounds_probe(window_id: Option<WindowId>) -> AnyElement {
    gpui::canvas(
        move |bounds: Bounds<Pixels>, _window, cx| {
            overlay_entry_mut(cx, window_id).stage_bounds = Some(bounds);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
    .into_any_element()
}

fn handle_overlay_key(
    window_id: Option<WindowId>,
    event: &KeyDownEvent,
    window: &mut gpui::Window,
    cx: &mut App,
) -> bool {
    let ks = &event.keystroke;
    if ks.key == "escape" {
        close_media_overlays_in_window(window_id, window, cx);
        return true;
    }
    let entry = overlay_entry_mut(cx, window_id);
    if let Some(lightbox) = entry.lightbox.as_mut() {
        match ks.key.as_str() {
            "+" | "=" => lightbox.zoom_in(),
            "-" => lightbox.zoom_out(),
            "0" => lightbox.reset(),
            _ => return false,
        }
        return true;
    }
    if let Some(swipe) = entry.swipe_diff.as_mut() {
        let step = if ks.modifiers.shift {
            0.01
        } else {
            SWIPE_NUDGE_STEP
        };
        match ks.key.as_str() {
            "left" => swipe.nudge(-step),
            "right" => swipe.nudge(step),
            _ => return false,
        }
        return true;
    }
    false
}

pub(super) fn render_image_or_placeholder(
    item: &MediaPreviewItem,
    placeholder_label: &'static str,
    bump: f32,
) -> AnyElement {
    if let Some(image) = item.image.clone() {
        return div()
            .size_full()
            .child(
                img(ImageSource::from(image))
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element();
    }
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .child(components::icon("scan-eye", 28.0, theme::TERTIARY))
        .child(
            components::text(theme::size::CHROME + bump, theme::MUTED, placeholder_label)
                .text_center(),
        )
        .child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            format!(
                "{} · {}×{} · {}",
                item.media_type,
                item.width,
                item.height,
                format_byte_size(item.byte_size)
            ),
        ))
        .into_any_element()
}

pub(super) fn icon_button(
    id: &'static str,
    icon_name: &'static str,
    tooltip: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(28.0))
        .rounded(px(6.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
        .tooltip(components::text_tooltip(tooltip))
        .child(components::icon(icon_name, 13.0, theme::BODY))
}

#[allow(clippy::too_many_arguments)]
fn render_lightbox(
    window_id: Option<WindowId>,
    state: &LightboxState,
    view_w: f32,
    view_h: f32,
    bump: f32,
    focus_handle: FocusHandle,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let item = state.item.clone();
    let (stage_w, stage_h) = LightboxState::stage_size_for_viewport(view_w, view_h);
    let (display_w, display_h) = state.display_dimensions(stage_w, stage_h);
    let left = (stage_w - display_w) * 0.5 + state.pan_x;
    let top = (stage_h - display_h) * 0.5 + state.pan_y;
    let dragging = state.dragging;
    let percent = state.zoom_percent();

    let stage = div()
        .id("chat-media-lightbox-stage")
        .relative()
        .flex_1()
        .w_full()
        .overflow_hidden()
        .cursor(if dragging {
            CursorStyle::ClosedHand
        } else {
            CursorStyle::OpenHand
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                capture_viewport(window_id, window, cx);
                let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                    lightbox.begin_drag(x, y);
                }
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(move |_, event: &MouseMoveEvent, _, cx| {
            let active = cx
                .try_global::<ChatMediaOverlayState>()
                .and_then(|s| s.by_window.get(&window_id))
                .and_then(|w| w.lightbox.as_ref())
                .is_some_and(|l| l.dragging);
            if !active {
                return;
            }
            if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                if event.dragging() {
                    lightbox.drag_to(f32::from(event.position.x), f32::from(event.position.y));
                } else {
                    lightbox.end_drag();
                }
            }
            cx.notify();
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |_, _, _, cx| {
                if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                    lightbox.end_drag();
                }
                cx.notify();
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |_, _, _, cx| {
                if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                    lightbox.end_drag();
                }
                cx.notify();
            }),
        )
        .on_scroll(cx.listener(move |_, event: &ScrollEvent, window, cx| {
            capture_viewport(window_id, window, cx);
            let delta_y = match event.delta {
                ScrollDelta::Pixels(delta) => f32::from(delta.y),
                ScrollDelta::Lines(delta) => delta.y * 24.0,
            };
            if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                lightbox.zoom_by_wheel(delta_y);
            }
            cx.notify();
        }));

    let stage = if let Some(image) = item.image.clone() {
        stage.child(
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(display_w))
                .h(px(display_h))
                .child(
                    img(ImageSource::from(image))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                ),
        )
    } else {
        stage.child(
            div()
                .absolute()
                .left(px(0.0))
                .top(px(0.0))
                .w(px(stage_w))
                .h(px(stage_h))
                .child(render_image_or_placeholder(
                    &item,
                    "Decoded preview unavailable",
                    bump,
                )),
        )
    };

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
                .child(components::icon("maximize-2", 14.0, theme::ACCENT))
                .child(
                    components::title(theme::size::CHROME + bump, item.title.clone())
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
                    icon_button("chat-media-lightbox-zoom-out", "minus", "Zoom out").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(lightbox) =
                                overlay_entry_mut(cx, window_id).lightbox.as_mut()
                            {
                                lightbox.zoom_out();
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    icon_button(
                        "chat-media-lightbox-reset",
                        "rotate-ccw",
                        "Reset zoom and pan",
                    )
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                            lightbox.reset();
                        }
                        cx.notify();
                    })),
                )
                .child(
                    icon_button("chat-media-lightbox-zoom-in", "plus", "Zoom in").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(lightbox) =
                                overlay_entry_mut(cx, window_id).lightbox.as_mut()
                            {
                                lightbox.zoom_in();
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    icon_button("chat-media-lightbox-close", "x", "Close preview").on_click(
                        cx.listener(move |_, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            close_media_overlays_in_window(window_id, window, cx);
                            cx.notify();
                        }),
                    ),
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
                    "Sanitized · default-deny preview",
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(components::mono(
                    theme::size::TRAY_LABEL,
                    theme::MUTED,
                    format!("{}×{}", item.width, item.height),
                ))
                .child(components::mono(
                    theme::size::TRAY_LABEL,
                    theme::MUTED,
                    format!("{} · {}", item.media_type, format_byte_size(item.byte_size)),
                )),
        );

    let content = div()
        .id("chat-media-lightbox-content")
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
        .id("chat-media-lightbox")
        .absolute()
        .inset_0()
        .occlude()
        .child(
            components::scrim("chat-media-lightbox-scrim", theme::SCRIM_ALPHA).on_click(
                cx.listener(move |_, _: &ClickEvent, window, cx| {
                    close_media_overlays_in_window(window_id, window, cx);
                    cx.notify();
                }),
            ),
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

#[allow(clippy::too_many_arguments)]
pub fn render_active_media_overlay_for_window(
    window_id: Option<WindowId>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let (lightbox, swipe_diff, focus_handle) = {
        let (lightbox, swipe_diff, existing_handle, has_pending_restore) = {
            let state = cx.try_global::<ChatMediaOverlayState>()?;
            let entry = state.by_window.get(&window_id)?;
            (
                entry.lightbox.clone(),
                entry.swipe_diff.clone(),
                entry.focus_handle.clone(),
                entry.pending_focus_restore.is_some(),
            )
        };
        if lightbox.is_none() && swipe_diff.is_none() {
            if has_pending_restore {
                return Some(
                    gpui::canvas(
                        move |_bounds: Bounds<Pixels>, window, cx| {
                            if let Some(prev) = overlay_entry_mut(cx, window_id)
                                .pending_focus_restore
                                .take()
                            {
                                window.focus(&prev, cx);
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .size(px(0.0))
                    .into_any_element(),
                );
            }
            return None;
        }
        let handle = existing_handle.unwrap_or_else(|| {
            let created = cx.focus_handle();
            if let Some(entry) = cx
                .default_global::<ChatMediaOverlayState>()
                .by_window
                .get_mut(&window_id)
            {
                entry.focus_handle = Some(created.clone());
            }
            created
        });
        (lightbox, swipe_diff, handle)
    };
    let (view_w, view_h) = fallback_viewport(window_id, cx);
    let (content, key_context) = if let Some(lightbox) = lightbox.as_ref() {
        (
            render_lightbox(
                window_id,
                lightbox,
                view_w,
                view_h,
                bump,
                focus_handle.clone(),
                cx,
            ),
            "ChatMediaLightbox",
        )
    } else {
        let swipe_diff = swipe_diff.as_ref()?;
        (
            render_swipe_diff(
                window_id,
                swipe_diff,
                view_w,
                view_h,
                bump,
                focus_handle.clone(),
                cx,
            ),
            "ChatMediaSwipeDiff",
        )
    };
    Some(
        gpui::deferred(
            gpui::anchored()
                .position(gpui::point(px(0.0), px(0.0)))
                .child(
                    div()
                        .relative()
                        .w(px(view_w))
                        .h(px(view_h))
                        .key_context(key_context)
                        .track_focus(&focus_handle)
                        .on_action(cx.listener(move |_, _: &DismissTopLayer, window, cx| {
                            close_media_overlays_in_window(window_id, window, cx);
                            cx.notify();
                        }))
                        .on_key_down(cx.listener(move |_, event: &KeyDownEvent, window, cx| {
                            if handle_overlay_key(window_id, event, window, cx) {
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }))
                        .child(content),
                ),
        )
        .with_priority(10)
        .into_any_element(),
    )
}
