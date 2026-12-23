//! Active model route of the selected agent.

use super::*;

pub(super) fn render_route(
    session: &DesktopSession,
    selected_agent_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let Some(agent_id) = selected_agent_id else {
        return components::empty_state(
            "arrow-left-right",
            "No agent selected",
            "Pick an agent to see its model route and context handoffs.",
        )
        .into_any_element();
    };

    let route = resolve_agent_route_view(&session.snapshot, agent_id);
    let agent_title = session
        .agent(agent_id)
        .map_or_else(|| agent_id.to_owned(), |a| a.title.clone());

    let change_id = agent_id.to_owned();
    let mut header_actions = div().flex().flex_row().items_center().gap(px(6.0));
    if route.can_switch_back {
        let fb_id = agent_id.to_owned();
        header_actions = header_actions.child(
            components::secondary_button("details-route-failback", "Switch back")
                .gap(px(5.0))
                .child(components::icon("rotate-ccw", 12.0, theme::ACCENT))
                .tooltip(components::text_tooltip(
                    "Switch agent back to its primary route",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.failback_agent(&fb_id, cx);
                })),
        );
    }
    header_actions = header_actions.child(
        components::primary_button("details-route-change", "Change route").on_click(cx.listener(
            move |s, _: &ClickEvent, _, cx| {
                s.open_route_picker_for(Some(change_id.clone()), cx);
            },
        )),
    );

    let mut active_route_card = card()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::title(
                    theme::size::NODE_TITLE + bump,
                    format!("Model route for {agent_title}"),
                ))
                .child(header_actions),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    components::text(
                        theme::size::NODE_TITLE + bump,
                        theme::INK,
                        route.display_full.clone(),
                    )
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    format!("revision {}", route.pin_generation),
                )),
        )
        .child(components::hairline_h())
        .child(route_kv_row(
            "Harness",
            if route.harness_key.is_empty() {
                "Default"
            } else {
                &route.harness_key
            },
            bump,
        ))
        .child(route_kv_row(
            "Model",
            if route.model_key.is_empty() {
                "Default"
            } else {
                &route.model_key
            },
            bump,
        ))
        .child(route_kv_row(
            "Account",
            if route.account_key.is_empty() {
                "Unpinned"
            } else {
                &route.account_key
            },
            bump,
        ));

    if let Some(pct) = route.quota_remaining_pct {
        let quota_value = match &route.quota_reset_hint {
            Some(hint) => format!("{pct}% remaining · {hint}"),
            None => format!("{pct}% remaining"),
        };
        active_route_card = active_route_card
            .child(components::hairline_h())
            .child(route_kv_row("Quota", &quota_value, bump));
    }

    let handoff_card = match &route.latest_handoff {
        Some(ev) => {
            let from = ev
                .from_route
                .as_ref()
                .map(|r| r.model_key.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("previous route");
            let to = ev
                .to_route
                .as_ref()
                .map(|r| r.model_key.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("current route");
            card()
                .child(section_header("Latest context handoff", bump))
                .child(components::mono(
                    theme::size::CHROME + bump,
                    theme::INK,
                    format!("{from} → {to}"),
                ))
        }
        None => card()
            .child(section_header("Context handoff", bump))
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "No context handoffs recorded for this agent in the current thread.",
            )),
    };

    page("details-route-scroll")
        .child(page_body().child(active_route_card).child(handoff_card))
        .into_any_element()
}
