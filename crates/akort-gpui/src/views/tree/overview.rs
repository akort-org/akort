//! Minimap and zoom controls.

use super::*;

pub(super) fn clamp_minimap_viewport(vp_rect: Rect, inner: Rect) -> Rect {
    let x0 = vp_rect.x.clamp(inner.x, (inner.right() - 6.0).max(inner.x));
    let y0 = vp_rect
        .y
        .clamp(inner.y, (inner.bottom() - 6.0).max(inner.y));
    let x1 = vp_rect
        .right()
        .clamp((x0 + 6.0).min(inner.right()), inner.right());
    let y1 = vp_rect
        .bottom()
        .clamp((y0 + 6.0).min(inner.bottom()), inner.bottom());
    Rect::new(x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0))
}

pub(super) fn render_minimap(
    ctx: &TreeCtx,
    layout: &LayoutRects,
    body_rect: Rect,
    mm_rect: Rect,
    minimap: Arc<MinimapCache>,
    camera: Camera,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let inner = Rect::new(
        MINIMAP_PAD,
        MINIMAP_PAD,
        (mm_rect.w - MINIMAP_PAD * 2.0).max(1.0),
        (mm_rect.h - MINIMAP_PAD * 2.0).max(1.0),
    );
    let world = minimap.world;
    let vp_rect = minimap.viewport_rect(&camera, body_rect.w, body_rect.h, inner);
    debug_assert!(minimap.buckets.len() <= MINIMAP_BUCKETS_MAX);

    let paint_map = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let cols = minimap.cols;
            let rows = minimap.rows;
            if cols > 0 && rows > 0 && !minimap.buckets.is_empty() {
                let cw = inner.w / cols as f32;
                let ch = inner.h / rows as f32;
                let pill_w = (cw - 2.0).clamp(3.0, 18.0);
                let pill_h = (ch - 2.0).clamp(3.0, 8.0);
                let cell_center = |idx: usize| -> (f32, f32) {
                    let col = idx % cols;
                    let row = idx / cols;
                    (
                        inner.x + (col as f32 + 0.5) * cw,
                        inner.y + (row as f32 + 0.5) * ch,
                    )
                };

                if !minimap.links.is_empty() {
                    let mut links_path = PathBuilder::stroke(px(1.0));
                    for &(pb, cb) in &minimap.links {
                        let (ax, ay) = cell_center(usize::from(pb));
                        let (bx, by) = cell_center(usize::from(cb));
                        let mid_x = (ax + bx) * 0.5;
                        links_path
                            .move_to(point(bounds.origin.x + px(ax), bounds.origin.y + px(ay)));
                        links_path
                            .line_to(point(bounds.origin.x + px(mid_x), bounds.origin.y + px(ay)));
                        links_path
                            .line_to(point(bounds.origin.x + px(mid_x), bounds.origin.y + px(by)));
                        links_path
                            .line_to(point(bounds.origin.x + px(bx), bounds.origin.y + px(by)));
                    }
                    if let Ok(path) = links_path.build() {
                        window.paint_path(path, theme::EDGE.alpha(0.55));
                    }
                }

                for (i, bucket) in minimap.buckets.iter().enumerate() {
                    let Some(dom) = bucket.dominant() else {
                        continue;
                    };
                    let (cx, cy) = cell_center(i);
                    let alpha = (0.45 + (bucket.total().min(8) as f32) * 0.065).min(0.95);
                    let cell = Bounds::new(
                        point(
                            bounds.origin.x + px(cx - pill_w * 0.5),
                            bounds.origin.y + px(cy - pill_h * 0.5),
                        ),
                        size(px(pill_w), px(pill_h)),
                    );
                    window.paint_quad(fill(cell, dom.color().alpha(alpha)));
                }
            }
            // Camera update paints strictly this single stroked viewport rectangle (four lines).
            let clamped = clamp_minimap_viewport(vp_rect, inner);
            let _ = rect_outline(clamped);
            window.paint_quad(outline(
                Bounds::new(
                    point(
                        bounds.origin.x + px(clamped.x),
                        bounds.origin.y + px(clamped.y),
                    ),
                    size(px(clamped.w), px(clamped.h)),
                ),
                theme::PATH,
                BorderStyle::Solid,
            ));
        },
    )
    .size_full();

    let mm_origin = (
        layout.panel_body.x + mm_rect.x + MINIMAP_PAD,
        layout.panel_body.y + mm_rect.y + MINIMAP_PAD,
    );
    let layout_mm = *layout;
    let mm_target = ctx.target.clone();
    let pan_to_point = move |s: &mut DesktopSession,
                             pos: Point<Pixels>,
                             window_id: WindowId,
                             cx: &mut Context<DesktopSession>| {
        if world.w <= 0.0 || world.h <= 0.0 {
            return;
        }
        let fx = ((f32::from(pos.x) - mm_origin.0) / inner.w).clamp(0.0, 1.0);
        let fy = ((f32::from(pos.y) - mm_origin.1) / inner.h).clamp(0.0, 1.0);
        let wx = world.x + fx * world.w;
        let wy = world.y + fy * world.h;
        move_camera(&mm_target, s, &layout_mm, world, window_id, cx, |cam| {
            cam.pan = (
                wx - body_rect.w / (2.0 * cam.zoom),
                wy - body_rect.h / (2.0 * cam.zoom),
            );
        });
    };
    let pan_move = pan_to_point.clone();

    placed(mm_rect)
        .id("tree-minimap")
        .rounded(px(theme::radius::INPUT))
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |s, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                let win_id = window.window_handle().window_id();
                cx.default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id)
                    .drag = hover::DragState::Minimap;
                pan_to_point(s, event.position, win_id, cx);
            }),
        )
        .on_mouse_move(cx.listener(move |s, event: &MouseMoveEvent, window, cx| {
            let win_id = window.window_handle().window_id();
            let dragging_minimap = matches!(
                cx.default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id)
                    .drag,
                hover::DragState::Minimap
            );
            if event.dragging() && dragging_minimap {
                pan_move(s, event.position, win_id, cx);
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                cx.stop_propagation();
                let win_id = window.window_handle().window_id();
                cx.default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id)
                    .drag = hover::DragState::None;
            }),
        )
        .child(paint_map)
        .into_any_element()
}

pub(super) fn render_zoom_controls(
    ctx: &TreeCtx,
    layout: &LayoutRects,
    body_rect: Rect,
    world: Rect,
    camera: Camera,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let center = (body_rect.w / 2.0, body_rect.h / 2.0);
    let layout_out = *layout;
    let layout_reset = *layout;
    let layout_in = *layout;
    let out_target = ctx.target.clone();
    let reset_target = ctx.target.clone();
    let in_target = ctx.target.clone();
    let pct = format!("{}%", (camera.zoom * 100.0).round() as i32);

    div()
        .absolute()
        .left(px(MINIMAP_MARGIN))
        .bottom(px(MINIMAP_MARGIN))
        .flex()
        .flex_row()
        .items_center()
        .h(px(28.0))
        .rounded(px(theme::radius::INPUT))
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()),
        )
        .child(
            div()
                .id("tree-zoom-out")
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.0))
                .cursor_pointer()
                .text_color(theme::BODY)
                .hover(|s| s.text_color(theme::INK))
                .tooltip(components::tooltip_with_shortcut(
                    "Zoom out",
                    shortcuts::chord("-"),
                ))
                .child(components::icon("minus", 12.0, theme::BODY))
                .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                    move_camera(
                        &out_target,
                        s,
                        &layout_out,
                        world,
                        window.window_handle().window_id(),
                        cx,
                        |cam| {
                            zoom_camera_at(cam, center, cam.zoom / ZOOM_STEP);
                        },
                    );
                })),
        )
        .child(
            div()
                .id("tree-zoom-reset")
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
                .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                    let from = current_tree_camera(
                        &reset_target,
                        s,
                        &layout_reset,
                        world,
                        window.window_handle().window_id(),
                        cx,
                    );
                    let mut to = from;
                    zoom_camera_at(&mut to, center, 1.0);
                    start_camera_tween(&reset_target, s, &layout_reset, from, to, true, window, cx);
                })),
        )
        .child(
            div()
                .id("tree-zoom-in")
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.0))
                .cursor_pointer()
                .text_color(theme::BODY)
                .hover(|s| s.text_color(theme::INK))
                .tooltip(components::tooltip_with_shortcut(
                    "Zoom in",
                    shortcuts::chord("+"),
                ))
                .child(components::icon("plus", 12.0, theme::BODY))
                .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                    move_camera(
                        &in_target,
                        s,
                        &layout_in,
                        world,
                        window.window_handle().window_id(),
                        cx,
                        |cam| {
                            zoom_camera_at(cam, center, cam.zoom * ZOOM_STEP);
                        },
                    );
                })),
        )
        .into_any_element()
}
