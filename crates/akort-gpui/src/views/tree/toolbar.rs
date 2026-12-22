//! Tree toolbar.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_toolbar(
    session: &DesktopSession,
    ctx: &TreeCtx,
    layout: &LayoutRects,
    outline_active: bool,
    scope_label: String,
    world: Rect,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let focused_active = ctx.view.focused_subtree.is_some();
    let has_expanded_decks = !ctx.view.expanded_decks.is_empty();

    let canvas_target = ctx.target.clone();
    let outline_target = ctx.target.clone();
    let segment_text = theme::type_px(theme::size::CHROME_SMALL, bump);
    let modes = components::segmented([
        components::segment("tree-mode-canvas", "Canvas", !outline_active)
            .h(px(22.0))
            .text_size(segment_text)
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                choose_canvas(&canvas_target, s, true, window, cx);
            })),
        components::segment("tree-mode-outline", "Outline", outline_active)
            .h(px(22.0))
            .text_size(segment_text)
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                choose_canvas(&outline_target, s, false, window, cx);
            })),
    ]);

    let focus_target = ctx.target.clone();
    let focus_root = ctx.root_id.clone();
    let focus_btn = components::icon_button("tree-focus-subtree", "focus", focused_active)
        .tooltip(components::text_tooltip(if focused_active {
            "Show all agents"
        } else {
            "Focus selected subtree"
        }))
        .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
            let win_id = window.window_handle().window_id();
            clear_window_hover_for_interaction(win_id, cx);
            let _ = cancel_camera_tween(win_id, cx);
            let fallback = s
                .snapshot
                .agents
                .values()
                .find(|a| a.parent_id.as_deref() == Some(focus_root.as_str()))
                .and_then(|a| a.r#ref.as_ref())
                .map(|r| r.id.clone());
            focus_target.update(s, cx, |v| {
                v.focused_subtree = match v.focused_subtree {
                    Some(_) => None,
                    None => v.selected_agent_id.clone().or(fallback),
                };
                v.reset_camera();
            });
        }));

    let fit_target = ctx.target.clone();
    let fit_layout = *layout;
    let fit_btn = components::icon_button("tree-fit", "scan", false)
        .tooltip(components::tooltip_with_shortcut(
            "Fit tree to view",
            shortcuts::chord("0"),
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
            let from = current_tree_camera(
                &fit_target,
                s,
                &fit_layout,
                world,
                window.window_handle().window_id(),
                cx,
            );
            let to = auto_fit_camera(world, &fit_layout);
            start_camera_tween(&fit_target, s, &fit_layout, from, to, false, window, cx);
        }));

    let refold_all_btn = has_expanded_decks.then(|| {
        let refold_target = ctx.target.clone();
        components::icon_button("tree-refold-all", "layers", true)
            .tooltip(components::text_tooltip("Fold all expanded agents back"))
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                collapse_all_decks_for_target(
                    s,
                    &refold_target,
                    window.window_handle().window_id(),
                    cx,
                );
            }))
    });

    let status = format!("{scope_label} · {}", machine_badge_label(session));
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .size_full()
        .px(px(12.0))
        .gap(px(12.0))
        .bg(theme::BG)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(4.0))
                .child(modes)
                .child(div().w(px(4.0)))
                .when(!outline_active, |row| row.child(fit_btn))
                .child(focus_btn)
                .children(refold_all_btn),
        )
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, status)
                .min_w_0()
                .truncate(),
        )
        .into_any_element()
}

/// Records an explicit Canvas or Outline choice, which outranks the width default.
fn choose_canvas(
    target: &TreeInteractionTarget,
    session: &mut DesktopSession,
    canvas: bool,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    let window_id = window.window_handle().window_id();
    clear_window_hover_for_interaction(window_id, cx);
    cx.default_global::<hover::TreeWindowRegistry>()
        .slot_mut(window_id)
        .canvas_chosen = canvas;
    target.update(session, cx, |v| v.outline_mode = !canvas);
    cx.notify();
}
