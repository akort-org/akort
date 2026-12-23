//! Canvas node cards and their deck chips.

use super::*;

#[derive(Debug, Clone, Copy)]
pub(super) struct CardFlags {
    pub(super) lod: Lod,
    pub(super) zoom: f32,
    pub(super) selected: bool,
    pub(super) hovered: bool,
    pub(super) folded_count: usize,
    pub(super) expanded_deck: bool,
}

/// Cards, decks and trays share one radius so stacked corners stay concentric.
pub(super) fn card_radius(zoom: f32) -> f32 {
    (theme::radius::CARD * zoom).clamp(theme::radius::CHIP, theme::radius::CARD)
}

/// Fill and edge of an agent card: tinted when selected, amber when it needs you, neutral otherwise.
pub(super) fn card_surface(state: AgentState, selected: bool, hovered: bool) -> (Token, Token) {
    if selected {
        (theme::TINT, theme::BORDER_PRIMARY)
    } else if hovered {
        (theme::RAISED, theme::HOVER_EDGE)
    } else if state == AgentState::NeedsYou {
        (theme::PANEL, theme::BORDER_AMBER)
    } else {
        (theme::PANEL, theme::CARD_EDGE)
    }
}

pub(super) fn agent_state_pill(state: AgentState, bump: f32) -> gpui::Div {
    components::state_pill(state.label(), state.color(), state.fill())
        .whitespace_nowrap()
        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_standalone_card(
    session: &DesktopSession,
    ctx: &TreeCtx,
    layout: &LayoutRects,
    agent_id: &str,
    state: AgentState,
    rect: Rect,
    flags: CardFlags,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let Some(agent) = session.agent(agent_id) else {
        return div().into_any_element();
    };
    render_card_body(
        session, ctx, layout, agent_id, agent, state, rect, flags, false, false, cx,
    )
    .into_any_element()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_unified_hover_card(
    session: &DesktopSession,
    ctx: &TreeCtx,
    layout: &LayoutRects,
    agent_id: &str,
    state: AgentState,
    screen_rect: Rect,
    geom: TrayGeometry,
    progress: f32,
    flags: CardFlags,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let Some(agent) = session.agent(agent_id) else {
        return div().into_any_element();
    };
    let reveal_h = (TRAY_H * progress).clamp(0.0, TRAY_H);
    let wrapper_rect = if geom.flipped_above {
        let top = (screen_rect.y - reveal_h).max(0.0);
        Rect::new(
            screen_rect.x,
            top,
            screen_rect.w,
            screen_rect.bottom() - top,
        )
    } else {
        Rect::new(
            screen_rect.x,
            screen_rect.y,
            screen_rect.w,
            screen_rect.h + reveal_h,
        )
    };
    let outer_r = card_radius(flags.zoom);
    let inner_r = outer_r - 1.0;

    let card_body = render_card_body(
        session,
        ctx,
        layout,
        agent_id,
        agent,
        state,
        screen_rect,
        flags,
        true,
        geom.flipped_above,
        cx,
    );
    let watcher_paused = session.is_watcher_agent_paused(agent_id);
    let tray = render_attached_tray(
        ctx,
        layout,
        agent_id,
        agent,
        watcher_paused,
        geom,
        reveal_h,
        progress,
        inner_r,
        cx,
    );

    let (fill, edge) = card_surface(state, flags.selected, true);
    let mut wrapper = placed(wrapper_rect)
        .flex()
        .flex_col()
        .rounded(px(outer_r))
        .overflow_hidden()
        .bg(fill)
        .border_1()
        .border_color(edge)
        .shadow_md();
    if geom.flipped_above {
        wrapper = wrapper.child(tray).child(card_body);
    } else {
        wrapper = wrapper.child(card_body).child(tray);
    }
    wrapper.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_card_body(
    session: &DesktopSession,
    ctx: &TreeCtx,
    layout: &LayoutRects,
    agent_id: &str,
    agent: &v1::Agent,
    state: AgentState,
    rect: Rect,
    flags: CardFlags,
    inside_unified_wrapper: bool,
    flipped_above: bool,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let id_click = agent_id.to_owned();
    let id_hover = agent_id.to_owned();
    let click_target = ctx.target.clone();
    let click_mission = ctx.mission_id.clone();
    let hover_target = ctx.target.clone();
    let radius = card_radius(flags.zoom).min(rect.h * 0.5);
    let (fill, edge) = card_surface(state, flags.selected, flags.hovered);

    let mut card = if inside_unified_wrapper {
        let base = div()
            .id(SharedString::from(format!("tree-card-{agent_id}")))
            .flex_1()
            .w_full()
            .min_h(px(0.0))
            .overflow_hidden();
        if flipped_above {
            base.rounded_b(px(radius - 1.0))
        } else {
            base.rounded_t(px(radius - 1.0))
        }
    } else {
        placed(rect)
            .id(SharedString::from(format!("tree-card-{agent_id}")))
            .rounded(px(radius))
            .overflow_hidden()
            .border_1()
            .border_color(edge)
    };

    card = card
        .debug_selector(|| format!("tree-card-{agent_id}"))
        .flex()
        .flex_col()
        .bg(fill)
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |s, _: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                open_tree_agent_inline(
                    s,
                    &click_target,
                    &click_mission,
                    &id_click,
                    window.window_handle().window_id(),
                    cx,
                );
            }),
        )
        .on_hover(cx.listener(move |s, is_hovered: &bool, window, cx| {
            handle_surface_hover(s, &hover_target, &id_hover, true, *is_hovered, window, cx);
        }));

    let id_right = agent_id.to_owned();
    let right_mission = ctx.mission_id.clone();
    card = card.on_mouse_down(
        MouseButton::Right,
        cx.listener(move |s, event: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let win_id = window.window_handle().window_id();
            cancel_window_hover_for_context_menu(win_id, window, cx);
            open_tree_context_menu(
                s,
                &right_mission,
                &id_right,
                MenuAnchor::new(f32::from(event.position.x), f32::from(event.position.y)),
                Some(win_id),
                cx,
            );
        }),
    );

    let content = match flags.lod {
        Lod::Micro => micro_content(agent_id, agent, state, flags),
        Lod::Compact => compact_content(session, ctx, layout, agent_id, agent, state, flags, cx),
        Lod::Full => full_content(
            session, ctx, layout, agent_id, agent, state, rect, flags, cx,
        ),
    };
    card.child(content)
}

fn micro_content(
    agent_id: &str,
    agent: &v1::Agent,
    state: AgentState,
    flags: CardFlags,
) -> gpui::Div {
    div()
        .flex_1()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(6.0))
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(components::icon(
                    theme::role_icon_name(&agent.role_key),
                    12.0,
                    theme::MUTED,
                ))
                .child(state_icon(
                    SharedString::from(format!("tree-micro-run-{agent_id}")),
                    state,
                    12.0,
                )),
        )
        .when(flags.folded_count > 0, |body| {
            body.child(components::mono(
                theme::size::MONO_COUNTER,
                theme::MUTED,
                format!("+{}", flags.folded_count),
            ))
        })
}

#[allow(clippy::too_many_arguments)]
fn compact_content(
    session: &DesktopSession,
    ctx: &TreeCtx,
    layout: &LayoutRects,
    agent_id: &str,
    agent: &v1::Agent,
    state: AgentState,
    flags: CardFlags,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let bump = layout.type_bump;
    let display = agent_display(agent_id, agent, session, true);
    div()
        .flex_1()
        .flex()
        .flex_col()
        .justify_center()
        .px(px(10.0))
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(node_title(display.title, theme::size::CHROME + bump)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(4.0))
                .overflow_hidden()
                .child(state_or_reconnecting(agent, state, bump))
                .children(deck_chip(ctx, agent_id, flags, cx)),
        )
}

fn node_title(title: String, size: f32) -> gpui::Div {
    components::title(size, title).flex_1().min_w_0().truncate()
}

/// The Reconnecting overlay replaces the state pill while it lasts, so a card carries one pill.
pub(super) fn state_or_reconnecting(agent: &v1::Agent, state: AgentState, bump: f32) -> gpui::Div {
    match theme::reconnecting_overlay(state, agent.overlay.as_ref()) {
        Some(_) => components::reconnecting_badge(agent.overlay.as_ref().map(|o| o.attempt)),
        None => agent_state_pill(state, bump),
    }
}

pub(super) fn deck_chip(
    ctx: &TreeCtx,
    agent_id: &str,
    flags: CardFlags,
    cx: &mut Context<DesktopSession>,
) -> Option<gpui::Stateful<gpui::Div>> {
    if flags.folded_count > 0 {
        Some(render_folded_chip(
            &ctx.target,
            agent_id,
            flags.folded_count,
            cx,
        ))
    } else {
        flags
            .expanded_deck
            .then(|| render_refold_chip(&ctx.target, agent_id, cx))
    }
}

#[allow(clippy::too_many_arguments)]
fn full_content(
    session: &DesktopSession,
    ctx: &TreeCtx,
    layout: &LayoutRects,
    agent_id: &str,
    agent: &v1::Agent,
    state: AgentState,
    rect: Rect,
    flags: CardFlags,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let bump = layout.type_bump;
    let dense = rect.w < 200.0;
    let compact = layout.mode == LayoutMode::Portrait || rect.w < 240.0;
    let display = agent_display(agent_id, agent, session, compact);
    let pill = state_or_reconnecting(agent, state, bump);
    let meta = if compact {
        display
            .tokens
            .as_deref()
            .map(|tokens| tokens.trim_end_matches(" tok").to_owned())
    } else {
        display.meta()
    };

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .child(div().flex_none().child(components::icon(
            theme::role_icon_name(&agent.role_key),
            13.0 + bump,
            theme::TERTIARY,
        )))
        .child(node_title(display.title, theme::size::NODE_TITLE + bump));

    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .min_w_0()
        .overflow_hidden()
        // Wrapping inside a one-row box drops a token count that cannot fit whole.
        .when(compact, |row| row.flex_wrap().h(px(20.0)))
        .child(pill)
        .children(deck_chip(ctx, agent_id, flags, cx))
        .children(meta.map(|text| {
            let meta = components::mono(theme::size::MONO_COUNTER + bump, theme::TERTIARY, text);
            if compact {
                meta.flex_none().whitespace_nowrap()
            } else {
                meta.min_w_0().truncate()
            }
        }));

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .justify_between()
        .px(px(if dense { 11.0 } else { 14.0 }))
        .py(px(if rect.h < 105.0 { 8.0 } else { 11.0 }))
        .child(header)
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                display.summary,
            )
            .truncate(),
        )
        .child(footer)
        .children(
            display
                .progress
                .map(|fraction| components::progress_bar(fraction, state.color()).flex_none()),
        )
}

fn chip_shell(id: String) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(18.0))
        .min_w(px(18.0))
        .px(px(6.0))
        .rounded_full()
        .bg(theme::TRAY)
        .cursor_pointer()
        .whitespace_nowrap()
        .hover(|s| s.bg(theme::SURFACE_ACTIVE))
}

fn on_deck_toggle(
    chip: gpui::Stateful<gpui::Div>,
    target: &TreeInteractionTarget,
    agent_id: &str,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let deck_id = agent_id.to_owned();
    let target = target.clone();
    chip.on_mouse_down(
        MouseButton::Left,
        cx.listener(move |s, _: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            toggle_tree_deck_for_target(
                s,
                &target,
                &deck_id,
                window.window_handle().window_id(),
                cx,
            );
        }),
    )
    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
        cx.stop_propagation();
    }))
}

fn render_folded_chip(
    target: &TreeInteractionTarget,
    agent_id: &str,
    folded_count: usize,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let chip = chip_shell(format!("tree-fold-{agent_id}"))
        .tooltip(components::text_tooltip(format!(
            "Expand {folded_count} folded agents"
        )))
        .child(components::mono(
            theme::size::MONO_COUNTER,
            theme::MUTED,
            format!("+{folded_count}"),
        ));
    on_deck_toggle(chip, target, agent_id, cx)
}

fn render_refold_chip(
    target: &TreeInteractionTarget,
    agent_id: &str,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let chip = chip_shell(format!("tree-refold-{agent_id}"))
        .tooltip(components::text_tooltip("Fold these agents back"))
        .child(components::icon("layers", 11.0, theme::BODY));
    on_deck_toggle(chip, target, agent_id, cx)
}
