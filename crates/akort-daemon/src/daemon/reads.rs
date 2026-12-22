use akort_proto::v1;
use tonic::Status;

use super::{Actor, AkortDaemon};
use crate::authz::{self, ActorKind, ReadScope};
use crate::error::DaemonError;
use crate::state::DaemonState;

/// The read viewer for `actor`, resolving an agent's effective role class and allowlist from `sql`.
pub(super) fn read_viewer<'a>(sql: &rusqlite::Connection, actor: &'a Actor) -> authz::Viewer<'a> {
    let (role, allow) = match &actor.kind {
        ActorKind::Agent { role_key, .. } => (
            authz::effective_role_class(sql, role_key),
            authz::role_allowlist(sql, role_key),
        ),
        _ => (None, None),
    };
    authz::Viewer::new(actor, role, allow)
}

/// Normalizes `target`'s node selector (`node_id` / `entity_id`, which must agree) in place and
/// returns the `ReadScope::Browser` bound to exactly that selector, so authz and query never diverge.
pub(crate) fn canonical_browser_read_scope(target: &mut v1::Target) -> Result<ReadScope, Status> {
    let node = target.node_id.as_deref().filter(|id| !id.is_empty());
    let entity = target.entity_id.as_deref().filter(|id| !id.is_empty());
    let node_id = match (node, entity) {
        (Some(a), Some(b)) if a != b => {
            return Err(Status::invalid_argument(
                "target.node_id and target.entity_id disagree",
            ));
        }
        (Some(id), _) | (_, Some(id)) => Some(id.to_owned()),
        (None, None) => None,
    };
    target.mission_id = target.mission_id.take().filter(|id| !id.is_empty());
    target.node_id.clone_from(&node_id);
    target.entity_id.clone_from(&node_id);
    Ok(ReadScope::Browser {
        mission_id: target.mission_id.clone(),
        node_id,
    })
}

impl AkortDaemon {
    /// Runs a short host-internal read against the live projection. Never await inside `read`.
    pub fn read<R>(&self, read: impl FnOnce(&DaemonState) -> R) -> R {
        read(&self.store.state.read())
    }

    pub async fn read_authorized<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState) -> R + Send + 'static,
    ) -> Result<R, Status> {
        self.read_visible(actor, scope, move |state, _| read(state))
            .await
    }

    /// `read_authorized` that also hands the read the caller's effective caps for row visibility.
    pub async fn read_visible<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState, &authz::Viewer<'_>) -> R + Send + 'static,
    ) -> Result<R, Status> {
        self.verify_actor_active(actor).await?;
        let (role, allow) = match &actor.kind {
            ActorKind::Agent { role_key, .. } => {
                let role_key = role_key.clone();
                self.store
                    .read_sql(move |conn| {
                        Ok((
                            authz::effective_role_class(conn, &role_key),
                            authz::role_allowlist(conn, &role_key),
                        ))
                    })
                    .await?
            }
            _ => (None, None),
        };
        let viewer = authz::Viewer::new(actor, role, allow);
        let state = self.store.state.read();
        authz::authorize_read(&state, &viewer, &scope)?;
        Ok(read(&state, &viewer))
    }

    /// Authorizes `scope` against the projection, then runs `read` on the ledger reader.
    pub async fn read_sql_authorized<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&rusqlite::Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, Status> {
        self.read_authorized(actor, scope, |_| ()).await?;
        self.query_ledger(read).await
    }

    /// Authorizes `scope` and runs `read` against a single coherent `(DaemonState, &Connection)`
    /// snapshot under the projection read lock and one SQLite read transaction.
    pub async fn read_state_and_sql_authorized<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState, &rusqlite::Connection) -> Result<R, DaemonError>
        + Send
        + 'static,
    ) -> Result<R, Status> {
        self.read_state_and_sql_visible(actor, scope, move |state, sql, _| read(state, sql))
            .await
    }

    /// `read_state_and_sql_authorized` that also hands the read the caller's effective caps for row visibility.
    pub async fn read_state_and_sql_visible<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(
            &DaemonState,
            &rusqlite::Connection,
            &authz::Viewer<'_>,
        ) -> Result<R, DaemonError>
        + Send
        + 'static,
    ) -> Result<R, Status> {
        let state_arc = self.store.state.clone();
        let actor = actor.clone();
        let clock = self.clock.clone();
        self.store
            .read_sql(move |conn| {
                let tx = conn.unchecked_transaction()?;
                let state = state_arc.read();
                let now_ms = clock.now().timestamp_millis();
                let result = authz::verify_actor_active_in_tx_at(&tx, &state, &actor, now_ms)
                    .and_then(|()| {
                        let viewer = read_viewer(&tx, &actor);
                        authz::authorize_read(&state, &viewer, &scope)?;
                        read(&state, &tx, &viewer).map_err(Status::from)
                    });
                tx.rollback()?;
                Ok(result)
            })
            .await?
    }

    pub async fn get_project_favicon(
        &self,
        actor: &Actor,
        request: v1::GetProjectFaviconRequest,
    ) -> Result<v1::GetProjectFaviconResponse, Status> {
        let project_id = request
            .target
            .as_ref()
            .and_then(|t| t.project_id.as_deref())
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let workspaces = self.workspaces().cloned();
        let state_dir = self.state_dir().to_path_buf();
        let (root, explicit_path) = self
            .read_state_and_sql_authorized(actor, ReadScope::HostAdmin, move |state, sql| {
                let Some(project_id) = project_id else {
                    return Ok(Err(Status::invalid_argument(
                        "target.project_id is required",
                    )));
                };
                let Some(project) = state.get::<v1::Project>(&project_id) else {
                    return Ok(Err(Status::not_found("project")));
                };
                let explicit_path = project
                    .settings
                    .as_ref()
                    .map(|s| s.favicon_path.clone())
                    .or_else(|| {
                        crate::projects::read_project_settings(sql, &project_id)
                            .ok()
                            .flatten()
                            .map(|s| s.favicon_path)
                    })
                    .unwrap_or_default();
                let root = crate::projects::resolve_project_root_with_workspaces(
                    state,
                    Some(sql),
                    workspaces.as_deref(),
                    &state_dir,
                    &project_id,
                );
                Ok(Ok((root, explicit_path)))
            })
            .await??;
        let Some(root) = root else {
            return Ok(v1::GetProjectFaviconResponse {
                found: false,
                ..Default::default()
            });
        };
        tokio::task::spawn_blocking(move || {
            crate::projects::favicon::resolve_project_favicon(&root, &explicit_path)
        })
        .await
        .map_err(|err| Status::internal(format!("favicon resolution task failed: {err}")))?
        .map_err(Status::invalid_argument)
    }

    pub async fn read_thread_read_grants(
        &self,
        actor: &Actor,
        request: v1::ListThreadReadGrantsRequest,
    ) -> Result<v1::ListThreadReadGrantsResponse, Status> {
        crate::authz::cross_read::normalize_grant_thread_selector(&request)
            .map_err(Status::from)?;
        let state_arc = self.store.state.clone();
        let actor = actor.clone();
        let clock = self.clock.clone();
        self.store
            .read_sql(move |conn| {
                let tx = conn.unchecked_transaction()?;
                // Pin the WAL snapshot and authorize under the projection lock, then scan grants without it.
                let authorized = {
                    let state = state_arc.read();
                    crate::authz::cross_read::read_cut_from_sql(&tx)
                        .map_err(Status::from)
                        .and_then(|_| {
                            authz::verify_actor_active_in_tx_at(
                                &tx,
                                &state,
                                &actor,
                                clock.now().timestamp_millis(),
                            )
                        })
                        .and_then(|()| {
                            let viewer = read_viewer(&tx, &actor);
                            authz::authorize_read(
                                &state,
                                &viewer,
                                &ReadScope::Thread { thread_id: None },
                            )
                        })
                };
                let result = authorized.and_then(|()| {
                    crate::authz::cross_read::list_thread_read_grants(&tx, &actor, &request)
                        .map_err(Status::from)
                });
                tx.rollback()?;
                Ok(result)
            })
            .await?
    }

    pub async fn read_design_gate(
        &self,
        actor: &Actor,
        target: v1::Target,
    ) -> Result<v1::DesignGate, Status> {
        // Same selector rule as `get_design_gate`: `entity_id` is required and must agree with `node_id`.
        if target.entity_id.as_deref().is_none_or(str::is_empty) {
            return Err(Status::invalid_argument(
                "target.entity_id is required for DesignGate reads",
            ));
        }
        let target = crate::design::gate::canonical_design_gate_target(&target)?;
        let scope = crate::design::gate::design_gate_read_scope(&target)?;
        self.read_state_and_sql_authorized(actor, scope, move |state, sql| {
            crate::design::gate::get_design_gate(state, sql, &target)
        })
        .await
    }

    pub async fn read_model_approval_policy(
        &self,
        actor: &Actor,
        request: v1::GetModelApprovalPolicyRequest,
    ) -> Result<v1::ModelApprovalPolicy, Status> {
        self.read_sql_authorized(actor, authz::ReadScope::HostAdmin, move |sql| {
            crate::routing::governance::get_model_approval_policy(sql, &request)
        })
        .await
    }

    pub async fn read_update_status(
        &self,
        actor: &Actor,
        request: v1::GetUpdateStatusRequest,
    ) -> Result<v1::UpdateStatus, Status> {
        self.read_sql_authorized(actor, authz::ReadScope::OwnerOnly, |_| Ok(()))
            .await?;
        crate::updater::control::get_update_status(self, actor, &request)
            .await
            .map_err(Status::from)
    }

    pub async fn read_account_sources(
        &self,
        actor: &Actor,
        request: v1::ListAccountSourcesRequest,
    ) -> Result<v1::ListAccountSourcesResponse, Status> {
        self.read_sql_authorized(actor, authz::ReadScope::OwnerOnly, move |sql| {
            crate::routing::accounts::list_account_sources(sql, &request)
        })
        .await
    }

    pub async fn read_tab_bindings(
        &self,
        actor: &Actor,
        mut request: v1::ListTabBindingsRequest,
    ) -> Result<v1::ListTabBindingsResponse, Status> {
        let scope = match request
            .window
            .as_mut()
            .and_then(|window| window.target.as_mut())
        {
            Some(target) => canonical_browser_read_scope(target)?,
            None => ReadScope::Browser {
                mission_id: None,
                node_id: None,
            },
        };
        let actor_for_read = actor.clone();
        self.read_state_and_sql_authorized(actor, scope, move |_state, sql| {
            crate::browser::list_tab_bindings(sql, &actor_for_read, &request)
        })
        .await
    }

    pub async fn invoke_browser_tool(
        &self,
        actor: &Actor,
        mut request: v1::BrowserToolRequest,
    ) -> Result<v1::BrowserToolResponse, Status> {
        let scope = canonical_browser_read_scope(request.target.get_or_insert_default())?;
        self.read_authorized(actor, scope, |_| ()).await?;
        crate::browser::invoke_browser_tool(self, actor, request).await
    }

    pub async fn query_ledger<R: Send + 'static>(
        &self,
        read: impl FnOnce(&rusqlite::Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, Status> {
        Ok(self.store.read_sql(read).await?)
    }

    /// The desktop's attach probe; it fails closed while an update owns the daemon so no UI attaches mid-activation.
    pub async fn list_environments(
        &self,
        actor: &Actor,
        request: v1::ListEnvironmentsRequest,
    ) -> Result<v1::ListEnvironmentsResponse, Status> {
        self.refuse_while_updating()?;
        let cut = self.cut();
        let cut_for_read = cut.clone();
        let (rows, page) = self
            .read_visible(actor, ReadScope::HostAdmin, move |state, _| {
                let rows = state
                    .rows::<v1::Environment>()
                    .iter()
                    .map(|(key, row)| (key.clone(), row))
                    .collect();
                crate::paging::page(&cut_for_read, request.window.as_ref(), "environments", rows)
            })
            .await??;
        Ok(v1::ListEnvironmentsResponse {
            rows,
            page: Some(page),
            at: Some(cut.cursor()),
        })
    }
}
