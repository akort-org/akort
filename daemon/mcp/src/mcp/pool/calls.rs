use std::sync::Arc;

use akort_daemon_authz::authz::ActorKind;
use serde_json::{Map, Value, json};

use super::claim::{ClaimLease, ClaimOutcome, mark_draining, settle_call_outcome};
use super::entry::PooledWorkerEntry;
use super::grants::{actor_class, discovery_fence, tool_approval_required};
use super::naming::{AgentExternalScope, parse_external_tool_name};
use super::registry::ExternalMcpPool;
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::{PreparedSpill, ToolCallResult};
use crate::mcp_config::{ExternalMcpServerSpec, PoolKey};

impl ExternalMcpPool {
    pub async fn call_tool(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        full_tool_name: &str,
        args: Value,
    ) -> Result<ToolCallResult, McpError> {
        self.call_tool_in_session(daemon, actor, full_tool_name, args, None, None)
            .await
    }

    /// `call_tool` for a call made inside an MCP session; the session id is recorded on the `tool_results` row.
    pub async fn call_tool_in_session(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        full_tool_name: &str,
        args: Value,
        mcp_session_id: Option<&str>,
        request_id: Option<&str>,
    ) -> Result<ToolCallResult, McpError> {
        let scope = self.resolve_actor_scope(actor).ok_or_else(|| {
            McpError::PermissionDenied(
                "actor has no bound external MCP credential/workspace scope".into(),
            )
        })?;
        let spec = self.spec_in_scope(&scope, full_tool_name)?;
        self.call_tool_with_spec_in_session(
            daemon,
            actor,
            &spec,
            full_tool_name,
            args,
            mcp_session_id,
            request_id,
        )
        .await
    }

    pub async fn call_tool_for_scope(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        credential_scope_digest: &str,
        workspace_scope: &str,
        full_tool_name: &str,
        args: Value,
    ) -> Result<ToolCallResult, McpError> {
        let scope = AgentExternalScope {
            credential_scope_digest: Some(credential_scope_digest.to_owned()),
            workspace_scope: workspace_scope.to_owned(),
        };
        let spec = self.spec_in_scope(&scope, full_tool_name)?;
        self.call_tool_with_spec(daemon, actor, &spec, full_tool_name, args)
            .await
    }

    fn spec_in_scope(
        &self,
        scope: &AgentExternalScope,
        full_tool_name: &str,
    ) -> Result<ExternalMcpServerSpec, McpError> {
        let (server_key, _raw_tool) = parse_external_tool_name(full_tool_name)?;
        let specs = self.specs.read();
        let mut matching = specs
            .values()
            .filter(|spec| spec.server_key == server_key && scope.admits(spec));
        let spec = matching.next().cloned().ok_or_else(|| {
            McpError::NotFound(format!(
                "no external MCP server {server_key:?} registered for caller's credential/workspace scope"
            ))
        })?;
        if matching.next().is_some() {
            return Err(McpError::InvalidArgument(format!(
                "external MCP server {server_key:?} is ambiguous across credential scopes"
            )));
        }
        Ok(spec)
    }

    pub async fn call_tool_with_spec(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        spec: &ExternalMcpServerSpec,
        full_tool_name: &str,
        args: Value,
    ) -> Result<ToolCallResult, McpError> {
        self.call_tool_with_spec_in_session(daemon, actor, spec, full_tool_name, args, None, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn call_tool_with_spec_in_session(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        spec: &ExternalMcpServerSpec,
        full_tool_name: &str,
        args: Value,
        mcp_session_id: Option<&str>,
        request_id: Option<&str>,
    ) -> Result<ToolCallResult, McpError> {
        spec.validate()?;
        let (server_key, raw_tool_name) = parse_external_tool_name(full_tool_name)?;
        if server_key != spec.server_key {
            return Err(McpError::InvalidArgument(format!(
                "tool {full_tool_name:?} does not belong to server {:?}",
                spec.server_key
            )));
        }
        if !spec.allows_actor(actor, actor_class(Some(daemon), actor).await) {
            return Err(McpError::PermissionDenied(format!(
                "actor is not permitted to invoke external server {:?}",
                spec.server_key
            )));
        }
        if let Some(allowed) = &spec.allowed_tools
            && !allowed.contains(raw_tool_name)
        {
            return Err(McpError::PermissionDenied(format!(
                "external tool {full_tool_name:?} is not in server {:?} allowlist",
                spec.server_key
            )));
        }
        if let ActorKind::Agent { agent_id, .. } = &actor.kind
            && daemon.read(|state| tool_approval_required(state, agent_id, spec))
        {
            return Err(McpError::GateBlocked(format!(
                "APPROVAL_KIND_TOOL required before invoking {full_tool_name}"
            )));
        }
        let args_map = match args {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => {
                return Err(McpError::InvalidArgument(
                    "external tool arguments must be a JSON object".into(),
                ));
            }
        };
        discovery_fence(Some(daemon), actor, spec).await?;
        let request_id = request_id.map_or_else(akort_proto::new_request_id, str::to_owned);
        let (entry, _in_flight) = self.admit_call(spec)?;

        // Enforce external server tool schema cap before dispatching any call.
        let advertised = self.list_entry_tools(&entry).await?;
        if !advertised.iter().any(|t| t.name == full_tool_name) {
            return Err(McpError::NotFound(format!(
                "external tool {full_tool_name:?} not advertised by {:?}",
                spec.server_key
            )));
        }

        let lease = ClaimLease::claim(
            daemon,
            &self.claim_settlers,
            actor,
            spec,
            full_tool_name,
            &request_id,
            mcp_session_id,
        )
        .await?;
        let bound_roots = self.bound_workspace_roots.read().clone();
        let rpc_res = entry
            .ensure_and_rpc(
                &self.config,
                &bound_roots,
                "tools/call",
                json!({
                    "name": raw_tool_name,
                    "arguments": Value::Object(args_map),
                }),
            )
            .await;

        let raw_result = match rpc_res {
            Ok(result) => result,
            Err(err) => {
                if let Some(lease) = lease {
                    let _ = lease
                        .settle(ClaimOutcome::Failed(format!("err:{}", err.code())))
                        .await;
                }
                return Err(err);
            }
        };

        let is_error = raw_result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prepared = PreparedSpill::prepare(actor, raw_result);
        let (payload, artifact_ref) =
            settle_call_outcome(daemon, lease, is_error, prepared).await?;

        Ok(ToolCallResult {
            tool_name: full_tool_name.to_owned(),
            client_request_id: request_id,
            is_error,
            spilled: artifact_ref.is_some(),
            artifact_ref,
            payload,
        })
    }

    /// Fences `server_key` through `generation`, then drains and stops only workers of that generation or older.
    pub async fn drain_and_terminate(&self, server_key: &str, generation: u64) -> usize {
        let removed_entries: Vec<Arc<PooledWorkerEntry>> = {
            let mut specs = self.specs.write();
            let mut workers = self.workers.write();
            let mut drained = self.drained_generations.write();
            let fence = drained.entry(server_key.to_owned()).or_insert(generation);
            *fence = (*fence).max(generation);
            specs.retain(|key, spec| key.server_key != server_key || spec.generation > generation);
            let keys: Vec<PoolKey> = workers
                .iter()
                .filter(|(key, entry)| {
                    key.server_key == server_key && entry.spec.generation <= generation
                })
                .map(|(key, _)| key.clone())
                .collect();
            let removed: Vec<_> = keys
                .into_iter()
                .filter_map(|key| workers.remove(&key))
                .collect();
            mark_draining(&removed);
            removed
        };
        self.stop_drained(removed_entries).await
    }

    pub async fn drain_all(&self) -> usize {
        let removed_entries: Vec<Arc<PooledWorkerEntry>> = {
            let mut specs = self.specs.write();
            let mut workers = self.workers.write();
            let mut drained = self.drained_generations.write();
            let pooled = specs
                .values()
                .chain(workers.values().map(|entry| &entry.spec))
                .map(|spec| (spec.server_key.clone(), spec.generation));
            for (server_key, generation) in pooled {
                let fence = drained.entry(server_key).or_insert(generation);
                *fence = (*fence).max(generation);
            }
            specs.clear();
            let removed: Vec<_> = workers.drain().map(|(_, entry)| entry).collect();
            mark_draining(&removed);
            removed
        };
        self.stop_drained(removed_entries).await
    }

    async fn stop_drained(&self, entries: Vec<Arc<PooledWorkerEntry>>) -> usize {
        let count = entries.len();
        for entry in entries {
            entry.drain_and_stop(self.config.drain_timeout).await;
        }
        count
    }

    /// The newest generation of `server_key` the pool still holds as a spec or a worker.
    pub(crate) fn pooled_generation(&self, server_key: &str) -> Option<u64> {
        let specs = self.specs.read();
        let workers = self.workers.read();
        specs
            .values()
            .chain(workers.values().map(|entry| &entry.spec))
            .filter(|spec| spec.server_key == server_key)
            .map(|spec| spec.generation)
            .max()
    }

    /// Waits until every spawned claim settler finished; false if `deadline` passed first.
    pub(crate) async fn claim_settlers_idle(&self, deadline: tokio::time::Instant) -> bool {
        self.claim_settlers.idle(deadline).await
    }
}
