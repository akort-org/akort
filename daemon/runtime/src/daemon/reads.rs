use std::path::Path;
use std::sync::Arc;

use akort_daemon_authz::authz::{self, ReadScope};
use akort_proto::v1;
use tonic::Status;

use super::{Actor, AkortDaemon};
use crate::bound::local_logins::scan_local_logins;
use crate::bound::provider_wire::provider_descriptors;
use crate::error::DaemonError;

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
    /// Authorizes `scope`, releases the projection, then runs `read` on the snapshot that authorized it.
    pub async fn read_sql_authorized<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&rusqlite::Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, Status> {
        self.read_pinned(
            actor,
            scope,
            authz::UnknownBridge::Unauthenticated,
            |_, _, _| Ok(()),
            move |(), sql| read(sql).map_err(Status::from),
        )
        .await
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
                        akort_daemon_workspace::projects::read_project_settings(sql, &project_id)
                            .ok()
                            .flatten()
                            .map(|s| s.favicon_path)
                    })
                    .unwrap_or_default();
                let root = akort_daemon_workspace::projects::resolve_project_root_with_workspaces(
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
            akort_daemon_workspace::projects::favicon::resolve_project_favicon(
                &root,
                &explicit_path,
            )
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
        akort_daemon_authz::authz::cross_read::normalize_grant_thread_selector(&request)
            .map_err(Status::from)?;
        let grantor = actor.clone();
        self.read_pinned(
            actor,
            ReadScope::Thread { thread_id: None },
            authz::UnknownBridge::Denied,
            |_, _, _| Ok(()),
            move |(), sql| {
                akort_daemon_authz::authz::cross_read::list_thread_read_grants(
                    sql, &grantor, &request,
                )
                .map_err(Status::from)
            },
        )
        .await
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
        let unchecked = self
            .read_state_and_sql_authorized(actor, scope, move |state, sql| {
                crate::design::gate::get_design_gate(state, sql, &target)
            })
            .await?;
        // The projection is released by now, so slow files hold up no writer.
        tokio::task::spawn_blocking(move || unchecked.verify())
            .await
            .map_err(|error| Status::internal(format!("design gate check failed: {error}")))
    }

    /// One page of a mission's design gates, judged on one commit; the design files are read after it.
    pub async fn read_design_gates(
        &self,
        actor: &Actor,
        request: v1::ListDesignGatesRequest,
    ) -> Result<v1::ListDesignGatesResponse, Status> {
        let window = request.window;
        let mission_id = window
            .as_ref()
            .and_then(|window| window.target.as_ref()?.mission_id.clone())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Status::invalid_argument("window.target.mission_id is required"))?;
        let scope = ReadScope::Plan {
            mission_id: Some(mission_id.clone()),
            node_id: None,
        };
        let cut = self.cut();
        let unchecked = self
            .read_state_and_sql_authorized(actor, scope, move |state, sql| {
                Ok(crate::design::gate::list_design_gates(
                    state,
                    sql,
                    &cut,
                    &mission_id,
                    window.as_ref(),
                ))
            })
            .await??;
        tokio::task::spawn_blocking(move || unchecked.verify())
            .await
            .map_err(|error| Status::internal(format!("design gate check failed: {error}")))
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
        crate::bound::update_status::get_update_status(self, actor, &request).await
    }

    pub async fn read_account_sources(
        &self,
        actor: &Actor,
        request: v1::ListAccountSourcesRequest,
    ) -> Result<v1::ListAccountSourcesResponse, Status> {
        let state_dir = self.state_dir().to_path_buf();
        let page = request.window.as_ref().and_then(|w| w.page.as_ref());
        let first_page = page.is_none_or(|page| page.page_token.is_empty());
        let scan = request.scan_local_logins;
        let mut listed = self
            .read_sql_authorized(actor, authz::ReadScope::OwnerOnly, move |sql| {
                Ok(v1::ListAccountSourcesResponse {
                    accounts_root: crate::routing::accounts::accounts_root(&state_dir),
                    ..crate::routing::accounts::list_account_sources(sql, &request)?
                })
            })
            .await?;
        if first_page {
            (listed.providers, listed.local_logins) = self.read_providers(scan).await?;
        } else if scan {
            tracing::warn!(
                code = "local_login_scan_skipped",
                "a login scan is honoured on the first page only"
            );
        }
        Ok(listed)
    }

    /// Unauthorized, and it reads the user's files: only for an owner who already passed.
    async fn read_providers(
        &self,
        scan: bool,
    ) -> Result<(Vec<v1::ProviderDescriptor>, Option<v1::LocalLoginScan>), Status> {
        let port = Arc::clone(self.account_providers());
        let user_home = self.user_home().map(Path::to_path_buf);
        let state_dir = self.state_dir().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let logins = scan
                .then(|| scan_local_logins(&*port, user_home.as_deref(), &state_dir))
                .transpose()?;
            Ok((provider_descriptors(&*port), logins))
        })
        .await
        .map_err(|error| {
            tracing::warn!(
                code = "provider_listing_failed",
                panicked = error.is_panic()
            );
            Status::internal("reading this host's providers did not finish")
        })?
        .map_err(|error: std::io::Error| {
            tracing::warn!(code = "local_login_scan_failed", %error);
            Status::internal("this host's logins could not be searched")
        })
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

    pub async fn get_resource_usage(
        &self,
        actor: &Actor,
        _request: v1::GetResourceUsageRequest,
    ) -> Result<v1::GetResourceUsageResponse, Status> {
        let project_ids = self
            .read_authorized(actor, ReadScope::HostAdmin, |state| {
                state
                    .rows::<v1::Project>()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .await?;
        let Some(resources) = self.resources() else {
            return Ok(v1::GetResourceUsageResponse {
                unavailable_reason: Some(crate::resources::NOT_CONFIGURED_REASON.to_owned()),
                ..Default::default()
            });
        };
        akort_daemon_containment::resources::usage::read(resources, project_ids)
            .await
            .map_err(Status::internal)
    }
}
