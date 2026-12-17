use super::graph::{DependencyHighlight, FilteredPlan, PlanEdgeKind, T3PlanDagLayout};
use super::state::{
    T3_PLAN_ZOOM_STEP, T3PlanDragState, T3PlanUiRegistry, center_camera_on_rect, effective_camera,
    ensure_window_closed_observer, fit_camera, move_camera, start_camera_tween, zoom_at,
};
use super::style::{card_bg, card_border, edge_color, status_pill_label, status_style};
use crate::views::shortcuts::{ZoomIn, ZoomOut, ZoomReset};
use crate::{components, layout::Rect, perf::Camera, session::DesktopSession, theme};
use gpui::{
    AnyElement, Bounds, Context, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement,
    PathBuilder, PinchEvent, Pixels, ScrollEvent, StatefulInteractiveElement, Styled, Window,
    WindowId, canvas, div, fill, point, prelude::FluentBuilder as _, px, size,
};

fn dimensions(bounds: Option<Bounds<Pixels>>, fallback: (f32, f32)) -> (f32, f32) {
    bounds
        .map(|b| {
            (
                f32::from(b.size.width).max(1.0),
                f32::from(b.size.height).max(1.0),
            )
        })
        .unwrap_or(fallback)
}
fn local(position: gpui::Point<Pixels>, bounds: Option<Bounds<Pixels>>) -> (f32, f32) {
    bounds
        .map(|b| {
            (
                f32::from(position.x - b.origin.x),
                f32::from(position.y - b.origin.y),
            )
        })
        .unwrap_or((f32::from(position.x), f32::from(position.y)))
}

fn minimap_camera(
    slot: &mut super::state::T3PlanWindowSlot,
    world: Rect,
    position: gpui::Point<Pixels>,
    fallback: (f32, f32),
) {
    let (w, h) = dimensions(slot.stage_bounds, fallback);
    let p = local(position, slot.stage_bounds);
    let scale = (160.0 / world.w.max(1.0)).min(100.0 / world.h.max(1.0));
    let wx = world.x + (p.0 - (w - 172.0)) / scale;
    let wy = world.y + (p.1 - 12.0) / scale;
    let mut cam = effective_camera(slot, world, w, h);
    cam.pan = (wx - w / (2.0 * cam.zoom), wy - h / (2.0 * cam.zoom));
    slot.camera = cam;
    slot.camera_custom = true;
    slot.camera_tween = None;
    slot.pending_camera_commit = None;
}
fn grid(bounds: Bounds<Pixels>, cam: Camera, window: &mut Window) {
    let pitch = (20.0 * cam.zoom).max(28.0);
    let mut y = (-cam.pan.1 * cam.zoom).rem_euclid(pitch);
    let h = f32::from(bounds.size.height);
    let w = f32::from(bounds.size.width);
    while y < h {
        let mut x = (-cam.pan.0 * cam.zoom).rem_euclid(pitch);
        while x < w {
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                    size(px(1.5), px(1.5)),
                ),
                theme::DOTS,
            ));
            x += pitch;
        }
        y += pitch;
    }
}

pub(super) fn render_dag(
    filtered: &FilteredPlan<'_>,
    dag_layout: &T3PlanDagLayout,
    highlight: &DependencyHighlight,
    window_id: WindowId,
    panel_body: Rect,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    ensure_window_closed_observer(cx);
    let fallback = (panel_body.w.max(1.0), panel_body.h.max(1.0));
    let world = dag_layout.world;
    let need_focus = cx
        .default_global::<T3PlanUiRegistry>()
        .slot_mut(window_id)
        .focus_handle
        .is_none();
    let created = need_focus.then(|| cx.focus_handle());
    let (focus, camera, vp_w, vp_h, selected, space) = {
        let slot = cx.default_global::<T3PlanUiRegistry>().slot_mut(window_id);
        if let Some(handle) = created {
            slot.focus_handle = Some(handle);
        }
        let (w, h) = dimensions(slot.stage_bounds, fallback);
        (
            slot.focus_handle.clone().unwrap(),
            effective_camera(slot, world, w, h),
            w,
            h,
            slot.selected_node_id.clone(),
            slot.space_held,
        )
    };
    let pre_focus = focus.clone();
    let pre_entity = cx.entity();
    let target_rects: Vec<(String, Rect)> = dag_layout
        .nodes
        .iter()
        .map(|n| (n.id.clone(), n.rect))
        .collect();
    let curves: Vec<_> = dag_layout
        .edges
        .iter()
        .map(|e| {
            (
                e.segments.clone(),
                e.arrow_tip,
                e.kind,
                e.transitive,
                highlight.is_active()
                    && !highlight.is_edge_related(&e.prerequisite_id, &e.dependent_id),
                highlight.is_active()
                    && highlight.is_edge_related(&e.prerequisite_id, &e.dependent_id),
            )
        })
        .collect();
    let backdrop = canvas(
        move |bounds, window, cx| {
            let id = window.window_handle().window_id();
            let (need_observers, pending, bounds_changed) = {
                let slot = cx.default_global::<T3PlanUiRegistry>().slot_mut(id);
                let changed = slot.stage_bounds != Some(bounds);
                slot.stage_bounds = Some(bounds);
                slot.last_world = world;
                if slot
                    .camera_tween
                    .is_some_and(|tween| tween.sample(std::time::Instant::now()).1)
                {
                    slot.camera_tween = None;
                }
                if slot.camera_tween.is_none()
                    && let Some((cam, custom)) = slot.pending_camera_commit.take()
                {
                    slot.camera = cam;
                    slot.camera_custom = custom;
                }
                (
                    slot.window_observers.is_empty(),
                    slot.pending_focus_node.take(),
                    changed,
                )
            };
            if bounds_changed {
                window.refresh();
            }
            if need_observers {
                let blur_focus = pre_focus.clone();
                let observers = pre_entity.update(cx, |_, cx| {
                    let activation = cx.observe_window_activation(window, move |_, window, cx| {
                        if !window.is_window_active() {
                            let slot = cx
                                .default_global::<T3PlanUiRegistry>()
                                .slot_mut(window.window_handle().window_id());
                            slot.space_held = false;
                            slot.drag = T3PlanDragState::None;
                            window.refresh();
                        }
                    });
                    let blur = cx.on_blur(&blur_focus, window, move |_, window, cx| {
                        let slot = cx
                            .default_global::<T3PlanUiRegistry>()
                            .slot_mut(window.window_handle().window_id());
                        slot.space_held = false;
                        slot.drag = T3PlanDragState::None;
                        window.refresh();
                    });
                    vec![activation, blur]
                });
                cx.default_global::<T3PlanUiRegistry>()
                    .slot_mut(id)
                    .window_observers = observers;
            }
            if let Some(id) = pending
                && let Some((_, rect)) = target_rects.iter().find(|(node, _)| node == &id)
            {
                let (w, h) = dimensions(Some(bounds), fallback);
                let to = center_camera_on_rect(*rect, 1.0, w, h);
                start_camera_tween(window, world, w, h, to, true, cx);
            }
            if cx
                .default_global::<T3PlanUiRegistry>()
                .slot_mut(window.window_handle().window_id())
                .camera_tween
                .is_some()
            {
                window.request_animation_frame();
            }
        },
        move |bounds, (), window, _| {
            grid(bounds, camera, window);
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);
            for (segments, tip, kind, transitive, dim, related) in &curves {
                let mut color = edge_color(*kind);
                if *dim {
                    color.a *= 0.18;
                } else if *transitive {
                    color.a *= 0.55;
                }
                for segment in segments {
                    let p = segment.map(|p| camera.world_to_screen(p));
                    let mut path = PathBuilder::stroke(px(if *related {
                        2.4
                    } else if *transitive {
                        1.25
                    } else {
                        1.6
                    }));
                    path.move_to(point(px(ox + p[0].0), px(oy + p[0].1)));
                    path.cubic_bezier_to(
                        point(px(ox + p[3].0), px(oy + p[3].1)),
                        point(px(ox + p[1].0), px(oy + p[1].1)),
                        point(px(ox + p[2].0), px(oy + p[2].1)),
                    );
                    if let Ok(path) = path.build() {
                        window.paint_path(path, color);
                    }
                }
                let p = camera.world_to_screen(*tip);
                let mut arrow = PathBuilder::fill();
                arrow.move_to(point(px(ox + p.0), px(oy + p.1)));
                arrow.line_to(point(px(ox + p.0 - 7.0), px(oy + p.1 - 4.0)));
                arrow.line_to(point(px(ox + p.0 - 7.0), px(oy + p.1 + 4.0)));
                arrow.close();
                if let Ok(path) = arrow.build() {
                    window.paint_path(path, color);
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full();
    let capture_focus = focus.clone();
    let down_focus = focus.clone();
    let mut stage = div()
        .id("t3-plan-dag")
        .relative()
        .flex_1()
        .w_full()
        .overflow_hidden()
        .bg(theme::BG)
        .track_focus(&focus)
        .on_key_down(cx.listener(|_, e: &KeyDownEvent, window, cx| {
            if e.keystroke.key.as_str() == "space" {
                cx.default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id())
                    .space_held = true;
                window.refresh();
            }
        }))
        .on_key_up(cx.listener(|_, e: &KeyUpEvent, window, cx| {
            if e.keystroke.key.as_str() == "space" {
                cx.default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id())
                    .space_held = false;
                window.refresh();
            }
        }))
        .on_action(cx.listener(move |_, _: &ZoomReset, window, cx| {
            let (w, h) = dimensions(
                cx.default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id())
                    .stage_bounds,
                fallback,
            );
            let to = fit_camera(world, w, h);
            start_camera_tween(window, world, w, h, to, true, cx);
        }))
        .on_action(cx.listener(move |_, _: &ZoomIn, window, cx| {
            let (w, h) = dimensions(
                cx.default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id())
                    .stage_bounds,
                fallback,
            );
            move_camera(window, world, w, h, cx, |cam| {
                zoom_at(cam, (w / 2.0, h / 2.0), cam.zoom * T3_PLAN_ZOOM_STEP)
            });
        }))
        .on_action(cx.listener(move |_, _: &ZoomOut, window, cx| {
            let (w, h) = dimensions(
                cx.default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id())
                    .stage_bounds,
                fallback,
            );
            move_camera(window, world, w, h, cx, |cam| {
                zoom_at(cam, (w / 2.0, h / 2.0), cam.zoom / T3_PLAN_ZOOM_STEP)
            });
        }))
        .on_scroll(cx.listener(move |_, e: &ScrollEvent, window, cx| {
            let bounds = cx
                .default_global::<T3PlanUiRegistry>()
                .slot_mut(window.window_handle().window_id())
                .stage_bounds;
            let (w, h) = dimensions(bounds, fallback);
            let anchor = local(e.position, bounds);
            let d = e.delta.pixel_delta(px(24.0));
            let (dx, dy) = (f32::from(d.x), f32::from(d.y));
            move_camera(window, world, w, h, cx, |cam| {
                if e.modifiers.control || e.modifiers.platform {
                    zoom_at(cam, anchor, cam.zoom * (dy * 0.0018).exp());
                } else {
                    cam.pan.0 -= dx / cam.zoom;
                    cam.pan.1 -= dy / cam.zoom;
                }
            });
        }))
        .on_pinch(cx.listener(move |_, e: &PinchEvent, window, cx| {
            let bounds = cx
                .default_global::<T3PlanUiRegistry>()
                .slot_mut(window.window_handle().window_id())
                .stage_bounds;
            let (w, h) = dimensions(bounds, fallback);
            let anchor = local(e.position, bounds);
            move_camera(window, world, w, h, cx, |cam| {
                zoom_at(cam, anchor, cam.zoom * (1.0 + e.delta).max(0.01))
            });
        }))
        .capture_any_mouse_down(cx.listener(move |_, e: &MouseDownEvent, window, cx| {
            let id = window.window_handle().window_id();
            let slot = cx.default_global::<T3PlanUiRegistry>().slot_mut(id);
            if e.button != MouseButton::Middle
                && !(e.button == MouseButton::Left && slot.space_held)
            {
                return;
            }
            let (w, h) = dimensions(slot.stage_bounds, fallback);
            let start_camera = effective_camera(slot, world, w, h);
            slot.camera_tween = None;
            slot.pending_camera_commit = None;
            slot.drag = T3PlanDragState::Canvas {
                button: e.button,
                start_mouse: local(e.position, slot.stage_bounds),
                start_camera,
            };
            cx.stop_propagation();
            capture_focus.focus(window, cx);
            window.refresh();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, e: &MouseDownEvent, window, cx| {
                down_focus.focus(window, cx);
                let slot = cx
                    .default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id());
                let (w, h) = dimensions(slot.stage_bounds, fallback);
                let start_camera = effective_camera(slot, world, w, h);
                slot.camera_tween = None;
                slot.pending_camera_commit = None;
                slot.drag = T3PlanDragState::Canvas {
                    button: e.button,
                    start_mouse: local(e.position, slot.stage_bounds),
                    start_camera,
                };
                window.refresh();
            }),
        )
        .on_mouse_move(cx.listener(move |_, e: &MouseMoveEvent, window, cx| {
            let slot = cx
                .default_global::<T3PlanUiRegistry>()
                .slot_mut(window.window_handle().window_id());
            if let T3PlanDragState::Canvas {
                button,
                start_mouse,
                start_camera,
            } = slot.drag
            {
                if e.pressed_button != Some(button) {
                    slot.drag = T3PlanDragState::None;
                } else {
                    let p = local(e.position, slot.stage_bounds);
                    slot.camera = Camera {
                        pan: (
                            start_camera.pan.0 - (p.0 - start_mouse.0) / start_camera.zoom,
                            start_camera.pan.1 - (p.1 - start_mouse.1) / start_camera.zoom,
                        ),
                        zoom: start_camera.zoom,
                    };
                    slot.camera_custom = true;
                }
                window.refresh();
            } else if matches!(slot.drag, T3PlanDragState::Minimap) {
                if e.pressed_button == Some(MouseButton::Left) {
                    minimap_camera(slot, world, e.position, fallback);
                } else {
                    slot.drag = T3PlanDragState::None;
                }
                window.refresh();
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, e: &MouseUpEvent, window, cx| {
                let slot = cx
                    .default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id());
                if let T3PlanDragState::Canvas {
                    button: MouseButton::Left,
                    start_mouse,
                    ..
                } = slot.drag
                {
                    let p = local(e.position, slot.stage_bounds);
                    if (p.0 - start_mouse.0).abs() < 3.0 && (p.1 - start_mouse.1).abs() < 3.0 {
                        slot.selected_node_id = None;
                    }
                    slot.drag = T3PlanDragState::None;
                    window.refresh();
                } else if matches!(slot.drag, T3PlanDragState::Minimap) {
                    slot.drag = T3PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up(
            MouseButton::Middle,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                cx.default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id())
                    .drag = T3PlanDragState::None;
                window.refresh();
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let slot = cx
                    .default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id());
                if !matches!(slot.drag, T3PlanDragState::None) {
                    slot.drag = T3PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up_out(
            MouseButton::Middle,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let slot = cx
                    .default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id());
                if !matches!(slot.drag, T3PlanDragState::None) {
                    slot.drag = T3PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .child(backdrop);
    for placed in &dag_layout.nodes {
        if !filtered.visible_ids.contains(&placed.id) {
            continue;
        }
        let Some(node) = filtered.node_by_id(&placed.id) else {
            continue;
        };
        let (x, y) = camera.world_to_screen((placed.rect.x, placed.rect.y));
        let (w, h) = (placed.rect.w * camera.zoom, placed.rect.h * camera.zoom);
        if x + w < 0.0 || y + h < 0.0 || x > vp_w || y > vp_h {
            continue;
        }
        let status = filtered.effective_statuses[&node.id];
        let ss = status_style(status);
        let active = selected.as_deref() == Some(node.id.as_str());
        let dim = highlight.is_active() && !highlight.is_node_related(&node.id);
        let z = camera.zoom;
        let hidden_deps = filtered
            .hidden_dep_counts
            .get(&node.id)
            .copied()
            .unwrap_or(0);
        let id = node.id.clone();
        let mut card = div()
            .id(SharedId::for_node(&id))
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(w))
            .h(px(h))
            .flex()
            .flex_row()
            .overflow_hidden()
            .rounded(px((8.0 * z).clamp(4.0, 10.0)))
            .bg(card_bg(status))
            .border_1()
            .border_color(card_border(status, active))
            .cursor_pointer()
            .when(dim, |el| el.opacity(0.35))
            .when(hidden_deps > 0, |el| {
                el.tooltip(components::text_tooltip(format!(
                    "{hidden_deps} hidden dependents"
                )))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, window, cx| {
                    cx.stop_propagation();
                    cx.default_global::<T3PlanUiRegistry>()
                        .slot_mut(window.window_handle().window_id())
                        .selected_node_id = Some(id.clone());
                    window.refresh();
                }),
            )
            .child(
                div()
                    .w(px((3.5 * z).clamp(2.0, 5.0)))
                    .h_full()
                    .flex_none()
                    .bg(ss.accent),
            );
        if h >= 16.0 {
            let title = || {
                div()
                    .min_w_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(if h < 30.0 {
                        (10.0 * z).clamp(7.5, 10.5)
                    } else {
                        (13.0 * z).clamp(9.5, 16.0)
                    }))
                    .text_color(theme::INK)
                    .truncate()
                    .child(node.title.clone())
            };
            let metadata = || {
                div()
                    .min_w_0()
                    .text_size(px((11.0 * z).clamp(8.5, 13.5)))
                    .text_color(theme::MUTED)
                    .truncate()
                    .child(format!("{} \u{00B7} {}", node.kind, node.id))
            };
            let status_pill = || {
                div()
                    .flex_none()
                    .rounded_full()
                    .bg(ss.fill)
                    .px(px((8.0 * z).clamp(4.0, 10.0)))
                    .py(px((1.5 * z).clamp(1.0, 2.5)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_size(px((10.5 * z).clamp(8.0, 13.0)))
                    .text_color(ss.accent)
                    .child(status_pill_label(status))
            };
            let mut content = div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .px(px((10.0 * z).clamp(4.0, 12.0)))
                .py(px((7.0 * z).clamp(3.0, 9.0)));
            if h < 30.0 {
                content = content.justify_center().child(title());
            } else if h < 54.0 {
                content = content.justify_between().child(title()).child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px((5.0 * z).clamp(3.0, 6.0)))
                        .overflow_hidden()
                        .child(status_pill())
                        .child(metadata()),
                );
            } else {
                let mut labels = Vec::new();
                if node.review_pending {
                    labels.push((
                        "review".to_owned(),
                        super::style::status_color(super::graph::PlanNodeStatus::Blocked),
                    ));
                }
                let findings = filtered.findings_by_node.get(&node.id).map_or(0, Vec::len);
                if findings > 0 {
                    labels.push((
                        format!("F:{findings}"),
                        super::style::status_color(super::graph::PlanNodeStatus::Failed),
                    ));
                }
                if filtered
                    .decisions_by_node
                    .get(&node.id)
                    .is_some_and(|d| !d.is_empty())
                {
                    labels.push((
                        "decision".to_owned(),
                        super::style::status_color(super::graph::PlanNodeStatus::Blocked),
                    ));
                }
                let hidden = filtered
                    .hidden_prereq_counts
                    .get(&node.id)
                    .copied()
                    .unwrap_or(0);
                if hidden > 0 {
                    labels.push((format!("+{hidden}"), theme::MUTED));
                }
                if node.thread_id.is_some() {
                    labels.push(("\u{2197}".into(), theme::MUTED));
                }
                let row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px((5.0 * z).clamp(3.0, 6.0)))
                    .overflow_hidden()
                    .child(status_pill())
                    .children(labels.into_iter().map(|(label, color)| {
                        div()
                            .flex_none()
                            .rounded_full()
                            .bg(theme::RAISED)
                            .px(px((5.0 * z).clamp(3.0, 6.0)))
                            .text_size(px((9.0 * z).clamp(7.5, 11.0)))
                            .text_color(color)
                            .child(label)
                    }));
                content = content
                    .justify_between()
                    .child(title())
                    .child(metadata())
                    .child(row);
            }
            card = card.child(content);
        }
        stage = stage.child(card);
    }
    if let Some((x, y)) = dag_layout
        .nodes
        .iter()
        .filter(|node| node.standalone && filtered.visible_ids.contains(&node.id))
        .map(|node| camera.world_to_screen((node.rect.x, node.rect.y)))
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
    {
        stage = stage.child(div().absolute().left(px(x)).top(px(y - 22.0)).child(
            components::text(
                10.0 + bump,
                theme::MUTED,
                format!("STANDALONE \u{00B7} {}", dag_layout.standalone_count),
            ),
        ));
    }
    let legend = div()
        .id("t3-dag-legend")
        .absolute()
        .left(px(12.0))
        .bottom(px(12.0))
        .flex()
        .gap(px(8.0))
        .px(px(8.0))
        .py(px(5.0))
        .bg(theme::PANEL)
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .on_pinch(|_, _, cx| cx.stop_propagation())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
        .children(
            [
                (PlanEdgeKind::Live, "Live"),
                (PlanEdgeKind::Satisfied, "Done"),
                (PlanEdgeKind::Blocked, "Blocked"),
                (PlanEdgeKind::Failed, "Failed"),
                (PlanEdgeKind::Waiting, "Waiting"),
                (PlanEdgeKind::Transitive, "Bridged"),
            ]
            .into_iter()
            .map(|(kind, label)| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(3.0))
                    .child(div().w(px(10.0)).h(px(2.0)).bg(edge_color(kind)))
                    .child(components::text(9.0 + bump, theme::MUTED, label))
            }),
        );
    stage = stage.child(legend);
    let controls = div()
        .id("t3-dag-controls")
        .absolute()
        .right(px(12.0))
        .bottom(px(12.0))
        .flex()
        .gap(px(5.0))
        .px(px(8.0))
        .py(px(5.0))
        .bg(theme::PANEL)
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .on_pinch(|_, _, cx| cx.stop_propagation())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
        .child(
            components::secondary_button("t3-dag-fit", "Fit").on_click(cx.listener(
                move |_, _, window, cx| {
                    let (w, h) = dimensions(
                        cx.default_global::<T3PlanUiRegistry>()
                            .slot_mut(window.window_handle().window_id())
                            .stage_bounds,
                        fallback,
                    );
                    start_camera_tween(window, world, w, h, fit_camera(world, w, h), true, cx);
                },
            )),
        )
        .child(
            components::secondary_button("t3-dag-minus", "\u{2212}").on_click(cx.listener(
                move |_, _, window, cx| {
                    let (w, h) = dimensions(
                        cx.default_global::<T3PlanUiRegistry>()
                            .slot_mut(window.window_handle().window_id())
                            .stage_bounds,
                        fallback,
                    );
                    move_camera(window, world, w, h, cx, |cam| {
                        zoom_at(cam, (w / 2.0, h / 2.0), cam.zoom / T3_PLAN_ZOOM_STEP)
                    });
                },
            )),
        )
        .child(
            components::secondary_button(
                "t3-dag-percent",
                format!("{}%", (camera.zoom * 100.0).round() as i32),
            )
            .on_click(cx.listener(move |_, _, window, cx| {
                let (w, h) = dimensions(
                    cx.default_global::<T3PlanUiRegistry>()
                        .slot_mut(window.window_handle().window_id())
                        .stage_bounds,
                    fallback,
                );
                move_camera(window, world, w, h, cx, |cam| {
                    zoom_at(cam, (w / 2.0, h / 2.0), 1.0)
                });
            })),
        )
        .child(
            components::secondary_button("t3-dag-plus", "+").on_click(cx.listener(
                move |_, _, window, cx| {
                    let (w, h) = dimensions(
                        cx.default_global::<T3PlanUiRegistry>()
                            .slot_mut(window.window_handle().window_id())
                            .stage_bounds,
                        fallback,
                    );
                    move_camera(window, world, w, h, cx, |cam| {
                        zoom_at(cam, (w / 2.0, h / 2.0), cam.zoom * T3_PLAN_ZOOM_STEP)
                    });
                },
            )),
        );
    stage = stage.child(controls);
    if dag_layout.nodes.len() > 12 {
        let scale = (160.0 / world.w.max(1.0)).min(100.0 / world.h.max(1.0));
        let mut map = div()
            .id("t3-dag-minimap")
            .absolute()
            .right(px(12.0))
            .top(px(12.0))
            .w(px(160.0))
            .h(px(100.0))
            .overflow_hidden()
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_pinch(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, e: &MouseDownEvent, window, cx| {
                    let slot = cx
                        .default_global::<T3PlanUiRegistry>()
                        .slot_mut(window.window_handle().window_id());
                    minimap_camera(slot, world, e.position, fallback);
                    slot.drag = T3PlanDragState::Minimap;
                    cx.stop_propagation();
                    window.refresh();
                }),
            )
            .on_mouse_move(cx.listener(move |_, e: &MouseMoveEvent, window, cx| {
                let slot = cx
                    .default_global::<T3PlanUiRegistry>()
                    .slot_mut(window.window_handle().window_id());
                if matches!(slot.drag, T3PlanDragState::Minimap)
                    && e.pressed_button == Some(MouseButton::Left)
                {
                    minimap_camera(slot, world, e.position, fallback);
                    cx.stop_propagation();
                    window.refresh();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|_, _: &MouseUpEvent, window, cx| {
                    cx.default_global::<T3PlanUiRegistry>()
                        .slot_mut(window.window_handle().window_id())
                        .drag = T3PlanDragState::None;
                    cx.stop_propagation();
                    window.refresh();
                }),
            );
        for n in &dag_layout.nodes {
            let status = filtered.effective_statuses[&n.id];
            map = map.child(
                div()
                    .absolute()
                    .left(px((n.rect.x - world.x) * scale))
                    .top(px((n.rect.y - world.y) * scale))
                    .w(px((n.rect.w * scale).max(2.0)))
                    .h(px((n.rect.h * scale).max(2.0)))
                    .bg(status_style(status).accent),
            );
        }
        map = map.child(
            div()
                .absolute()
                .left(px((camera.pan.0 - world.x) * scale))
                .top(px((camera.pan.1 - world.y) * scale))
                .w(px(vp_w / camera.zoom * scale))
                .h(px(vp_h / camera.zoom * scale))
                .border_1()
                .border_color(theme::PRIMARY),
        );
        stage = stage.child(map);
    }
    if filtered.visible_nodes.is_empty() {
        let filter = cx
            .default_global::<T3PlanUiRegistry>()
            .slot_mut(window_id)
            .filter();
        let all_done = filtered.counts.total > 0
            && filtered.counts.total == filtered.counts.done
            && filter.hide_done
            && filter.status.is_none()
            && filter.kind.is_none()
            && filter.query.trim().is_empty();
        let label = if all_done {
            format!("All {} nodes are done", filtered.counts.total)
        } else {
            "No nodes match the current filters".to_owned()
        };
        stage = stage.child(
            div()
                .absolute()
                .left(px(24.0))
                .top(px(24.0))
                .bg(theme::PANEL)
                .p(px(16.0))
                .child(components::text(13.0 + bump, theme::BODY, label))
                .child(
                    components::secondary_button(
                        "t3-reset-filter",
                        if all_done {
                            "Show done nodes"
                        } else {
                            "Reset filters"
                        },
                    )
                    .on_click(cx.listener(move |_, _, window, cx| {
                        let slot = cx
                            .default_global::<T3PlanUiRegistry>()
                            .slot_mut(window.window_handle().window_id());
                        if all_done {
                            slot.set_hide_done(false);
                        } else {
                            slot.reset_filters();
                        }
                        window.refresh();
                    })),
                ),
        );
    }
    let _ = space;
    stage.into_any_element()
}
struct SharedId;
impl SharedId {
    fn for_node(id: &str) -> gpui::ElementId {
        format!("t3-dag-node-{id}").into()
    }
}
