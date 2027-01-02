//! One machine: its state, the threads running there and how it is reached.

use super::running::RunningThreads;
use super::*;
use akort_ui_kit::components::Tone;
use akort_ui_kit::form::{code_row, setting_row, title_block};

fn state_pill(label: &'static str, tone: Tone) -> Div {
    components::state_pill(label, tone.fg(), tone.fill())
        .debug_selector(move || format!("env-state:{label}"))
}

pub(super) fn render_machine_detail(
    session: &DesktopSession,
    env_id: &str,
    now: i64,
    bump: f32,
) -> Div {
    let Some(env) = session.snapshot.environments.get(env_id) else {
        return components::card()
            .debug_selector(|| "env-machine-missing".to_owned())
            .child(components::empty_state(
                "monitor",
                "Machine not found",
                "This workspace does not list it. It may have been removed.",
            ));
    };
    let pill = if is_online(session, env) {
        state_pill("Online", Tone::Positive)
    } else {
        state_pill("Offline", Tone::Neutral)
    };
    let contact = contact_label(session, env, now);
    let selector = format!("env-contact:{contact}");
    let title = page_title(
        machine_name(session, env_id),
        Some(contact.into()),
        Some(pill.into_any_element()),
        bump,
    );
    col()
        .gap(px(24.0))
        .debug_selector(|| "env-machine".to_owned())
        .child(title.debug_selector(move || selector))
        .child(section("RUNNING HERE", render_threads(session, env, bump)))
        .child(section(
            "HOW YOU CONNECT",
            render_connection(session, env, now, bump),
        ))
}

fn render_threads(session: &DesktopSession, env: &v1::Environment, bump: f32) -> Div {
    let threads = RunningThreads::of(session).on(session, env_id_of(env));
    if threads.is_empty() {
        let (title, body) = if is_online(session, env) {
            (
                "Nothing running",
                "Threads with working agents on this machine appear here.",
            )
        } else {
            (
                "Not known while offline",
                "Nothing was running here at the last contact.",
            )
        };
        return rows_card([setting_row(title, Some(body.into()), div(), bump).into_any_element()])
            .debug_selector(|| "env-threads-empty".to_owned());
    }
    let when = if is_online(session, env) {
        ""
    } else {
        " when last seen"
    };
    rows_card(threads.into_iter().map(|(title, agents)| {
        let noun = if agents == 1 { "agent" } else { "agents" };
        row()
            .justify_between()
            .gap(px(16.0))
            .min_h(px(44.0))
            .px(px(16.0))
            .child(components::title(theme::size::NODE_TITLE + bump, title).truncate())
            .child(
                components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    format!("{agents} {noun} working{when}"),
                )
                .flex_none(),
            )
            .into_any_element()
    }))
    .debug_selector(|| "env-threads".to_owned())
}

fn render_route(
    route: &v1::ConnectionRoute,
    idx: usize,
    latency: Option<Option<u32>>,
    dev_mode: bool,
    now: i64,
    bump: f32,
) -> AnyElement {
    let mut detail = route.last_ok.as_ref().map_or_else(
        || "Not reached yet".to_owned(),
        |at| format!("Last reached {}", time_ago(at.seconds, now)),
    );
    if let Some(Some(ms)) = latency {
        detail = format!("{detail}, latency {}", latency_label(ms));
    }
    let pill = if latency.is_some() {
        state_pill("In use", Tone::Positive)
    } else {
        state_pill("Standby", Tone::Neutral)
    };
    let address = (dev_mode && !route.address.is_empty()).then(|| {
        components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            route.address.clone(),
        )
        .debug_selector(move || format!("env-route-address-{idx}"))
    });
    row()
        .debug_selector(move || format!("env-route-{idx}"))
        .gap(px(16.0))
        .min_h(px(52.0))
        .px(px(16.0))
        .py(px(10.0))
        .child(
            col()
                .flex_1()
                .gap(px(3.0))
                .child(title_block(
                    route_kind_label(route.kind),
                    Some(detail.into()),
                    bump,
                ))
                .children(address),
        )
        .child(pill)
        .into_any_element()
}

fn render_connection(session: &DesktopSession, env: &v1::Environment, now: i64, bump: f32) -> Div {
    let env_id = env_id_of(env);
    let in_use = session
        .snapshot
        .preferred_route(env_id)
        .filter(|_| is_online(session, env));
    let mut rows: Vec<AnyElement> = session
        .snapshot
        .environment_routes(env_id)
        .into_iter()
        .enumerate()
        .map(|(idx, route)| {
            let used = in_use.is_some_and(|current| std::ptr::eq(current, route));
            let latency = used.then_some(env.latency_ms);
            render_route(route, idx, latency, session.dev_mode, now, bump)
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
                .debug_selector(|| "env-active-roots".to_owned())
                .px(px(16.0))
                .child(code_row("Active roots", env.active_roots.to_string(), bump))
                .into_any_element(),
        );
    }
    rows_card(rows)
}
