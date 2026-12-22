//! Watcher cadence, triggers and runs.

use super::*;

use crate::views::settings::widgets::notice;

mod records;

pub(super) use records::at_utc;
use records::{Records, records};

/// The watcher agent whose pause or resume was last sent from this tab.
#[derive(Default)]
struct Toggled(Option<String>);

impl Global for Toggled {}

/// The host's refusal of that pause or resume, while it is the session's latest error.
fn toggle_error(
    session: &DesktopSession,
    agent_id: &str,
    cx: &Context<DesktopSession>,
) -> Option<String> {
    let ours = cx
        .try_global::<Toggled>()
        .is_some_and(|toggled| toggled.0.as_deref() == Some(agent_id));
    session
        .last_error
        .clone()
        .filter(|error| ours && TOGGLE_LABELS.iter().any(|label| error.starts_with(label)))
}

/// The labels `set_watcher_enabled` puts before its errors.
const TOGGLE_LABELS: [&str; 2] = ["pause watcher:", "resume watcher:"];

/// The active thread's watcher: the selected one, else the first it has. Never another thread's.
fn resolve_watcher(session: &DesktopSession) -> Option<(AgentTarget, &v1::Agent)> {
    let snapshot = &session.snapshot;
    let of_thread = |id: &str, agent: &v1::Agent| {
        agent.role_key == "watcher"
            && snapshot.agent_mission(id).as_ref() == Some(&session.active_mission_id)
    };
    let selected = session
        .selected_agent_id
        .as_deref()
        .and_then(|id| snapshot.agents.get_key_value(id))
        .filter(|(id, agent)| of_thread(id, agent));
    let (id, agent) = selected.or_else(|| {
        snapshot
            .agents
            .iter()
            .find(|(id, agent)| of_thread(id, agent))
    })?;
    let target = AgentTarget {
        mission_id: session.active_mission_id.clone(),
        agent_id: id.clone(),
        thread_id: agent.thread_id.clone(),
    };
    Some((target, agent))
}

pub(super) fn render_watcher(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let live = !session.is_shadow();
    let Some((watcher_target, watcher_agent)) = resolve_watcher(session) else {
        let none = components::empty_state(
            "radar",
            "No watcher yet",
            "This thread has no watcher agent reporting.",
        )
        .into_any_element();
        if !live {
            return none;
        }
        let parts = match records(session, None, bump, cx) {
            Records::Instead(instead) => return instead,
            Records::Loaded { parts, any: true } => parts,
            Records::Loaded { mut parts, .. } => {
                parts.push(none);
                parts
            }
        };
        return page("details-watcher-scroll")
            .child(page_body().children(parts))
            .into_any_element();
    };
    let shown_agent = watcher_target.agent_id.clone();
    let watcher_paused = session.is_watcher_agent_paused(&watcher_target.agent_id)
        || is_watcher_paused(watcher_agent);
    let wire_state = AgentState::from_wire(watcher_agent.state);
    let watcher_state = if watcher_paused {
        wire_state
            .filter(|state| matches!(state, AgentState::Queued | AgentState::Stopped))
            .or(Some(AgentState::Stopped))
    } else if live {
        wire_state
    } else {
        wire_state.or(Some(AgentState::Waiting))
    };
    let heading = if live {
        watcher_agent.title.clone()
    } else {
        "Pull request watch · every 30 min".to_owned()
    };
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
                        cx.default_global::<Toggled>().0 = Some(watcher_target.agent_id.clone());
                        s.set_watcher_enabled(&watcher_target, next_enabled, cx);
                    })),
            ),
    );

    let body = if live {
        let refused = toggle_error(session, &shown_agent, cx)
            .map(|error| notice(components::Tone::Danger, error, bump));
        let parts = match records(session, Some(&shown_agent), bump, cx) {
            Records::Instead(instead) => vec![instead],
            Records::Loaded { parts, .. } => parts,
        };
        page_body().children(refused).child(cadence).children(parts)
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
