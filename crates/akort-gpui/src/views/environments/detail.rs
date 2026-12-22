//! One machine: connection, running threads and moving a thread there.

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
    let selected = ui_state().lock().selected_env.clone();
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
        .child(render_handoff(session, env, bump, cx))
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
            (count > 0).then(|| (thread_display_title(m), count))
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

fn render_handoff(
    session: &DesktopSession,
    env: &v1::Environment,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let env_id = env_id_of(env).to_owned();
    let online = env.stale_since.is_none();
    let is_current = env_id == session.snapshot.environment_id;
    let thread = active_thread_title(session);
    let confirming = ui_state().lock().handoff_confirm_env.as_deref() == Some(env_id.as_str());

    let detail = match (&thread, is_current, online) {
        (None, _, _) => "Open a thread first to move it.".to_owned(),
        (Some(title), true, _) => {
            format!("{title} already runs here. Pick another machine to move it.")
        }
        (Some(_), false, false) => "This machine is offline. Try again once it is back.".to_owned(),
        (Some(title), false, true) => {
            format!("{title} pauses, then continues on {}.", env.name)
        }
    };
    let asking = confirming && online && !is_current;
    let button = if asking {
        div().into_any_element()
    } else if !online {
        components::disabled_cta(
            "env-handoff-offline",
            "Move thread here",
            "This machine is offline",
        )
        .into_any_element()
    } else if is_current {
        components::disabled_cta(
            "env-handoff-current",
            "Move thread here",
            "The open thread already runs on this machine",
        )
        .into_any_element()
    } else {
        let target = env_id.clone();
        components::secondary_button("env-handoff-arm", "Move thread here")
            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                ui_state().lock().handoff_confirm_env = Some(target.clone());
                cx.notify();
            }))
            .into_any_element()
    };
    let mut card = components::card().child(setting_row(
        "Move the open thread",
        Some(detail.into()),
        button,
        bump,
    ));
    if asking {
        card = card
            .child(components::hairline_h())
            .child(render_handoff_confirm(session, env, &env_id, bump, cx));
    }
    card
}

fn render_handoff_confirm(
    session: &DesktopSession,
    env: &v1::Environment,
    env_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let paused = session.is_paused();
    let copy = if paused {
        "The thread is already paused. It continues on the other machine."
    } else {
        "Running agents pause first, then continue on the other machine."
    };
    let target = env_id.to_owned();
    row()
        .gap(px(16.0))
        .px(px(16.0))
        .py(px(12.0))
        .rounded_b(px(theme::radius::CARD - 1.0))
        .bg(theme::TINT)
        .child(title_block(
            format!("Move to {}?", env.name),
            Some(copy.into()),
            bump,
        ))
        .child(
            row()
                .flex_none()
                .gap(px(8.0))
                .child(
                    components::secondary_button("env-handoff-cancel", "Cancel").on_click(
                        cx.listener(|_s, _: &ClickEvent, _, cx| {
                            ui_state().lock().handoff_confirm_env = None;
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    components::secondary_button(
                        "env-handoff-confirm",
                        if paused { "Move" } else { "Pause and move" },
                    )
                    .border_color(theme::BORDER_PRIMARY)
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        ui_state().lock().handoff_confirm_env = None;
                        if !s.is_paused() {
                            s.pause_or_resume_tree(cx);
                        }
                        s.handoff_thread_to_environment(&target, cx);
                    })),
                ),
        )
}
