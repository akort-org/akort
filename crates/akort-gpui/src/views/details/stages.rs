//! Stages, checklist and queued follow-ups.

use super::*;

pub(super) fn render_stages(
    session: &DesktopSession,
    selected_agent_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let acked = cx
        .try_global::<DetailsUiState>()
        .is_some_and(|s| s.escalation_acknowledged);

    let agent = selected_agent_id.and_then(|id| session.agent(id));
    let agent_title = agent
        .map(|a| a.title.clone())
        .or_else(|| selected_agent_id.map(str::to_owned))
        .unwrap_or_else(|| "Agent".to_owned());
    let thread_id = selected_agent_id
        .and_then(|id| session.resolve_agent_target(id))
        .map(|t| t.thread_id)
        .or_else(|| agent.map(|a| a.thread_id.clone()));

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
            .child(
                components::primary_button(
                    "details-ack-escalation",
                    if acked {
                        "Escalation acknowledged"
                    } else {
                        "Acknowledge escalation"
                    },
                )
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<DetailsUiState>();
                    ui.escalation_acknowledged = !ui.escalation_acknowledged;
                    cx.notify();
                })),
            ),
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
        .child(page_body().child(track).child(checklist).child(agent_todos))
        .into_any_element()
}
