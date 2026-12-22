//! Outline drawer: one card per agent.

use super::*;

const INDENT: f32 = 16.0;
const MAX_INDENT_DEPTH: usize = 6;

pub(super) fn render_outline(
    session: &DesktopSession,
    ctx: &TreeCtx,
    layout: &LayoutRects,
    tree_layout: &TreeLayout,
    folded_counts: &HashMap<String, usize>,
    expanded_deck_ids: &HashSet<String>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let order = preorder_indices(tree_layout);
    if order.is_empty() {
        return components::empty_state(
            "network",
            "No agents yet",
            "Agents appear here as soon as this thread starts work.",
        )
        .bg(theme::BG)
        .into_any_element();
    }

    let mut column = components::page_column(760.0).gap(px(8.0)).child(
        components::section_label(format!("Agents ({})", order.len()))
            .text_size(theme::type_px(theme::size::SECTION, bump))
            .pb(px(2.0)),
    );
    for idx in order {
        let card = &tree_layout.cards[idx];
        let Some(agent) = session.agent(&card.id) else {
            continue;
        };
        let flags = CardFlags {
            lod: Lod::Full,
            zoom: 1.0,
            selected: ctx.view.selected_agent_id.as_deref() == Some(card.id.as_str()),
            hovered: false,
            folded_count: folded_counts.get(&card.id).copied().unwrap_or(0),
            expanded_deck: expanded_deck_ids.contains(&card.id),
        };
        let indent = card.depth.min(MAX_INDENT_DEPTH) as f32 * INDENT;
        column = column.child(div().w_full().pl(px(indent)).child(outline_card(
            session, ctx, &card.id, agent, card.state, flags, bump, cx,
        )));
    }

    div()
        .id("tree-outline-list")
        .size_full()
        .overflow_y_scroll()
        .bg(theme::BG)
        .p(px(16.0))
        .child(column)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn outline_card(
    session: &DesktopSession,
    ctx: &TreeCtx,
    agent_id: &str,
    agent: &v1::Agent,
    state: AgentState,
    flags: CardFlags,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let display = agent_display(agent_id, agent, session, false);
    let (fill, edge) = card_surface(state, flags.selected, false);
    let selected = flags.selected;
    let row_id = agent_id.to_owned();
    let row_target = ctx.target.clone();
    let row_mission = ctx.mission_id.clone();
    let right_id = agent_id.to_owned();
    let right_mission = ctx.mission_id.clone();
    let meta = display.meta();
    let show_role = display.role != display.title && display.role != display.summary;

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .min_w_0()
        .child(div().flex_none().child(components::icon(
            theme::role_icon_name(&agent.role_key),
            14.0 + bump,
            theme::TERTIARY,
        )))
        .child(
            div()
                .flex()
                .flex_1()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(
                    components::title(theme::size::NODE_TITLE + bump, display.title)
                        .min_w_0()
                        .truncate(),
                )
                .when(show_role, |row| {
                    row.child(
                        components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::TERTIARY,
                            display.role,
                        )
                        .flex_none(),
                    )
                }),
        )
        .children(deck_chip(ctx, agent_id, flags, cx))
        .child(state_or_reconnecting(agent, state, bump));

    components::card()
        .id(SharedString::from(format!("outline-row-{agent_id}")))
        .gap(px(5.0))
        .px(px(14.0))
        .py(px(11.0))
        .bg(fill)
        .border_color(edge)
        .cursor_pointer()
        .when(!selected, |card| card.hover(|s| s.bg(theme::RAISED)))
        .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
            open_tree_agent_inline(
                s,
                &row_target,
                &row_mission,
                &row_id,
                window.window_handle().window_id(),
                cx,
            );
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |s, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                let win_id = window.window_handle().window_id();
                cancel_window_hover_for_context_menu(win_id, window, cx);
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
        .child(header)
        .child(
            components::text(theme::size::CHROME + bump, theme::BODY, display.summary).truncate(),
        )
        .children(meta.map(|text| {
            components::mono(theme::size::MONO_COUNTER + bump, theme::TERTIARY, text).truncate()
        }))
        .children(display.progress.map(|fraction| {
            div()
                .pt(px(3.0))
                .child(components::progress_bar(fraction, state.color()))
        }))
}
