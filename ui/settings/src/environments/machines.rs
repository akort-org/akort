//! Every machine of the workspace, online ones first; one opens its own page.

use super::running::RunningThreads;
use super::*;
use crate::settings::parts::link_row;

/// With a single machine there is nothing to search.
const SEARCH_FROM: usize = 2;
const CONNECT_NOTE: &str = "Connecting another machine is not available yet.";

pub(super) fn summary(session: &DesktopSession) -> Option<String> {
    let machines = &session.snapshot.environments;
    let online = machines
        .values()
        .filter(|env| is_online(session, env))
        .count();
    match machines.len() {
        0 => None,
        1 if online == 1 => Some("1 machine, online.".to_owned()),
        1 => Some("1 machine, offline.".to_owned()),
        n => Some(format!("{n} machines, {online} online.")),
    }
}

/// An offline machine's threads are only what it last reported.
fn running_label(online: bool, threads: usize) -> Option<String> {
    let noun = if threads == 1 { "thread" } else { "threads" };
    match (online, threads) {
        (true, 0) => Some("Nothing running".to_owned()),
        (true, n) => Some(format!("{n} {noun} running")),
        (false, 0) => None,
        (false, n) => Some(format!("{n} {noun} when last seen")),
    }
}

fn machine_row(
    session: &DesktopSession,
    env: &v1::Environment,
    running: &RunningThreads,
    now: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let env_id = env_id_of(env).to_owned();
    let threads = running_label(is_online(session, env), running.count(&env_id)).map(|label| {
        let selector = format!("env-running-{env_id}:{label}");
        components::metadata(theme::size::CHROME_SMALL + bump, label)
            .debug_selector(move || selector)
            .into_any_element()
    });
    link_row(
        format!("env-row-{env_id}"),
        machine_name(session, &env_id),
        Some(contact_label(session, env, now).into()),
        threads,
        bump,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.open_settings(SettingsPage::Machine(env_id.clone()), cx);
    }))
    .into_any_element()
}

fn search_field(cx: &mut Context<DesktopSession>) -> Div {
    let input = search_input(cx);
    components::input_shell()
        .debug_selector(|| "env-search".to_owned())
        .flex_none()
        .child(components::icon("search", 13.0, theme::TERTIARY))
        .child(div().flex_1().min_w_0().child(input))
}

fn nothing_listed(any: bool) -> Div {
    let (id, title, body) = if any {
        (
            "env-no-match",
            "No machines match",
            "Try part of a machine's name, or how it connects.",
        )
    } else {
        (
            "env-no-machines",
            "No machines yet",
            "This workspace has not listed a machine.",
        )
    };
    components::card()
        .debug_selector(move || id.to_owned())
        .child(components::empty_state("monitor", title, body))
}

pub(super) fn render_machine_list(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let total = session.snapshot.environments.len();
    let query = ui_state(cx).search_query.clone();
    let now = now_unix_secs(session, cx);
    let running = RunningThreads::of(session);
    let found = matching_machines(session, &query);
    let search = (total >= SEARCH_FROM || !query.is_empty()).then(|| search_field(cx));
    let empty = found.is_empty().then(|| nothing_listed(total > 0));
    let (online, offline): (Vec<_>, Vec<_>) =
        found.into_iter().partition(|env| is_online(session, env));
    let groups = [
        ("env-group-online", "ONLINE", online),
        ("env-group-offline", "OFFLINE", offline),
    ]
    .into_iter()
    .filter(|(_, _, machines)| !machines.is_empty())
    .map(|(id, label, machines)| {
        let rows: Vec<AnyElement> = machines
            .into_iter()
            .map(|env| machine_row(session, env, &running, now, bump, cx))
            .collect();
        section(label, rows_card(rows)).debug_selector(move || id.to_owned())
    })
    .collect::<Vec<_>>();
    col()
        .gap(px(20.0))
        .children(search)
        .children(empty)
        .children(groups)
        .child(
            components::metadata(theme::size::CHROME_SMALL + bump, CONNECT_NOTE)
                .debug_selector(|| "env-connect-note".to_owned()),
        )
}
