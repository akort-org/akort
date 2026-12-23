//! Every machine of the workspace; one opens its own page.

use super::*;
use crate::views::settings::parts::link_row;
use crate::views::settings::widgets::rows_card;

const SEARCH_FROM: usize = 8;

fn status_dot(online: bool) -> Div {
    div()
        .flex_none()
        .size(px(7.0))
        .rounded_full()
        .bg(if online {
            theme::RUNNING_DOT
        } else {
            theme::DISABLED
        })
}

fn machine_row(
    session: &DesktopSession,
    env: &v1::Environment,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let env_id = env_id_of(env).to_owned();
    link_row(
        format!("env-row-{env_id}"),
        env.name.clone(),
        Some(env_summary(session, env).into()),
        Some(status_dot(env.stale_since.is_none()).into_any_element()),
        bump,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.open_settings(SettingsPage::Machine(env_id.clone()), cx);
    }))
    .into_any_element()
}

pub(super) fn render_machine_list(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let query = ui_state(cx).search_query.clone();
    let envs = live_environments(session, &query);
    let mut list = col().gap(px(12.0));
    if session.snapshot.environments.len() >= SEARCH_FROM || !query.is_empty() {
        let input = bound_input(
            SEARCH_INPUT_KEY,
            "Search machines",
            false,
            cx,
            |st, next| {
                st.search_query = next;
            },
        );
        list = list.child(
            components::input_shell()
                .flex_none()
                .child(components::icon("search", 13.0, theme::TERTIARY))
                .child(div().flex_1().min_w_0().child(input)),
        );
    }
    if envs.is_empty() {
        let copy = if session.snapshot.environments.is_empty() {
            "No machines yet"
        } else {
            "No machines match"
        };
        return list.child(components::metadata(theme::size::CHROME_SMALL + bump, copy));
    }
    let rows: Vec<AnyElement> = envs
        .into_iter()
        .map(|env| machine_row(session, env, bump, cx))
        .collect();
    list.child(rows_card(rows))
}
