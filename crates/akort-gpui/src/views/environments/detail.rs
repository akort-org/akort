//! One machine: connection, running threads and why a thread cannot move there yet.

use super::*;
use crate::components::Tone;
use crate::views::settings::widgets::{card_header, code_row, divided, setting_row, title_block};

pub(super) const COLUMN_W: f32 = 860.0;

fn state_pill(label: &'static str, tone: Tone) -> Div {
    components::state_pill(label, tone.fg(), tone.fill())
}

pub(super) fn render_machine_detail(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let selected = ui_state(cx).selected_env.clone();
    let envs = live_environments(session, "");
    let Some(env) = resolve_selected_environment(session, &selected, &envs) else {
        return components::empty_state(
            "monitor",
            "No machines yet",
            "Connect a machine to run threads there and pick them up anywhere.",
        )
        .into_any_element();
    };
    let content = col()
        .gap(px(16.0))
        .child(render_heading(session, env, bump))
        .child(render_threads(session, env, bump))
        .child(render_handoff(session, bump))
        .child(render_connection(session, env, bump));
    page_scroll("env-detail-scroll", COLUMN_W, content).into_any_element()
}

fn render_heading(session: &DesktopSession, env: &v1::Environment, bump: f32) -> Div {
    let online = env.stale_since.is_none();
    let seen = match (&env.stale_since, &env.last_contact) {
        (Some(ts), _) => format!("Offline since {}", format_proto_ts(ts.seconds, ts.nanos)),
        (None, Some(ts)) => format!("Last contact {}", format_proto_ts(ts.seconds, ts.nanos)),
        (None, None) => "No contact recorded yet".to_owned(),
    };
    let mut actions = row().flex_none().gap(px(8.0));
    if !online {
        actions = actions.child(components::disabled_cta(
            "env-retry-offline-disabled",
            "Retry",
            LINK_UNAVAILABLE,
        ));
    }
    if !is_local_environment(session, env_id_of(env)) {
        actions = actions.child(components::disabled_cta(
            "env-revoke-machine-disabled",
            "Remove machine",
            LINK_UNAVAILABLE,
        ));
    }
    let title = col()
        .gap(px(4.0))
        .child(
            row()
                .gap(px(10.0))
                .child(components::heading(
                    theme::size::HEADING + bump,
                    env.name.clone(),
                ))
                .child(if online {
                    state_pill("Online", Tone::Positive)
                } else {
                    state_pill("Offline", Tone::Neutral)
                }),
        )
        .child(components::metadata(theme::size::CHROME_SMALL + bump, seen));
    row()
        .justify_between()
        .gap(px(16.0))
        .child(title.flex_1())
        .child(actions)
}

fn render_threads(session: &DesktopSession, env: &v1::Environment, bump: f32) -> Div {
    let env_id = env_id_of(env);
    let running: Vec<(String, u64)> = session
        .snapshot
        .missions
        .values()
        .filter(|m| thread_environment_id(session, m) == env_id)
        .filter_map(|m| {
            let count = m.counts.map_or(0, |c| c.running);
            (count > 0).then(|| (thread_display_title(session, m), count))
        })
        .collect();
    if running.is_empty() {
        return components::card().child(components::empty_state(
            "message-square",
            "Nothing running here",
            "Threads with working agents on this machine appear here.",
        ));
    }
    let count = running.len();
    let rows: Vec<AnyElement> = running
        .into_iter()
        .map(|(title, agents)| {
            let label = if agents == 1 {
                "1 agent working".to_owned()
            } else {
                format!("{agents} agents working")
            };
            row()
                .justify_between()
                .gap(px(16.0))
                .min_h(px(44.0))
                .px(px(16.0))
                .child(components::title(theme::size::NODE_TITLE + bump, title).truncate())
                .child(components::metadata(theme::size::CHROME_SMALL + bump, label).flex_none())
                .into_any_element()
        })
        .collect();
    components::card()
        .child(card_header(
            "Running here",
            Some(count.to_string().into()),
            bump,
        ))
        .child(divided(rows))
}

fn render_connection(session: &DesktopSession, env: &v1::Environment, bump: f32) -> Div {
    let env_id = env_id_of(env);
    let online = env.stale_since.is_none();
    let latency = env_latency_label(env);
    let mut rows: Vec<AnyElement> = session
        .snapshot
        .environment_routes(env_id)
        .into_iter()
        .enumerate()
        .map(|(idx, route)| {
            let checked = route.last_ok.as_ref().map_or_else(
                || "Never reached".to_owned(),
                |ts| format!("Last reached {}", format_proto_ts(ts.seconds, ts.nanos)),
            );
            let in_use = route.preferred && online;
            let detail = if in_use {
                format!("{checked}, {latency}")
            } else {
                checked
            };
            let pill = if in_use {
                state_pill("In use", Tone::Positive)
            } else {
                state_pill("Standby", Tone::Neutral)
            };
            let mut item = row()
                .id(SharedString::from(format!("env-route-{env_id}-{idx}")))
                .gap(px(16.0))
                .min_h(px(52.0))
                .px(px(16.0))
                .py(px(10.0))
                .child(title_block(
                    route_kind_label(route.kind),
                    Some(detail.into()),
                    bump,
                ));
            if !route.address.is_empty() {
                item = item.tooltip(components::text_tooltip(route.address.clone()));
            }
            if session.dev_mode {
                item = item.child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    route.address.clone(),
                ));
            }
            item.child(pill).into_any_element()
        })
        .collect();
    if rows.is_empty() {
        rows.push(
            setting_row(
                "No connection reported",
                Some("This machine has not said how it can be reached.".into()),
                div(),
                bump,
            )
            .into_any_element(),
        );
    }
    if session.dev_mode {
        rows.push(
            col()
                .px(px(16.0))
                .child(code_row("Active roots", env.active_roots.to_string(), bump))
                .into_any_element(),
        );
    }
    let note = format!("{} to {}", local_machine_name(session), env.name);
    let note = (!is_local_environment(session, env_id)).then(|| note.into());
    components::card()
        .child(card_header("How you connect", note, bump))
        .child(divided(rows))
}

fn local_machine_name(session: &DesktopSession) -> String {
    session
        .snapshot
        .environments
        .values()
        .find(|e| is_local_environment(session, env_id_of(e)))
        .map_or_else(|| "This machine".to_owned(), |e| e.name.clone())
}

/// The daemon cannot finish a handoff, so nothing here may pause the thread or dispatch one.
fn render_handoff(session: &DesktopSession, bump: f32) -> Div {
    let detail = active_thread_title(session).map_or_else(
        || format!("{HANDOFF_UNAVAILABLE}."),
        |title| format!("{HANDOFF_UNAVAILABLE}. {title} keeps running where it is."),
    );
    components::card().child(setting_row(
        "Move the open thread",
        Some(detail.into()),
        components::disabled_cta(
            "env-handoff-unavailable",
            "Move thread here",
            HANDOFF_UNAVAILABLE,
        )
        .debug_selector(|| "env-handoff-unavailable".to_owned()),
        bump,
    ))
}

pub(super) fn render_handoffs(session: &DesktopSession) -> AnyElement {
    let body = active_thread_title(session).map_or_else(
        || "Threads stay on the machine where they started.".to_owned(),
        |title| format!("{title} keeps running on the machine where it started."),
    );
    components::empty_state("arrow-left-right", HANDOFF_UNAVAILABLE, body)
        .debug_selector(|| "env-handoffs-unavailable".to_owned())
        .into_any_element()
}
