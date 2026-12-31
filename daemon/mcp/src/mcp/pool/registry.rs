use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1;
use parking_lot::RwLock;

use super::SHUTDOWN_KILL_GRACE;
use super::claim::ClaimSettlers;
use super::config::ExternalPoolConfig;
use super::entry::{InFlightGuard, LiveBackend, PooledWorkerEntry, shutting_down_error};
use super::grants::{committed_role_grants, granted_roles};
use super::naming::AgentExternalScope;
use super::transport::resolve_transport_secrets;
use super::workspace_root::resolve_agent_store_workspace;
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp_config::{
    ExternalMcpServerConfig, ExternalMcpServerSpec, MCP_SERVER_CONFIG_META_PREFIX, PoolKey,
};

pub struct ExternalMcpPool {
    pub(super) config: ExternalPoolConfig,
    pub(super) specs: RwLock<HashMap<PoolKey, ExternalMcpServerSpec>>,
    pub(super) workers: RwLock<HashMap<PoolKey, Arc<PooledWorkerEntry>>>,
    agent_scopes: RwLock<HashMap<String, AgentExternalScope>>,
    pub(super) bound_workspace_roots: RwLock<HashMap<String, PathBuf>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    live_entries: RwLock<Vec<std::sync::Weak<PooledWorkerEntry>>>,
    reconciled: tokio::sync::watch::Sender<u64>,
    pub(super) drained_generations: RwLock<HashMap<String, u64>>,
    pub(super) claim_settlers: Arc<ClaimSettlers>,
}

impl Default for ExternalMcpPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ExternalMcpPool {
    pub fn new() -> Self {
        Self::with_config(ExternalPoolConfig::new())
    }

    pub fn with_config(config: ExternalPoolConfig) -> Self {
        Self {
            config,
            specs: RwLock::new(HashMap::new()),
            workers: RwLock::new(HashMap::new()),
            agent_scopes: RwLock::new(HashMap::new()),
            bound_workspace_roots: RwLock::new(HashMap::new()),
            shutdown_tx: tokio::sync::watch::Sender::new(false),
            live_entries: RwLock::new(Vec::new()),
            reconciled: tokio::sync::watch::Sender::new(0),
            drained_generations: RwLock::new(HashMap::new()),
            claim_settlers: Arc::default(),
        }
    }

    /// akortd's canonical path, resolved when the config was made; the preset registers this same value.
    pub fn protected_executable(&self) -> Result<PathBuf, String> {
        match &self.config.protected_executable {
            Some(protected) => protected.path(),
            None => Err("the MCP pool was set up without the akortd binary".to_owned()),
        }
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    /// Makes registered specs and store-derived agent scopes match committed state; returns registered server count.
    pub async fn reconcile_from_store(&self, daemon: &AkortDaemon) -> Result<usize, McpError> {
        if self.is_shutting_down() {
            return Err(shutting_down_error());
        }
        let resolver = self.config.workspaces.clone();
        let state_dir = daemon.state_dir().to_path_buf();
        // A read-only writer tx pairs each committed revision with the config row of the same commit.
        let (servers, agents, bound_roots, grants) = daemon
            .host(move |tx| {
                let grants = committed_role_grants(tx.sql)
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                let state = tx.state();
                let servers = state
                    .rows::<v1::McpServer>()
                    .values()
                    .filter(|server| server.state == Some(v1::McpServerState::Enabled as i32))
                    .map(|server| {
                        let generation = server.r#ref.as_ref().map_or(0, |r| r.revision);
                        let meta_key =
                            format!("{MCP_SERVER_CONFIG_META_PREFIX}{}", server.server_key);
                        let row = crate::storage::read_meta(tx.sql, &meta_key)
                            .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                        Ok((server.server_key.clone(), generation, row))
                    })
                    .collect::<Result<Vec<_>, crate::error::Rejection>>()?;
                let mut agents = HashMap::new();
                let mut bound_roots = HashMap::new();
                for agent_id in state.rows::<v1::Agent>().keys() {
                    if let Some((scope, resolved_bound)) = resolve_agent_store_workspace(
                        tx.sql, state, agent_id, &resolver, &state_dir,
                    ) {
                        if let Some(path) = resolved_bound {
                            bound_roots.insert(scope.clone(), path);
                        }
                        agents.insert(agent_id.clone(), scope);
                    }
                }
                Ok((servers, agents, bound_roots, grants))
            })
            .await
            .map_err(McpError::from)?
            .map_err(|rej| McpError::from_issue(rej.issue()))?;

        *self.bound_workspace_roots.write() = bound_roots;

        let workspaces: BTreeSet<&String> = agents.values().collect();
        let mut desired: HashMap<PoolKey, ExternalMcpServerSpec> = HashMap::new();
        let mut registered_servers = BTreeSet::new();
        for (server_key, generation, row) in &servers {
            let parsed = row
                .as_ref()
                .map(|raw| ExternalMcpServerConfig::parse(server_key, raw.as_bytes()));
            let config = match parsed {
                Some(Ok(config)) => config,
                Some(Err(err)) => {
                    tracing::error!(server_key = %server_key, %err, "committed external MCP config is invalid; server left unregistered");
                    continue;
                }
                None => {
                    tracing::error!(server_key = %server_key, "enabled external MCP server has no committed config; server left unregistered");
                    continue;
                }
            };
            if let Err(err) = resolve_transport_secrets(&config.transport) {
                tracing::error!(server_key = %server_key, %err, "external MCP server needs unresolvable secrets; server left unregistered");
                continue;
            }
            let allowed_roles = granted_roles(config.allowed_roles.as_ref(), server_key, &grants);
            for workspace in &workspaces {
                let mut spec = config
                    .to_spec(server_key, workspace)
                    .with_generation(*generation);
                spec.allowed_roles = Some(allowed_roles.clone());
                desired.insert(spec.pool_key(), spec);
                registered_servers.insert(server_key.clone());
            }
        }

        let mut retired = Vec::new();
        {
            let mut specs = self.specs.write();
            let mut workers = self.workers.write();
            specs.retain(|key, _| desired.contains_key(key));
            let stale: Vec<PoolKey> = workers
                .keys()
                .filter(|key| !desired.contains_key(*key))
                .cloned()
                .collect();
            retired.extend(stale.iter().filter_map(|key| workers.remove(key)));
        }
        for spec in desired.into_values() {
            retired.extend(self.install_spec(spec)?);
        }
        {
            let mut scopes = self.agent_scopes.write();
            scopes.retain(|agent_id, scope| {
                scope.credential_scope_digest.is_some() || agents.contains_key(agent_id)
            });
            for (agent_id, workspace_scope) in agents {
                scopes.insert(
                    agent_id,
                    AgentExternalScope {
                        credential_scope_digest: None,
                        workspace_scope,
                    },
                );
            }
        }
        for entry in retired {
            entry.drain_and_stop(self.config.drain_timeout).await;
        }
        self.reconciled.send_modify(|count| *count += 1);
        Ok(registered_servers.len())
    }

    /// Counts completed reconciles, so callers can await one triggered by a commit.
    pub fn reconciled(&self) -> tokio::sync::watch::Receiver<u64> {
        self.reconciled.subscribe()
    }

    /// Whether a committed change can alter registered specs or agent scopes; existing agents keep their workspace.
    pub(crate) fn change_affects_external_scopes(
        &self,
        change: &akort_proto::v1::event::Change,
    ) -> bool {
        use crate::state::Entity;
        use akort_proto::v1::event::Change;
        if let Change::Agent(agent) = change {
            return self
                .agent_scope(&crate::state::ref_id(&agent.r#ref))
                .is_none();
        }
        let (kind, id) = crate::storage::change_identity(change);
        match kind.as_str() {
            k if k == v1::Agent::KIND => self.agent_scope(&id).is_some(),
            k => [
                v1::McpServer::KIND,
                v1::Role::KIND,
                v1::Pin::KIND,
                v1::Project::KIND,
                v1::Mission::KIND,
            ]
            .contains(&k),
        }
    }

    /// Rejects admissions, cancels in-flight RPCs, drains, then kills and reaps every live worker.
    pub async fn shutdown(&self, deadline: tokio::time::Instant) -> usize {
        self.shutdown_tx.send_replace(true);
        let entries: Vec<Arc<PooledWorkerEntry>> = self
            .live_entries
            .read()
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect();
        self.workers.write().clear();
        for entry in &entries {
            entry.draining.store(true, Ordering::Release);
        }
        let drain_deadline = deadline
            .checked_sub(SHUTDOWN_KILL_GRACE)
            .unwrap_or(deadline)
            .max(tokio::time::Instant::now());
        for entry in &entries {
            entry.wait_drained(drain_deadline).await;
        }
        if !self.claim_settlers_idle(drain_deadline).await {
            tracing::warn!("external MCP claim settlers still running at shutdown deadline");
        }
        let mut kills = tokio::task::JoinSet::new();
        for entry in entries {
            kills.spawn(async move { entry.kill_backend(deadline).await });
        }
        let mut terminated = 0;
        let _ = tokio::time::timeout_at(deadline, async {
            while let Some(killed) = kills.join_next().await {
                if matches!(killed, Ok(true)) {
                    terminated += 1;
                }
            }
        })
        .await;
        terminated
    }

    fn new_entry(&self, spec: ExternalMcpServerSpec) -> Arc<PooledWorkerEntry> {
        let entry = PooledWorkerEntry::new(spec, self.shutdown_tx.subscribe());
        let mut live = self.live_entries.write();
        live.retain(|weak| weak.strong_count() > 0);
        live.push(Arc::downgrade(&entry));
        entry
    }

    pub fn bind_agent_scope(
        &self,
        agent_id: impl Into<String>,
        credential_scope_digest: impl Into<String>,
        workspace_scope: impl Into<String>,
    ) -> Result<(), McpError> {
        let agent_id = agent_id.into();
        let credential_scope_digest = credential_scope_digest.into();
        let workspace_scope = workspace_scope.into();
        if agent_id.trim().is_empty()
            || credential_scope_digest.trim().is_empty()
            || workspace_scope.trim().is_empty()
        {
            return Err(McpError::InvalidArgument(
                "agent_id, credential_scope_digest, and workspace_scope must be non-empty".into(),
            ));
        }
        self.agent_scopes.write().insert(
            agent_id,
            AgentExternalScope {
                credential_scope_digest: Some(credential_scope_digest),
                workspace_scope,
            },
        );
        Ok(())
    }

    pub fn unbind_agent_scope(&self, agent_id: &str) -> bool {
        self.agent_scopes.write().remove(agent_id).is_some()
    }

    pub fn agent_scope(&self, agent_id: &str) -> Option<AgentExternalScope> {
        self.agent_scopes.read().get(agent_id).cloned()
    }

    pub fn register_server(&self, spec: ExternalMcpServerSpec) -> Result<PoolKey, McpError> {
        let key = spec.pool_key();
        self.install_spec(spec)?;
        Ok(key)
    }

    fn install_spec(
        &self,
        spec: ExternalMcpServerSpec,
    ) -> Result<Option<Arc<PooledWorkerEntry>>, McpError> {
        spec.validate()?;
        resolve_transport_secrets(&spec.transport)?;
        let key = spec.pool_key();
        let mut specs = self.specs.write();
        let mut workers = self.workers.write();
        let replaced = match workers.get(&key) {
            Some(existing) if existing.spec != spec => workers.remove(&key),
            _ => None,
        };
        specs.insert(key, spec);
        if let Some(old_entry) = &replaced {
            old_entry.draining.store(true, Ordering::Release);
        }
        Ok(replaced)
    }

    pub fn registered_spec(&self, key: &PoolKey) -> Option<ExternalMcpServerSpec> {
        self.specs.read().get(key).cloned()
    }

    pub fn registered_pool_keys(&self) -> Vec<PoolKey> {
        let mut keys: Vec<PoolKey> = self.specs.read().keys().cloned().collect();
        keys.sort();
        keys
    }

    pub fn active_pool_keys(&self) -> Vec<PoolKey> {
        let mut keys: Vec<PoolKey> = self.workers.read().keys().cloned().collect();
        keys.sort();
        keys
    }

    pub async fn worker_pid(&self, key: &PoolKey) -> Option<u32> {
        let entry = self.workers.read().get(key).cloned()?;
        let guard = entry.backend.lock().await;
        guard.as_ref().and_then(LiveBackend::pid)
    }

    pub(super) fn resolve_actor_scope(&self, actor: &Actor) -> Option<AgentExternalScope> {
        let key = match &actor.kind {
            ActorKind::Agent { agent_id, .. } => agent_id.as_str(),
            ActorKind::Owner | ActorKind::Device => actor.principal.as_str(),
            ActorKind::Bridge { .. } => return None,
        };
        self.agent_scopes.read().get(key).cloned()
    }

    /// Admits under the workers lock, which a drain holds exclusively while fencing, so a stale spec cannot reinsert.
    pub(super) fn get_or_create_entry(
        &self,
        spec: &ExternalMcpServerSpec,
    ) -> Result<Arc<PooledWorkerEntry>, McpError> {
        self.admit_with(spec, |entry| Ok(entry.clone()))
    }

    /// Admits a call and registers it in flight under the workers lock, so a drain either waits for it or refuses it.
    pub(super) fn admit_call(
        &self,
        spec: &ExternalMcpServerSpec,
    ) -> Result<(Arc<PooledWorkerEntry>, InFlightGuard), McpError> {
        self.admit_with(spec, |entry| {
            Ok((entry.clone(), InFlightGuard::acquire(entry.clone())?))
        })
    }

    fn admit_with<R>(
        &self,
        spec: &ExternalMcpServerSpec,
        admitted: impl Fn(&Arc<PooledWorkerEntry>) -> Result<R, McpError>,
    ) -> Result<R, McpError> {
        let key = spec.pool_key();
        let specs = self.specs.read();
        {
            let workers = self.workers.read();
            self.admit_generation(&specs, spec)?;
            if let Some(existing) = workers.get(&key)
                && existing.spec == *spec
                && !existing.draining.load(Ordering::Acquire)
            {
                return admitted(existing);
            }
        }
        let mut workers = self.workers.write();
        self.admit_generation(&specs, spec)?;
        if let Some(existing) = workers.get(&key)
            && existing.spec == *spec
            && !existing.draining.load(Ordering::Acquire)
        {
            return admitted(existing);
        }
        let entry = self.new_entry(spec.clone());
        if let Some(replaced) = workers.insert(key, entry.clone()) {
            replaced.draining.store(true, Ordering::Release);
        }
        admitted(&entry)
    }

    fn admit_generation(
        &self,
        specs: &HashMap<PoolKey, ExternalMcpServerSpec>,
        spec: &ExternalMcpServerSpec,
    ) -> Result<(), McpError> {
        if self.is_shutting_down() {
            return Err(shutting_down_error());
        }
        if let Some(&drained) = self.drained_generations.read().get(&spec.server_key)
            && spec.generation <= drained
        {
            return Err(McpError::GateBlocked(format!(
                "external MCP server {:?} generation {} was drained (through {drained})",
                spec.server_key, spec.generation
            )));
        }
        if let Some(committed) = specs.get(&spec.pool_key())
            && committed.generation > spec.generation
        {
            return Err(McpError::Rejected {
                code: v1::IssueCode::RevisionConflict,
                message: format!(
                    "external MCP server {:?} generation {} is older than committed {}",
                    spec.server_key, spec.generation, committed.generation
                ),
            });
        }
        Ok(())
    }
}
