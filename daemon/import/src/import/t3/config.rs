// SPDX-License-Identifier: AGPL-3.0-only
//! MCP server and preference extraction from T3 Code JSON config files.

use serde_json::Value;

use crate::import::snapshots::{MigrationPlan, non_empty_str, parse_mcp_server, push_mcp_server};

pub(super) fn extract_t3_config(bytes: &[u8], is_settings: bool, plan: &mut MigrationPlan) {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return;
    };
    for map in [
        value.get("mcpServers"),
        value.get("mcp").and_then(|m| m.get("servers")),
        value.get("mcp.servers"),
        value.get("servers"),
    ] {
        if let Some(servers) = map.and_then(Value::as_object) {
            for (name, def) in servers {
                if let Some(server) = parse_mcp_server(format!("mcp:{name}"), name.clone(), def) {
                    push_mcp_server(&mut plan.mcp_servers, server);
                }
            }
        }
    }
    if is_settings {
        let mut prefs = plan.preferences.clone().unwrap_or_default();
        if let Some(sel) = value
            .get("defaultModelSelection")
            .and_then(Value::as_object)
        {
            if prefs.default_provider.is_none() {
                prefs.default_provider = non_empty_str(sel.get("instanceId"))
                    .or_else(|| non_empty_str(sel.get("provider")))
                    .map(str::to_owned);
            }
            if prefs.default_model.is_none() {
                prefs.default_model = non_empty_str(sel.get("model")).map(str::to_owned);
            }
            if prefs.default_effort.is_none() {
                let options = sel.get("options").and_then(Value::as_object);
                prefs.default_effort = options
                    .and_then(|o| {
                        non_empty_str(o.get("reasoningEffort"))
                            .or_else(|| non_empty_str(o.get("effort")))
                    })
                    .or_else(|| non_empty_str(sel.get("effort")))
                    .map(str::to_owned);
            }
        }
        if prefs.default_provider.is_none() {
            prefs.default_provider = non_empty_str(value.get("defaultProvider")).map(str::to_owned);
        }
        if prefs.default_model.is_none() {
            prefs.default_model = non_empty_str(value.get("defaultModel")).map(str::to_owned);
        }
        if prefs.default_effort.is_none() {
            prefs.default_effort = non_empty_str(value.get("defaultEffort")).map(str::to_owned);
        }
        if !prefs.is_empty() {
            plan.preferences = Some(prefs);
        }
    }
}
