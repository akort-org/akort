//! MCP servers of the connected machine.

use super::*;
use crate::components::Tone;
use crate::views::settings::widgets::switch;

pub(super) fn render_mcp(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    ensure_mcp_servers_fetched(session, false, cx);
    let session_id = cx.entity_id();
    let (servers, loading, fetch_error, toggle_error, pending) = {
        let st = ui_state().lock();
        let entry = st.mcp_servers_cache.get(&session_id);
        (
            entry.map_or_else(Vec::new, |e| build_mcp_server_rows(&e.rows)),
            entry.is_some_and(|e| e.in_flight),
            entry.and_then(|e| e.fetch_error.clone()),
            entry.and_then(|e| e.toggle_error.clone()),
            entry.map(|e| e.pending_toggles.clone()).unwrap_or_default(),
        )
    };
    let env_id = &session.snapshot.environment_id;
    let env_label = session
        .snapshot
        .environments
        .get(env_id)
        .map(|e| e.name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "this machine".to_owned());

    let refresh = components::secondary_button("mcp-refresh", "Refresh").on_click(cx.listener(
        |s, _: &ClickEvent, _, cx| {
            ensure_mcp_servers_fetched(s, true, cx);
            cx.notify();
        },
    ));
    let mut content = col().gap(px(16.0)).child(
        row()
            .justify_between()
            .gap(px(16.0))
            .child(title_block(
                format!("Tools on {env_label}"),
                Some("Servers your agents can call while they work.".into()),
                bump,
            ))
            .child(refresh),
    );
    let failed = fetch_error.is_some();
    if let Some(err) = fetch_error {
        content = content.child(notice(Tone::Danger, err, bump));
    }
    if let Some(err) = toggle_error {
        content = content.child(notice(Tone::Danger, err, bump).child(
            components::ghost_button("mcp-toggle-error-dismiss", "Dismiss").on_click(cx.listener(
                |_, _: &ClickEvent, _, cx| {
                    dismiss_mcp_toggle_error(cx.entity_id());
                    cx.notify();
                },
            )),
        ));
    }
    if servers.is_empty() {
        let (title, body) = if loading {
            ("Loading servers", "Asking the connected machine.")
        } else if failed {
            ("Servers could not be loaded", "Refresh to try again.")
        } else {
            (
                "No MCP servers",
                "Servers configured on this machine appear here.",
            )
        };
        content =
            content.child(components::card().child(components::empty_state("blocks", title, body)));
    } else {
        let rows: Vec<AnyElement> = servers
            .into_iter()
            .map(|server| {
                let updating = pending.contains(&server.server_key);
                render_server(server, updating, bump, cx).into_any_element()
            })
            .collect();
        content = content.child(rows_card(rows));
    }
    page_scroll("mcp-scroll", frame::PAGE_W, content).into_any_element()
}

fn render_server(
    server: McpServerRow,
    updating: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let tools = match server.tool_count {
        1 => "1 tool".to_owned(),
        n => format!("{n} tools"),
    };
    let toggle_id = SharedString::from(format!("mcp-toggle-{}", server.server_key));
    let next_enabled = !server.enabled;
    let key = server.server_key;
    let control = if updating {
        components::disabled_cta(toggle_id, "Updating…", "Applying the change").into_any_element()
    } else {
        switch(toggle_id, server.enabled)
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                toggle_mcp_server_state(s, &key, next_enabled, cx);
            }))
            .into_any_element()
    };
    let error = (server.state_label == "Error")
        .then(|| components::state_pill("Error", Tone::Danger.fg(), Tone::Danger.fill()));
    setting_row(
        server.label,
        Some(format!("{tools}, {}", server.transport_label).into()),
        row().gap(px(10.0)).children(error).child(control),
        bump,
    )
}
