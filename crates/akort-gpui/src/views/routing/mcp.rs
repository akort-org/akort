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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerRow {
    pub server_key: String,
    pub label: String,
    pub transport_label: String,
    pub tool_count: u64,
    pub state_label: &'static str,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default)]
pub(super) struct CachedMcpServers {
    loaded_env_id: Option<String>,
    in_flight: bool,
    fetch_seq: u64,
    fetch_count: u64,
    rows: Vec<v1::McpServer>,
    fetch_error: Option<String>,
    toggle_error: Option<String>,
    pending_toggles: HashSet<String>,
}

pub fn build_mcp_server_rows(servers: &[v1::McpServer]) -> Vec<McpServerRow> {
    let mut rows: Vec<McpServerRow> = servers
        .iter()
        .map(|s| {
            let label = if s.label.trim().is_empty() {
                s.server_key.clone()
            } else {
                s.label.clone()
            };
            let transport_label = if s.transport_key.trim().is_empty() {
                "unknown".to_owned()
            } else {
                s.transport_key.clone()
            };
            let state = s
                .state
                .and_then(|raw| v1::McpServerState::try_from(raw).ok());
            let (state_label, enabled) = match state {
                Some(v1::McpServerState::Enabled) => ("Enabled", true),
                Some(v1::McpServerState::Disabled) => ("Disabled", false),
                Some(v1::McpServerState::Error) => ("Error", false),
                None => ("Unknown", false),
            };
            McpServerRow {
                server_key: s.server_key.clone(),
                label,
                transport_label,
                tool_count: s.tool_count,
                state_label,
                enabled,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
            .then_with(|| a.server_key.cmp(&b.server_key))
    });
    rows
}

pub fn invalidate_mcp_cache(session_id: EntityId) {
    ui_state().lock().mcp_servers_cache.remove(&session_id);
}

pub fn reset_mcp_cache_for_test(session_id: EntityId) {
    invalidate_mcp_cache(session_id);
}

pub fn cached_mcp_servers_for_session(session_id: EntityId) -> Option<Vec<McpServerRow>> {
    ui_state()
        .lock()
        .mcp_servers_cache
        .get(&session_id)
        .filter(|entry| entry.loaded_env_id.is_some() && !entry.in_flight)
        .map(|entry| build_mcp_server_rows(&entry.rows))
}

pub fn mcp_fetch_count_for_session(session_id: EntityId) -> u64 {
    ui_state()
        .lock()
        .mcp_servers_cache
        .get(&session_id)
        .map_or(0, |entry| entry.fetch_count)
}

pub fn mcp_toggle_error_for_session(session_id: EntityId) -> Option<String> {
    ui_state()
        .lock()
        .mcp_servers_cache
        .get(&session_id)
        .and_then(|entry| entry.toggle_error.clone())
}

pub fn mcp_pending_toggles_for_session(session_id: EntityId) -> HashSet<String> {
    ui_state()
        .lock()
        .mcp_servers_cache
        .get(&session_id)
        .map(|entry| entry.pending_toggles.clone())
        .unwrap_or_default()
}

pub fn dismiss_mcp_toggle_error(session_id: EntityId) {
    if let Some(entry) = ui_state().lock().mcp_servers_cache.get_mut(&session_id) {
        entry.toggle_error = None;
    }
}

fn ensure_mcp_servers_fetched(
    session: &DesktopSession,
    force: bool,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let env_id = session.snapshot.environment_id.clone();
    let seq = {
        let mut st = ui_state().lock();
        let entry = st.mcp_servers_cache.entry(session_id).or_default();
        let env_changed = entry.loaded_env_id.as_deref() != Some(env_id.as_str());
        if !force && !env_changed {
            return;
        }
        if entry.in_flight && !env_changed && !force {
            return;
        }
        if env_changed {
            entry.rows.clear();
            entry.toggle_error = None;
            entry.pending_toggles.clear();
        }
        entry.in_flight = true;
        entry.loaded_env_id = Some(env_id);
        entry.fetch_seq = entry.fetch_seq.wrapping_add(1);
        entry.fetch_count = entry.fetch_count.saturating_add(1);
        entry.fetch_error = None;
        entry.fetch_seq
    };
    let client = session.store.client();
    let handle = session.rt.spawn(async move {
        let mut rows = Vec::new();
        let mut page_token = String::new();
        for _ in 0..20 {
            let resp = client
                .list_mcp_servers(v1::ListMcpServersRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 100,
                            page_token: page_token.clone(),
                        }),
                        ..Default::default()
                    }),
                })
                .await?;
            rows.extend(resp.rows);
            match resp.page {
                Some(page) if page.has_more && !page.next_page_token.is_empty() => {
                    page_token = page.next_page_token;
                }
                _ => break,
            }
        }
        Ok::<Vec<v1::McpServer>, akort_client::ClientError>(rows)
    });
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        let updated = {
            let mut st = ui_state().lock();
            let entry = st.mcp_servers_cache.entry(session_id).or_default();
            if entry.fetch_seq != seq {
                false
            } else {
                entry.in_flight = false;
                match outcome {
                    Ok(Ok(rows)) => {
                        entry.rows = rows;
                        entry.fetch_error = None;
                    }
                    Ok(Err(err)) => {
                        entry.fetch_error = Some(format!("list mcp servers: {err}"));
                    }
                    Err(join) => {
                        entry.fetch_error = Some(format!("list mcp servers: {join}"));
                    }
                }
                true
            }
        };
        if updated {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

pub fn toggle_mcp_server_state(
    session: &mut DesktopSession,
    server_key: &str,
    enable: bool,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let server_key_owned = server_key.to_owned();
    {
        let mut st = ui_state().lock();
        let entry = st.mcp_servers_cache.entry(session_id).or_default();
        if !entry.pending_toggles.insert(server_key_owned.clone()) {
            return;
        }
        entry.toggle_error = None;
    }
    cx.notify();
    let action = if enable {
        v1::McpServerAction::Enable
    } else {
        v1::McpServerAction::Disable
    };
    let req = v1::SetMcpServerRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                entity_id: Some(server_key_owned.clone()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        action: Some(action as i32),
        config_ref: None,
        config: None,
    };
    let rpc = session.store.submit(Command::SetMcpServer(req));
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            let mut should_refresh = false;
            {
                let mut st = ui_state().lock();
                let entry = st.mcp_servers_cache.entry(session_id).or_default();
                entry.pending_toggles.remove(&server_key_owned);
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt("set mcp server", &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            should_refresh = true;
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            entry.toggle_error = Some(message);
                        }
                    },
                    Ok(Err(err)) => {
                        entry.toggle_error = Some(format!("set mcp server: {err}"));
                    }
                    Err(join) => {
                        entry.toggle_error = Some(format!("set mcp server: {join}"));
                    }
                }
            }
            if should_refresh {
                ensure_mcp_servers_fetched(session, true, cx);
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}
