use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{Value, json};

use super::entry::{InFlightGuard, PooledWorkerEntry};
use super::grants::{actor_class, apply_tool_budget, discovery_fence, role_tool_budget};
use super::naming::{AgentExternalScope, ScopedToolListing, format_external_tool_name};
use super::registry::ExternalMcpPool;
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::{ToolDefinition, estimate_schema_tokens};
use crate::mcp_config::{ExternalMcpServerSpec, MAX_EXTERNAL_SCHEMA_TOKENS};

impl ExternalMcpPool {
    pub(super) async fn list_entry_tools(
        &self,
        entry: &Arc<PooledWorkerEntry>,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        if let Some(cached) = entry.cached_tools.read().clone() {
            return Ok(cached);
        }
        let _guard = InFlightGuard::acquire(entry.clone())?;
        let bound_roots = self.bound_workspace_roots.read().clone();
        let result = entry
            .ensure_and_rpc(&self.config, &bound_roots, "tools/list", json!({}))
            .await?;
        let raw_tools = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                McpError::Internal("external MCP tools/list response missing tools array".into())
            })?;

        let mut raw_defs = Vec::with_capacity(raw_tools.len());
        let mut defs = Vec::with_capacity(raw_tools.len());
        let mut seen = BTreeSet::new();
        for item in raw_tools {
            let obj = item.as_object().ok_or_else(|| {
                McpError::Internal("external MCP tool definition must be an object".into())
            })?;
            let raw_name = obj.get("name").and_then(Value::as_str).ok_or_else(|| {
                McpError::Internal("external MCP tool definition missing name".into())
            })?;
            if let Some(allowed) = &entry.spec.allowed_tools
                && !allowed.contains(raw_name)
            {
                continue;
            }
            let namespaced = format_external_tool_name(&entry.spec.server_key, raw_name)?;
            if !seen.insert(namespaced.clone()) {
                return Err(McpError::InvalidArgument(format!(
                    "external server {:?} advertised duplicate tool {raw_name:?}",
                    entry.spec.server_key
                )));
            }
            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let input_schema = obj
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object" }));
            let raw = ToolDefinition::new(raw_name.to_owned(), description, input_schema);
            defs.push(ToolDefinition {
                name: namespaced,
                ..raw.clone()
            });
            raw_defs.push(raw);
        }
        raw_defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs.sort_by(|a, b| a.name.cmp(&b.name));

        if let Some(cap) = entry.spec.max_tools
            && defs.len() > cap
        {
            return Err(McpError::InvalidArgument(format!(
                "external server {:?} exposes {} tools, exceeding cap {cap}",
                entry.spec.server_key,
                defs.len()
            )));
        }
        if let Some(raw_budget) = entry.spec.raw_tool_budget_tokens {
            let raw_tokens = estimate_schema_tokens(&raw_defs);
            if raw_tokens > raw_budget {
                return Err(McpError::InvalidArgument(format!(
                    "external server {:?} raw schema ({raw_tokens} tokens) exceeds raw budget {raw_budget}",
                    entry.spec.server_key
                )));
            }
        }
        let tokens = estimate_schema_tokens(&defs);
        if tokens > entry.spec.tool_budget_tokens || tokens > MAX_EXTERNAL_SCHEMA_TOKENS {
            return Err(McpError::InvalidArgument(format!(
                "external server {:?} schema ({tokens} tokens) exceeds budget {}",
                entry.spec.server_key, entry.spec.tool_budget_tokens
            )));
        }
        *entry.cached_tools.write() = Some(defs.clone());
        Ok(defs)
    }

    /// Healthy servers' tools only; a failing or fenced server is skipped and logged.
    pub async fn list_tools_for_actor(
        &self,
        daemon: &AkortDaemon,
        actor: &Actor,
    ) -> Vec<ToolDefinition> {
        let Some(scope) = self.resolve_actor_scope(actor) else {
            return Vec::new();
        };
        self.collect_tools_in_scope(Some(daemon), actor, &scope)
            .await
            .tools
    }

    pub async fn list_tools_for_scope(
        &self,
        actor: &Actor,
        credential_scope_digest: &str,
        workspace_scope: &str,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        let scope = AgentExternalScope {
            credential_scope_digest: Some(credential_scope_digest.to_owned()),
            workspace_scope: workspace_scope.to_owned(),
        };
        Ok(self.collect_tools_in_scope(None, actor, &scope).await.tools)
    }

    /// `Ok(None)` when no server of that key is visible to the actor; `Err` is that server's own listing failure.
    pub async fn list_tools_for_server(
        &self,
        daemon: &AkortDaemon,
        actor: &Actor,
        server_key: &str,
    ) -> Result<Option<Vec<ToolDefinition>>, McpError> {
        let Some(scope) = self.resolve_actor_scope(actor) else {
            return Ok(None);
        };
        let class = actor_class(Some(daemon), actor).await;
        let spec = self
            .specs
            .read()
            .values()
            .find(|spec| {
                spec.server_key == server_key
                    && scope.admits(spec)
                    && spec.allows_actor(actor, class)
            })
            .cloned();
        let Some(spec) = spec else {
            return Ok(None);
        };
        self.list_fenced(Some(daemon), actor, &spec).await.map(Some)
    }

    /// Fences the server right before it may initialize and again before its schema is returned.
    async fn list_fenced(
        &self,
        daemon: Option<&AkortDaemon>,
        actor: &Actor,
        spec: &ExternalMcpServerSpec,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        discovery_fence(daemon, actor, spec).await?;
        let entry = self.get_or_create_entry(spec)?;
        let tools = self.list_entry_tools(&entry).await?;
        discovery_fence(daemon, actor, spec).await?;
        Ok(tools)
    }

    /// Like `list_tools_for_scope`, but also reports each server that was skipped and why.
    pub async fn list_tools_for_scope_reporting(
        &self,
        actor: &Actor,
        credential_scope_digest: &str,
        workspace_scope: &str,
    ) -> ScopedToolListing {
        let scope = AgentExternalScope {
            credential_scope_digest: Some(credential_scope_digest.to_owned()),
            workspace_scope: workspace_scope.to_owned(),
        };
        self.collect_tools_in_scope(None, actor, &scope).await
    }

    /// One failing or fenced server is skipped and logged; it never hides the other servers' tools.
    async fn collect_tools_in_scope(
        &self,
        daemon: Option<&AkortDaemon>,
        actor: &Actor,
        scope: &AgentExternalScope,
    ) -> ScopedToolListing {
        let class = actor_class(daemon, actor).await;
        let mut matching: Vec<ExternalMcpServerSpec> = self
            .specs
            .read()
            .values()
            .filter(|spec| scope.admits(spec) && spec.allows_actor(actor, class))
            .cloned()
            .collect();
        matching.sort_by(|a, b| a.server_key.cmp(&b.server_key));

        let mut tools = Vec::new();
        let mut skipped = Vec::new();
        for spec in matching {
            match self.list_fenced(daemon, actor, &spec).await {
                Ok(listed) => tools.extend(listed),
                Err(err) => {
                    tracing::warn!(server_key = %spec.server_key, %err, "external MCP tool listing failed; server skipped");
                    skipped.push((spec.server_key, err));
                }
            }
        }
        apply_tool_budget(&mut tools, role_tool_budget(daemon, actor).await);
        ScopedToolListing { tools, skipped }
    }
}
