// SPDX-License-Identifier: AGPL-3.0-only
//! Commits external MCP servers, disabled until approved, and the import preferences.

use std::collections::BTreeMap;

use akort_proto::v1;

use super::CommitItems;
use crate::error::{Rejection, unsupported};
use crate::harness::MCP_SERVER_GENERATION_META_PREFIX;
use crate::import::source::MigrationMcpTransport;
use crate::import::store::ImportRow;
use crate::import::{IMPORT_PREFERENCES_META_KEY, MCP_SERVERS, manifest_ref};
use crate::mcp::pool::{
    ConfigValue, ExternalMcpServerConfig, ExternalMcpTransport, MCP_SERVER_CONFIG_META_PREFIX,
    validate_external_segment, validate_transport,
};
use crate::mcp::{EXTERNAL_TOOL_PREFIX, MCP_TOOL_PREFIX};
use crate::storage::{Tx, read_meta, set_meta};

pub(in crate::import) fn normalize_mcp_server_key(raw: &str) -> String {
    let mut slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("__") {
        slug = slug.replace("__", "-");
    }
    slug = slug.trim_matches('_').to_owned();
    if slug.is_empty() {
        slug = "imported-server".to_owned();
    } else if slug.starts_with(MCP_TOOL_PREFIX)
        || slug.eq_ignore_ascii_case("akort")
        || slug.starts_with(EXTERNAL_TOOL_PREFIX)
    {
        slug = format!("imported-{slug}");
    }
    if slug.len() > 128 {
        slug.truncate(128);
        slug = slug.trim_end_matches('_').to_owned();
        if slug.is_empty() {
            slug = "imported-server".to_owned();
        }
    }
    slug
}

fn disambiguate_mcp_server_key(tx: &Tx, base: &str) -> String {
    let mut n = 2u64;
    loop {
        let suffix = format!("-{n}");
        let max_base = 128usize.saturating_sub(suffix.len());
        let mut prefix = base.to_owned();
        if prefix.len() > max_base {
            prefix.truncate(max_base);
            prefix = prefix.trim_end_matches('_').to_owned();
            if prefix.is_empty() {
                prefix = "imported".to_owned();
            }
        }
        let candidate = format!("{prefix}{suffix}");
        if tx.get::<v1::McpServer>(&candidate).is_none()
            && validate_external_segment("server_key", &candidate).is_ok()
        {
            return candidate;
        }
        n += 1;
    }
}

pub(super) fn commit_mcp_servers(
    tx: &mut Tx,
    row: &mut ImportRow,
    items: CommitItems<'_>,
) -> Result<Vec<v1::Ref>, Rejection> {
    let CommitItems {
        plan,
        item_index_by_path,
        eligible_flags,
        keep_both,
    } = items;
    let mut created_mcp_servers: Vec<v1::Ref> = Vec::new();
    for server in &plan.mcp_servers {
        let Some(&idx) = item_index_by_path.get(&server.source_path) else {
            continue;
        };
        if !eligible_flags[idx] {
            continue;
        }
        let transport = match &server.transport {
            MigrationMcpTransport::Stdio {
                command,
                args,
                cwd: _,
                safe_env,
            } => ExternalMcpTransport::Stdio {
                command: command.clone(),
                args: args.iter().cloned().map(ConfigValue::Plain).collect(),
                env: safe_env
                    .iter()
                    .map(|(k, v)| (k.clone(), ConfigValue::Plain(v.clone())))
                    .collect(),
            },
            MigrationMcpTransport::Http { url } => ExternalMcpTransport::StreamableHttp {
                url: url.clone(),
                headers: BTreeMap::new(),
            },
        };
        let cfg = ExternalMcpServerConfig {
            transport,
            allowed_roles: None,
            require_tool_approval: true,
            allowed_tools: None,
            workspace_root_flag: None,
            max_tools: None,
            raw_tool_budget_tokens: None,
            tool_budget_tokens: None,
        };
        if validate_transport(&cfg.transport).is_err() {
            continue;
        }
        let mut key = normalize_mcp_server_key(&server.server_key);
        if let Some(existing) = tx.get::<v1::McpServer>(&key) {
            if !keep_both {
                let existing_ref = existing
                    .r#ref
                    .clone()
                    .unwrap_or_else(|| tx.make_ref(MCP_SERVERS, &key, 1));
                row.record.items[idx].copy_ref = Some(existing_ref);
                row.record.items[idx].disposition =
                    Some(v1::ImportItemDisposition::Imported as i32);
                continue;
            }
            key = disambiguate_mcp_server_key(tx, &key);
        }
        let Ok(encoded) = serde_json::to_string(&cfg) else {
            continue;
        };
        if ExternalMcpServerConfig::parse(&key, encoded.as_bytes()).is_err() {
            continue;
        }
        let config_meta_key = format!("{MCP_SERVER_CONFIG_META_PREFIX}{key}");
        let generation_meta_key = format!("{MCP_SERVER_GENERATION_META_PREFIX}{key}");
        let generation_floor = read_meta(tx.sql(), &generation_meta_key)
            .map_err(|_| unsupported())?
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(0);
        let rev = generation_floor + 1;
        set_meta(tx.sql(), &config_meta_key, &encoded).map_err(|_| unsupported())?;
        set_meta(tx.sql(), &generation_meta_key, &rev.to_string()).map_err(|_| unsupported())?;
        let mcp_ref = tx.make_ref(MCP_SERVERS, &key, rev);
        tx.put(v1::McpServer {
            r#ref: Some(mcp_ref.clone()),
            server_key: key.clone(),
            label: server.server_key.clone(),
            transport_key: cfg.transport_key().to_owned(),
            state: Some(v1::McpServerState::Disabled as i32),
            tool_count: 0,
            config_ref: Some(tx.make_ref("mcp_server_config", &key, rev)),
        });
        row.record.created.push(mcp_ref.clone());
        created_mcp_servers.push(mcp_ref.clone());
        row.record.items[idx].copy_ref = Some(mcp_ref);
        row.record.items[idx].disposition = Some(v1::ImportItemDisposition::Imported as i32);
    }
    Ok(created_mcp_servers)
}

pub(super) fn commit_preferences(
    tx: &mut Tx,
    row: &mut ImportRow,
    items: CommitItems<'_>,
) -> Result<(), Rejection> {
    let CommitItems {
        plan,
        item_index_by_path,
        eligible_flags,
        ..
    } = items;
    if let Some(prefs) = &plan.preferences
        && let Some(&idx) = item_index_by_path.get("preferences:default")
        && eligible_flags[idx]
        && read_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY)
            .map_err(|_| unsupported())?
            .is_none()
    {
        let payload = serde_json::json!({
            "import_id": row.id,
            "source_flavor": row.kind.as_str(),
            "default_provider": prefs.default_provider,
            "default_model": prefs.default_model,
            "default_effort": prefs.default_effort,
        });
        set_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY, &payload.to_string())
            .map_err(|_| unsupported())?;
        row.record.items[idx].copy_ref = manifest_ref(row);
        row.record.items[idx].disposition = Some(v1::ImportItemDisposition::Imported as i32);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_mcp_server_key_produces_valid_external_segments() {
        let cases = [
            "github",
            "my/server name",
            "a__b__c",
            "_leading_and_trailing_",
            "akort",
            "AKORT",
            "akort.tools",
            "ext__nested",
            "___",
            "",
            &"x".repeat(200),
        ];
        for raw in cases {
            let normalized = normalize_mcp_server_key(raw);
            assert!(
                validate_external_segment("server_key", &normalized).is_ok(),
                "{raw:?} -> {normalized:?} must be valid"
            );
        }
    }
}
