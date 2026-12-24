//! One pinned agent pane.

use super::composer::render_composer;
use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_pane(
    session: &DesktopSession,
    mission_id: &str,
    detached: bool,
    pane: &PaneModel,
    focused: bool,
    maximized: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let header = if focused {
        focused_header(mission_id, detached, pane, maximized, bump, cx)
    } else {
        resting_header(pane, bump, cx)
    };
    let body = pane_body(pane, focused, bump, cx);
    let composer = render_composer(session, mission_id, detached, pane, focused, bump, cx);

    let focus_id = pane.id.clone();
    let card_mission = mission_id.to_owned();
    components::card()
        .id(SharedString::from(format!("grid-pane-{}", pane.id)))
        .flex_1()
        .min_h(px(0.0))
        .border_color(if focused {
            theme::FOCUS
        } else {
            theme::CARD_EDGE
        })
        .cursor_pointer()
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if detached {
                focus_grid_pane(s, true, &card_mission, &focus_id, cx);
            } else if !s.open_agent_inline_by_id(&focus_id, cx) {
                s.select_agent(Some(focus_id.clone()), cx);
            }
        }))
        .child(header)
        .child(body)
        .child(composer)
        .into_any_element()
}

fn identity(pane: &PaneModel, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_1()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .min_w_0()
        .child(components::role_tile(&pane.role_key).size(px(28.0)))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(
                    components::title(theme::size::NODE_TITLE + bump, pane.title.clone())
                        .truncate(),
                )
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        pane.harness_account.clone(),
                    )
                    .truncate(),
                ),
        )
}

fn state_pills(pane: &PaneModel) -> gpui::Div {
    let row = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(6.0));
    match pane.reconnecting_attempt {
        Some(attempt) => row.child(components::reconnecting_badge(Some(attempt))),
        None => row.child(components::state_pill(
            pane.state.label(),
            pane.state.color(),
            pane.state.fill(),
        )),
    }
}

fn header_shell() -> gpui::Div {
    div()
        .flex()
        .flex_none()
        .px(px(12.0))
        .py(px(10.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
}

fn resting_header(pane: &PaneModel, bump: f32, cx: &mut Context<DesktopSession>) -> gpui::Div {
    let menu_id = pane.id.clone();
    header_shell()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(identity(pane, bump))
        .child(state_pills(pane))
        .child(
            components::icon_button(
                SharedString::from(format!("grid-more-{}", pane.id)),
                "ellipsis",
                false,
            )
            .size(px(24.0))
            .tooltip(components::text_tooltip("Agent actions"))
            .on_click(cx.listener(move |s, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                let pos = event.position();
                s.open_context_menu_in_window(
                    menu_id.clone(),
                    (f32::from(pos.x), f32::from(pos.y)),
                    Some(window.window_handle().window_id()),
                    cx,
                );
            })),
        )
}

fn focused_header(
    mission_id: &str,
    detached: bool,
    pane: &PaneModel,
    maximized: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let surface_key = (detached, mission_id.to_owned());

    let max_id = pane.id.clone();
    let max_surface = surface_key.clone();
    let maximize_btn = components::icon_button(
        SharedString::from(format!("grid-max-{}", pane.id)),
        "maximize-2",
        maximized,
    )
    .tooltip(components::text_tooltip(if maximized {
        "Restore 2×2 grid"
    } else {
        "Maximize pane"
    }))
    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
        cx.stop_propagation();
        let ui = cx.default_global::<GridUiState>();
        if !maximized {
            ui.maximized_agents
                .insert(max_surface.clone(), max_id.clone());
        } else if ui.maximized_agents.get(&max_surface) == Some(&max_id) {
            ui.maximized_agents.remove(&max_surface);
        }
        cx.notify();
    }));

    let popout_mission = mission_id.to_owned();
    let popout_agent = pane.id.clone();
    let popout_btn = components::icon_button(
        SharedString::from(format!("grid-popout-{}", pane.id)),
        "external-link",
        false,
    )
    .tooltip(components::text_tooltip("Pop out pane"))
    .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
        cx.stop_propagation();
        s.open_or_focus_popout(
            grid_pane_popout_key(&popout_mission, &popout_agent),
            window,
            cx,
        );
    }));

    let unpin_id = pane.id.clone();
    let unpin_btn = components::icon_button(
        SharedString::from(format!("grid-unpin-{}", pane.id)),
        "pin",
        true,
    )
    .tooltip(components::text_tooltip("Unpin from grid"))
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        cx.stop_propagation();
        let ui = cx.default_global::<GridUiState>();
        if ui.maximized_agents.get(&surface_key) == Some(&unpin_id) {
            ui.maximized_agents.remove(&surface_key);
        }
        pin_to_grid_preserving_main_surface(s, detached, &unpin_id, cx);
    }));

    header_shell()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(identity(pane, bump))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_none()
                        .gap(px(2.0))
                        .child(maximize_btn)
                        .child(popout_btn)
                        .child(unpin_btn),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(state_pills(pane))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::TERTIARY,
                        format!("{} · {}", pane.stage, pane.steer_label),
                    )
                    .min_w_0()
                    .truncate(),
                ),
        )
}

fn pane_body(
    pane: &PaneModel,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let shell = div()
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .overflow_hidden();
    if pane.snippet.is_none() && pane.command_chip.is_none() {
        return shell
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .p(px(16.0))
            .child(components::icon("message-square", 16.0, theme::DISABLED))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                "No activity yet",
            ));
    }

    let thoughts = pane.thoughts.as_ref().filter(|_| focused);
    let thoughts_open = cx
        .try_global::<GridUiState>()
        .is_some_and(|s| s.expanded_thoughts.contains(&pane.id));
    let thoughts_id = pane.id.clone();
    let activity_btn = thoughts.map(|_| {
        components::ghost_button(
            SharedString::from(format!("grid-thoughts-{}", pane.id)),
            if thoughts_open {
                "Hide activity"
            } else {
                "Activity"
            },
        )
        .h(px(24.0))
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            let ui = cx.default_global::<GridUiState>();
            if !ui.expanded_thoughts.remove(&thoughts_id) {
                ui.expanded_thoughts.insert(thoughts_id.clone());
            }
            cx.notify();
        }))
    });

    shell
        .gap(px(8.0))
        .p(px(12.0))
        .children(pane.snippet.clone().map(|snippet| {
            components::text(theme::size::NODE_TITLE + bump, theme::BODY, snippet)
                .line_height(px(theme::size::CONVERSATION_LINE + bump))
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(div().children(pane.command_chip.clone().map(|chip| {
                    components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, chip)
                })))
                .children(activity_btn),
        )
        .children(thoughts.filter(|_| thoughts_open).map(|notes| {
            components::sub_card().p(px(10.0)).child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                notes.clone(),
            ))
        }))
}
