//! Watcher cadence, triggers and runs.

use super::*;

pub(super) fn resolve_watcher_target(session: &DesktopSession) -> Option<AgentTarget> {
    if let Some(selected_id) = session.selected_agent_id.as_deref()
        && session
            .snapshot
            .agents
            .get(selected_id)
            .is_some_and(|a| a.role_key == "watcher")
        && let Some(target) = session.resolve_agent_target(selected_id)
    {
        return Some(target);
    }
    if let Some(id) = session
        .snapshot
        .agents
        .iter()
        .find(|(id, a)| {
            a.role_key == "watcher" && session.mission_id_for_agent(id) == session.active_mission_id
        })
        .map(|(id, _)| id.clone())
        && let Some(target) = session.resolve_agent_target(&id)
    {
        return Some(target);
    }
    if let Some(id) = session
        .snapshot
        .agents
        .iter()
        .find(|(_, a)| a.role_key == "watcher")
        .map(|(id, _)| id.clone())
        && let Some(target) = session.resolve_agent_target(&id)
    {
        return Some(target);
    }
    session
        .composer_target_agent_id()
        .and_then(|id| session.resolve_agent_target(&id))
}

pub(super) fn render_watcher(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let watcher_target = resolve_watcher_target(session);
    let watcher_agent = watcher_target
        .as_ref()
        .and_then(|target| session.snapshot.agents.get(&target.agent_id));
    let live = !session.is_shadow();
    if live && watcher_agent.is_none_or(|agent| agent.role_key != "watcher") {
        return components::empty_state(
            "radar",
            "No watcher yet",
            "This thread has no watcher agent reporting.",
        )
        .into_any_element();
    }
    let watcher_paused = watcher_target
        .as_ref()
        .is_some_and(|target| session.is_watcher_agent_paused(&target.agent_id))
        || watcher_agent.is_some_and(is_watcher_paused);
    let wire_state = watcher_agent.and_then(|agent| AgentState::from_wire(agent.state));
    let watcher_state = if watcher_paused {
        wire_state
            .filter(|state| matches!(state, AgentState::Queued | AgentState::Stopped))
            .or(Some(AgentState::Stopped))
    } else if live {
        wire_state
    } else {
        wire_state.or(Some(AgentState::Waiting))
    };
    let heading = match watcher_agent {
        Some(agent) if live => agent.title.clone(),
        _ => "Pull request watch · every 30 min".to_owned(),
    };
    let toggle_target = watcher_target.clone();
    let toggle_icon = if watcher_paused { "play" } else { "pause" };
    let toggle_label = if watcher_paused {
        "Resume watcher"
    } else {
        "Pause watcher"
    };
    let next_enabled = watcher_paused;

    let cadence = card().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(components::icon("radar", 14.0, theme::BODY))
                    .child(components::title(theme::size::NODE_TITLE + bump, heading))
                    .children(watcher_state.map(components::status_badge)),
            )
            .child(
                components::secondary_button("watcher-toggle-pause", "")
                    .debug_selector(|| "watcher-toggle-pause".to_owned())
                    .gap(px(6.0))
                    .child(components::icon(toggle_icon, 12.0, theme::MUTED))
                    .child(toggle_label)
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        if let Some(target) = toggle_target.clone() {
                            s.set_watcher_enabled(&target, next_enabled, cx);
                        } else {
                            set_error(s, "No watcher target available", cx);
                        }
                    })),
            ),
    );

    let body = if live {
        page_body().child(cadence).child(components::empty_state(
            "radar",
            "No watcher runs yet",
            "This watcher isn't reporting its triggers or past runs.",
        ))
    } else {
        page_body()
            .child(cadence.child(demo_cadence_steps(bump)))
            .children(demo_history(bump))
    };
    page("details-watcher-scroll")
        .child(body)
        .into_any_element()
}

/// Sample cadence for the shadow backend only.
fn demo_cadence_steps(bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(cadence_step("Observe", "Poll PRs #248, #193, #251", bump))
        .child(components::icon("arrow-right", 12.0, theme::TERTIARY))
        .child(cadence_step(
            "Compare",
            "Diff check status & head SHA",
            bump,
        ))
        .child(components::icon("arrow-right", 12.0, theme::TERTIARY))
        .child(cadence_step(
            "Notify",
            "Wake the lead on failure only",
            bump,
        ))
}

/// Sample triggers and runs for the shadow backend only.
fn demo_history(bump: f32) -> [gpui::Div; 2] {
    let trigger_items = [
        "Failing CI check on tracked PRs (#248, #193, #251)",
        "Review verdict change or head SHA drift",
        "Merge conflict introduced on main",
    ];
    let triggers = card()
        .child(section_header("Wakes the lead when", bump))
        .children(trigger_items.into_iter().map(|line| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("circle-dot", 10.0, theme::TERTIARY))
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    line,
                ))
        }));

    let runs = [
        ("10:30", "Quiet", "2s", true),
        ("10:00", "Quiet", "2s", true),
        ("09:30", "Notified", "3s", false),
        ("09:00", "Quiet", "2s", true),
    ];

    let mut last_runs = card().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(components::title(
                theme::size::NODE_TITLE + bump,
                "Last runs",
            ))
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::MUTED,
                "4 of 26",
            )),
    );
    for (index, (time, outcome, dur, quiet)) in runs.into_iter().enumerate() {
        if index > 0 {
            last_runs = last_runs.child(components::hairline_h());
        }
        last_runs = last_runs.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::mono(
                    theme::size::CHROME_SMALL + bump,
                    theme::INK,
                    time,
                ))
                .child(badge(
                    outcome,
                    if quiet {
                        components::Tone::Neutral
                    } else {
                        components::Tone::Warn
                    },
                    bump,
                ))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    dur,
                )),
        );
    }

    [triggers, last_runs]
}

pub(super) fn cadence_step(title: &str, subtitle: &str, bump: f32) -> gpui::Div {
    components::sub_card()
        .flex_1()
        .gap(px(3.0))
        .p(px(12.0))
        .child(
            components::text(theme::size::CHROME + bump, theme::INK, title.to_owned())
                .font_weight(FontWeight::MEDIUM),
        )
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::MUTED,
            subtitle.to_owned(),
        ))
}
