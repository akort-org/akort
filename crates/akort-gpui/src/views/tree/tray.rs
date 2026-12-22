//! Hover action tray attached to a node.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_attached_tray(
    ctx: &TreeCtx,
    layout: &LayoutRects,
    agent_id: &str,
    agent: &v1::Agent,
    watcher_paused: bool,
    geom: TrayGeometry,
    reveal_h: f32,
    progress: f32,
    inner_r: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let actions =
        tray_actions_for_stop_kind_and_watcher(operational_stop_kind(Some(agent)), watcher_paused);
    let hover_id = agent_id.to_owned();
    let hover_target = ctx.target.clone();
    let menu_anchor = more_button_menu_anchor(layout, geom);

    let right_id = agent_id.to_owned();
    let right_mission = ctx.mission_id.clone();
    let mut tray = div()
        .id(SharedString::from(format!("tree-tray-{agent_id}")))
        .flex()
        .flex_col()
        .flex_none()
        .w_full()
        .h(px(reveal_h))
        .overflow_hidden()
        .opacity(progress)
        .bg(theme::TRAY)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |s, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                let win_id = window.window_handle().window_id();
                cx.default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id)
                    .hover
                    .cancel_pending_enter();
                open_tree_context_menu(
                    s,
                    &right_mission,
                    &right_id,
                    MenuAnchor::new(f32::from(event.position.x), f32::from(event.position.y)),
                    Some(win_id),
                    cx,
                );
            }),
        )
        .on_hover(cx.listener(move |s, is_hovered: &bool, window, cx| {
            handle_surface_hover(s, &hover_target, &hover_id, false, *is_hovered, window, cx);
        }));

    tray = if geom.flipped_above {
        tray.justify_end().rounded_t(px(inner_r)).rounded_b(px(0.0))
    } else {
        tray.justify_start()
            .rounded_t(px(0.0))
            .rounded_b(px(inner_r))
    };

    let divider = div()
        .w_full()
        .h(px(1.0))
        .flex_none()
        .bg(theme::hairline_rgba());

    let pad_x = if geom.compact { 4.0 } else { 6.0 };
    let gap_x = if geom.compact { 2.0 } else { 4.0 };
    let label_size = if geom.compact {
        11.0 + bump
    } else {
        theme::size::TRAY_LABEL + bump
    };

    let mut left_group = div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .overflow_hidden()
        .gap(px(gap_x));
    let mut right_group = div().flex().flex_row().flex_none().items_center();

    for (idx, action) in actions.into_iter().enumerate() {
        let target_id = agent_id.to_owned();
        let target = ctx.target.clone();
        let mission_id = ctx.mission_id.clone();
        let kind = action.kind;
        let is_more = kind == TrayActionKind::More;

        let mut btn = div()
            .id(SharedString::from(format!("tray-{agent_id}-{idx}")))
            .flex()
            .items_center()
            .justify_center()
            .h(px(20.0))
            .rounded(px(theme::radius::CHIP))
            .cursor_pointer()
            .font_family(theme::FONT_SANS)
            .text_size(px(label_size))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::BODY)
            .hover(move |s| {
                if action.danger {
                    s.bg(theme::STATUS_RED).text_color(theme::DANGER)
                } else {
                    s.bg(theme::RAISED).text_color(theme::INK)
                }
            });

        if is_more {
            btn = btn
                .flex_none()
                .w(px(MORE_BUTTON_W))
                .tooltip(components::text_tooltip("More actions"))
                .child(components::icon("ellipsis", 13.0, theme::BODY));
        } else {
            btn = btn
                .flex_row()
                .gap(px(if geom.compact { 3.0 } else { 4.0 }))
                .min_w_0()
                .px(px(if geom.compact { 4.0 } else { 6.0 }))
                .whitespace_nowrap();
            btn = match kind {
                TrayActionKind::Open => {
                    btn.tooltip(components::tooltip_with_shortcut("Open agent", "↵"))
                }
                TrayActionKind::Stop => btn.tooltip(components::text_tooltip("Stop agent")),
                TrayActionKind::StopSubtree => {
                    btn.tooltip(components::text_tooltip("Stop agent and subtree"))
                }
                TrayActionKind::Pause => btn.tooltip(components::text_tooltip("Pause watcher")),
                TrayActionKind::Resume => btn.tooltip(components::text_tooltip("Resume watcher")),
                _ => btn.tooltip(components::text_tooltip(action.label)),
            };
            if let Some(icon_name) = action.icon {
                btn = btn.child(components::icon(icon_name, 11.0, theme::BODY));
            }
            btn = btn.child(div().min_w_0().truncate().child(action.label));
        }

        btn = btn.on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
            cx.stop_propagation();
            match kind {
                TrayActionKind::Open => {
                    open_tree_agent_inline(
                        s,
                        &target,
                        &mission_id,
                        &target_id,
                        window.window_handle().window_id(),
                        cx,
                    );
                }
                TrayActionKind::Stop
                | TrayActionKind::StopSubtree
                | TrayActionKind::Pause
                | TrayActionKind::Resume
                | TrayActionKind::Kill => {
                    if let Some(agent_target) =
                        resolve_tree_agent_target(s, &mission_id, &target_id)
                    {
                        s.dispatch_agent_action(
                            agent_target,
                            AgentAction::StopAgentOrSubtree,
                            window,
                            cx,
                        );
                    } else {
                        s.stop_agent(&target_id, cx);
                    }
                }
                TrayActionKind::More => {
                    let win_id = window.window_handle().window_id();
                    cx.default_global::<hover::TreeWindowRegistry>()
                        .slot_mut(win_id)
                        .hover
                        .cancel_pending_enter();
                    open_tree_context_menu(
                        s,
                        &mission_id,
                        &target_id,
                        menu_anchor,
                        Some(win_id),
                        cx,
                    );
                }
                TrayActionKind::Split
                | TrayActionKind::Todos
                | TrayActionKind::Focus
                | TrayActionKind::Logs => {}
            }
        }));

        if action.separator_before {
            right_group = right_group.child(btn);
        } else {
            left_group = left_group.child(btn);
        }
    }

    let action_row = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(TRAY_H - 1.0))
        .px(px(pad_x))
        .gap(px(gap_x))
        .child(left_group)
        .child(right_group);

    if geom.flipped_above {
        tray.child(action_row).child(divider).into_any_element()
    } else {
        tray.child(divider).child(action_row).into_any_element()
    }
}
