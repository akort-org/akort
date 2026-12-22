//! Stages, checklist and queued follow-ups.

use super::*;

pub(super) fn render_stages(
    session: &DesktopSession,
    selected_agent_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let agent = selected_agent_id.and_then(|id| session.agent(id));
    let agent_title = agent
        .map(|a| a.title.clone())
        .or_else(|| selected_agent_id.map(str::to_owned))
        .unwrap_or_else(|| "Agent".to_owned());
    let thread_id = selected_agent_id
        .and_then(|id| session.resolve_agent_target(id))
        .map(|t| t.thread_id)
        .or_else(|| agent.map(|a| a.thread_id.clone()));

    let queued_todos: Vec<(String, String, theme::Token)> = thread_id
        .as_deref()
        .map(|tid| {
            session
                .snapshot
                .queue_view(tid)
                .into_iter()
                .map(|item| {
                    let label = item
                        .text
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| format!("Queued item {}", item.item_id));
                    let (state, color) = if item.held {
                        ("Held".to_owned(), AgentState::NeedsYou.color())
                    } else {
                        ("Queued".to_owned(), AgentState::Waiting.color())
                    };
                    (label, state, color)
                })
                .collect()
        })
        .unwrap_or_default();

    if !session.is_shadow() && queued_todos.is_empty() {
        return components::empty_state(
            "list-checks",
            "No stage data yet",
            format!("This thread isn't reporting stages, and nothing is queued for {agent_title}."),
        )
        .into_any_element();
    }

    let mut agent_todos = card().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(components::title(
                theme::size::NODE_TITLE + bump,
                format!("Queued for {agent_title}"),
            ))
            .when(session.is_shadow(), |row| row.child(ack_button(cx))),
    );
    if queued_todos.is_empty() {
        agent_todos = agent_todos.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "Nothing queued.",
        ));
    } else {
        for (index, (title, state, color)) in queued_todos.into_iter().enumerate() {
            if index > 0 {
                agent_todos = agent_todos.child(components::hairline_h());
            }
            agent_todos = agent_todos.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(components::text(
                        theme::size::CHROME + bump,
                        theme::INK,
                        title,
                    ))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        color,
                        state,
                    )),
            );
        }
    }

    page("details-stages-scroll")
        .child(
            page_body()
                .when(session.is_shadow(), |body| {
                    body.children(demo_progress(bump))
                })
                .child(agent_todos),
        )
        .into_any_element()
}

fn ack_button(cx: &mut Context<DesktopSession>) -> gpui::Stateful<gpui::Div> {
    let acked = cx
        .try_global::<DetailsUiState>()
        .is_some_and(|s| s.escalation_acknowledged);
    components::primary_button(
        "details-ack-escalation",
        if acked {
            "Escalation acknowledged"
        } else {
            "Acknowledge escalation"
        },
    )
    .debug_selector(|| "details-ack-escalation".to_owned())
    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
        let ui = cx.default_global::<DetailsUiState>();
        ui.escalation_acknowledged = !ui.escalation_acknowledged;
        cx.notify();
    }))
}

/// Sample stages and checklist for the shadow backend only.
fn demo_progress(bump: f32) -> [gpui::Div; 2] {
    let stages = [
        ("Research", true, false),
        ("Spec", true, false),
        ("Build", false, true),
        ("Review", false, false),
        ("Verify", false, false),
        ("Ship", false, false),
    ];

    let track = card().child(section_header("Stages", bump)).child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(6.0))
            .children(
                stages
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, done, current))| {
                        let chip = div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .h(px(26.0))
                            .px(px(10.0))
                            .rounded_full()
                            .bg(if current {
                                theme::TINT
                            } else if done {
                                theme::STATUS_POSITIVE
                            } else {
                                theme::TILE
                            })
                            .border_1()
                            .border_color(if current {
                                theme::PRIMARY
                            } else {
                                theme::CARD_EDGE
                            })
                            .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                            .text_color(if current {
                                theme::INK
                            } else if done {
                                AgentState::Running.color()
                            } else {
                                theme::MUTED
                            })
                            .child(if done {
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(components::icon(
                                        "check",
                                        12.0,
                                        AgentState::Running.color(),
                                    ))
                                    .child(name)
                            } else {
                                div().child(name)
                            });
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(chip)
                            .when(i < 5, |el| {
                                el.child(components::icon("arrow-right", 12.0, theme::TERTIARY))
                            })
                    }),
            ),
    );

    let checks = [
        ("PositionEvent schema frozen", true),
        ("Map view courier interpolation", true),
        ("Replay fixtures seeded (8 cases)", true),
        ("Stream reconnect backoff verified", true),
        ("Refresh cadence confirmed by owner", false),
        ("Offline fallback marker gate", false),
    ];

    let mut checklist = card().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(components::title(
                theme::size::NODE_TITLE + bump,
                "Build checklist",
            ))
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::MUTED,
                "4 of 6 done",
            )),
    );
    for (title, ok) in checks {
        checklist = checklist.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(
                    if ok { "circle-check" } else { "circle" },
                    13.0,
                    if ok {
                        AgentState::Running.color()
                    } else {
                        theme::TERTIARY
                    },
                ))
                .child(components::text(
                    theme::size::CHROME + bump,
                    if ok { theme::BODY } else { theme::MUTED },
                    title,
                )),
        );
    }

    [track, checklist]
}
