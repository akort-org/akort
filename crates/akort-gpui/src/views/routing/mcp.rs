//! MCP servers of the connected machine.

use std::cell::RefCell;

use super::*;
use crate::components::Tone;
use crate::views::settings::widgets::switch;

/// What the host last answered for this window, ready to draw.
struct McpView {
    servers: Vec<McpServerRow>,
    loading: bool,
    fetch_error: Option<String>,
    toggle_error: Option<String>,
    pending: HashSet<String>,
}

fn mcp_view(session_id: EntityId) -> McpView {
    edit_cache(session_id, |entry| McpView {
        servers: build_mcp_server_rows(&entry.rows),
        loading: entry.in_flight,
        fetch_error: entry.fetch_error.clone(),
        toggle_error: entry.toggle_error.clone(),
        pending: entry.pending_toggles.clone(),
    })
}

pub(in crate::views) fn render_mcp(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    ensure_mcp_servers_fetched(session, false, cx);
    let view = mcp_view(cx.entity_id());
    let refresh = if view.loading {
        components::disabled_cta("mcp-refresh", "Loading…", "Asking the host for its servers")
    } else {
        components::ghost_button("mcp-refresh", "Refresh").on_click(cx.listener(
            |s, _: &ClickEvent, _, cx| {
                ensure_mcp_servers_fetched(s, true, cx);
                cx.notify();
            },
        ))
    };
    let head = row()
        .justify_between()
        .gap(px(16.0))
        .child(components::section_label("MCP SERVERS"))
        .child(
            refresh
                .h(px(20.0))
                .debug_selector(|| "mcp-refresh".to_owned()),
        );
    let toggle_error = view.toggle_error.map(|error| {
        let dismiss = components::ghost_button("mcp-toggle-error-dismiss", "Dismiss")
            .debug_selector(|| "mcp-toggle-error-dismiss".to_owned())
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                dismiss_mcp_toggle_error(cx.entity_id());
                cx.notify();
            }));
        notice(Tone::Danger, error, bump).child(dismiss)
    });
    let content = col().gap(px(10.0)).child(head).children(toggle_error);
    if view.servers.is_empty() {
        return content.child(render_no_servers(view.loading, view.fetch_error));
    }
    let rows: Vec<AnyElement> = view
        .servers
        .into_iter()
        .map(|server| {
            let updating = view.pending.contains(&server.server_key);
            render_server(server, updating, bump, cx).into_any_element()
        })
        .collect();
    content
        .children(
            view.fetch_error
                .map(|error| notice(Tone::Danger, error, bump)),
        )
        .child(rows_card(rows))
}

fn render_no_servers(loading: bool, error: Option<String>) -> Div {
    let (selector, title, body) = match (loading, error) {
        (true, _) => (
            "mcp-loading",
            "Loading servers",
            "Asking the host.".to_owned(),
        ),
        (false, Some(error)) => ("mcp-load-failed", "No answer from the host", error),
        (false, None) => (
            "mcp-empty",
            "No MCP servers",
            "Your agents have no extra tools yet. Servers set up on the host appear here."
                .to_owned(),
        ),
    };
    components::card()
        .debug_selector(move || selector.to_owned())
        .child(components::empty_state("blocks", title, body))
}

/// Transport names as people know them; an unfamiliar one is shown as the host sent it.
fn transport_name(key: &str) -> String {
    match key {
        "stdio" => "runs on the host".to_owned(),
        "http" | "streamable_http" => "over HTTP".to_owned(),
        "" => "connection unknown".to_owned(),
        other => other.to_owned(),
    }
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
    let failed = server.state_label == "Error";
    let detail = format!(
        "{tools}, {}{}",
        server.transport_label,
        if failed {
            ". It stopped with an error. Turn it on to try again."
        } else {
            ""
        }
    );
    let toggle_id = SharedString::from(format!("mcp-toggle-{}", server.server_key));
    let selector = toggle_id.to_string();
    let error_selector = format!("mcp-error-{}", server.server_key);
    let next_enabled = !server.enabled;
    let key = server.server_key;
    let control = if updating {
        components::disabled_cta(toggle_id, "Updating…", "Applying the change")
    } else {
        switch(toggle_id, server.enabled).on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            toggle_mcp_server_state(s, &key, next_enabled, cx);
        }))
    };
    let error = failed.then(|| {
        components::state_pill("Error", Tone::Danger.fg(), Tone::Danger.fill())
            .debug_selector(move || error_selector)
    });
    setting_row(
        server.label,
        Some(detail.into()),
        row()
            .gap(px(10.0))
            .children(error)
            .child(control.debug_selector(move || selector)),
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
struct CachedMcpServers {
    loaded_env_id: Option<String>,
    in_flight: bool,
    fetch_seq: u64,
    fetch_count: u64,
    rows: Vec<v1::McpServer>,
    fetch_error: Option<String>,
    toggle_error: Option<String>,
    pending_toggles: HashSet<String>,
}

thread_local! {
    /// The server lists by window; only the UI thread reads and writes them.
    static CACHE: RefCell<HashMap<EntityId, CachedMcpServers>> = RefCell::default();
}

fn read_cache<T>(session_id: EntityId, read: impl FnOnce(&CachedMcpServers) -> T) -> Option<T> {
    CACHE.with_borrow(|cache| cache.get(&session_id).map(read))
}

fn edit_cache<T>(session_id: EntityId, edit: impl FnOnce(&mut CachedMcpServers) -> T) -> T {
    CACHE.with_borrow_mut(|cache| edit(cache.entry(session_id).or_default()))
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
            let transport_label = transport_name(s.transport_key.trim());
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
    CACHE.with_borrow_mut(|cache| cache.remove(&session_id));
}

pub fn reset_mcp_cache_for_test(session_id: EntityId) {
    invalidate_mcp_cache(session_id);
}

pub fn cached_mcp_servers_for_session(session_id: EntityId) -> Option<Vec<McpServerRow>> {
    read_cache(session_id, |entry| {
        (entry.loaded_env_id.is_some() && !entry.in_flight)
            .then(|| build_mcp_server_rows(&entry.rows))
    })
    .flatten()
}

pub fn mcp_fetch_count_for_session(session_id: EntityId) -> u64 {
    read_cache(session_id, |entry| entry.fetch_count).unwrap_or(0)
}

pub fn mcp_toggle_error_for_session(session_id: EntityId) -> Option<String> {
    read_cache(session_id, |entry| entry.toggle_error.clone()).flatten()
}

pub fn mcp_pending_toggles_for_session(session_id: EntityId) -> HashSet<String> {
    read_cache(session_id, |entry| entry.pending_toggles.clone()).unwrap_or_default()
}

pub fn dismiss_mcp_toggle_error(session_id: EntityId) {
    edit_cache(session_id, |entry| entry.toggle_error = None);
}

pub(in crate::views) fn ensure_mcp_servers_fetched(
    session: &DesktopSession,
    force: bool,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let env_id = session.snapshot.environment_id.clone();
    let seq = edit_cache(session_id, |entry| {
        let env_changed = entry.loaded_env_id.as_deref() != Some(env_id.as_str());
        if !force && !env_changed {
            return None;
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
        Some(entry.fetch_seq)
    });
    let Some(seq) = seq else {
        return;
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
        let updated = edit_cache(session_id, |entry| {
            if entry.fetch_seq != seq {
                return false;
            }
            entry.in_flight = false;
            let failure = match outcome {
                Ok(Ok(rows)) => {
                    entry.rows = rows;
                    return true;
                }
                Ok(Err(error)) => error.to_string(),
                Err(join) => join.to_string(),
            };
            tracing::warn!(error = %failure, "MCP servers were not loaded");
            entry.fetch_error = Some(format!("Servers could not be loaded: {failure}"));
            true
        });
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
    let failure = edit_cache(session_id, |entry| {
        if !entry.pending_toggles.insert(server_key_owned.clone()) {
            return None;
        }
        entry.toggle_error = None;
        let name = build_mcp_server_rows(&entry.rows)
            .into_iter()
            .find(|row| row.server_key == server_key)
            .map_or_else(|| server_key.to_owned(), |row| row.label);
        let state = if enable { "on" } else { "off" };
        Some(format!("{name} was not turned {state}"))
    });
    let Some(failure) = failure else {
        return;
    };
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
            let error = match outcome {
                Ok(Ok(receipt)) => match classify_receipt(&failure, &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => None,
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        Some(message)
                    }
                },
                Ok(Err(error)) => Some(format!("{failure}: {error}")),
                Err(join) => Some(format!("{failure}: {join}")),
            };
            let should_refresh = error.is_none();
            if let Some(error) = &error {
                tracing::warn!(%error, "MCP server change failed");
            }
            edit_cache(session_id, |entry| {
                entry.pending_toggles.remove(&server_key_owned);
                entry.toggle_error = error;
            });
            if should_refresh {
                ensure_mcp_servers_fetched(session, true, cx);
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::views::settings::test_support::Harness;

    fn show(h: &mut Harness, edit: impl FnOnce(&mut CachedMcpServers)) {
        h.session.update(&mut h.vcx, |_, cx| {
            edit_cache(cx.entity_id(), edit);
            cx.notify();
        });
        h.vcx.run_until_parked();
    }

    #[gpui::test]
    fn a_failed_server_an_empty_host_and_a_failed_load_look_different(cx: &mut TestAppContext) {
        let mut h = Harness::open(cx, true);
        h.session.update(&mut h.vcx, |s, cx| {
            s.open_settings(SettingsPage::Tools, cx);
        });
        h.vcx.run_until_parked();
        assert!(h.shows("mcp-loading"));
        h.drive();
        assert!(h.shows("mcp-toggle-linear") && !h.shows("mcp-error-linear"));

        show(&mut h, |entry| {
            for row in &mut entry.rows {
                if row.server_key == "linear" {
                    row.state = Some(v1::McpServerState::Error as i32);
                }
            }
        });
        assert!(h.shows("mcp-error-linear") && !h.shows("mcp-error-github"));

        show(&mut h, |entry| entry.rows.clear());
        assert!(h.shows("mcp-empty"));
        show(&mut h, |entry| {
            entry.fetch_error = Some("offline".to_owned())
        });
        assert!(h.shows("mcp-load-failed") && !h.shows("mcp-empty"));
    }
}
