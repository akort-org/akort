//! Machine list, and the picker that replaces it in portrait.

use super::*;
use crate::views::settings::widgets::{list_column, list_label, list_row};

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

/// Selects a machine and leaves Connect, Paired devices or Handoffs.
pub(super) fn open_machine(
    session: &mut DesktopSession,
    env_id: &str,
    confirm_handoff: bool,
    cx: &mut Context<DesktopSession>,
) {
    let mut st = ui_state().lock();
    st.selected_env = env_id.to_owned();
    st.sub_tab = MachinesSubTab::Machines;
    st.portrait_picker_open = false;
    st.handoff_confirm_env = confirm_handoff.then(|| env_id.to_owned());
    drop(st);
    session.open_management(Some(ManagementView::Environments(EnvTab::Machines)), cx);
}

fn machine_row(
    session: &DesktopSession,
    env: &v1::Environment,
    id_prefix: &str,
    active: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let env_id = env_id_of(env).to_owned();
    list_row(SharedString::from(format!("{id_prefix}-{env_id}")), active)
        .gap(px(10.0))
        .child(status_dot(env.stale_since.is_none()))
        .child(
            col()
                .flex_1()
                .gap(px(2.0))
                .child(
                    components::text(
                        theme::size::NODE_TITLE + bump,
                        if active { theme::INK } else { theme::BODY },
                        env.name.clone(),
                    )
                    .truncate(),
                )
                .child(
                    components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        env_summary(session, env),
                    )
                    .truncate(),
                ),
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            open_machine(s, &env_id, false, cx);
        }))
        .into_any_element()
}

pub(super) fn render_machine_list(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (selected, query) = {
        let st = ui_state().lock();
        (st.selected_env.clone(), st.search_query.clone())
    };
    let envs = live_environments(session, &query);
    let active_id = resolve_selected_environment(session, &selected, &envs).map_or("", env_id_of);
    let (online, offline): (Vec<&v1::Environment>, Vec<&v1::Environment>) = envs
        .iter()
        .copied()
        .partition(|env| env.stale_since.is_none());

    let mut list = list_column("env-machine-list");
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
                .mt(px(12.0))
                .child(components::icon("search", 13.0, theme::TERTIARY))
                .child(div().flex_1().min_w_0().child(input)),
        );
    }
    for (label, group) in [("Online", online), ("Offline", offline)] {
        if group.is_empty() {
            continue;
        }
        list = list.child(list_label(label, group.len()));
        for env in group {
            let active = active_id == env_id_of(env);
            list = list.child(machine_row(session, env, "env-row", active, bump, cx));
        }
    }
    if envs.is_empty() {
        let copy = if session.snapshot.environments.is_empty() {
            "No machines yet"
        } else {
            "No machines match"
        };
        list = list.child(
            components::metadata(theme::size::CHROME_SMALL + bump, copy)
                .px(px(12.0))
                .py(px(12.0)),
        );
    }
    list.into_any_element()
}

pub(super) fn render_portrait_picker(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (selected, open) = {
        let st = ui_state().lock();
        (st.selected_env.clone(), st.portrait_picker_open)
    };
    let envs = live_environments(session, "");
    let current = resolve_selected_environment(session, &selected, &envs);
    let name = current.map_or_else(|| "No machines yet".to_owned(), |e| e.name.clone());
    let summary = current.map(|e| env_summary(session, e));
    let current_id = current.map_or("", env_id_of);

    let trigger = components::input_shell()
        .id("env-portrait-machine-picker")
        .cursor_pointer()
        .child(status_dot(current.is_some_and(|e| e.stale_since.is_none())))
        .child(components::title(theme::size::NODE_TITLE + bump, name))
        .children(summary.map(|text| components::metadata(theme::size::CHROME_SMALL + bump, text)))
        .child(div().flex_1())
        .child(components::icon("chevron-down", 13.0, theme::MUTED))
        .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
            let mut st = ui_state().lock();
            st.portrait_picker_open = !st.portrait_picker_open;
            cx.notify();
        }));
    let mut picker = components::page_column(detail::COLUMN_W)
        .gap(px(6.0))
        .child(trigger);
    if open {
        let mut menu = components::l5_surface().flex().flex_col().p(px(4.0));
        for env in envs {
            let active = env_id_of(env) == current_id;
            menu = menu.child(machine_row(
                session,
                env,
                "env-portrait-opt",
                active,
                bump,
                cx,
            ));
        }
        picker = picker.child(menu);
    }
    div().flex_none().px(px(20.0)).pt(px(16.0)).child(picker)
}
