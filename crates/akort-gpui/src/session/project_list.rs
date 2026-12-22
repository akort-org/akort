//! The project list, and creating or configuring projects.

use std::collections::HashSet;
use std::sync::Arc;

use gpui::Context;

use super::DesktopSession;
use crate::v1;

impl DesktopSession {
    /// Returns authoritative `StoreSnapshot.projects` once hydrated; falls back to legacy/onboarding cache before hydration.
    pub fn all_projects(&self) -> Vec<v1::Project> {
        if self.projects_hydrated {
            return self.snapshot.projects.values().cloned().collect();
        }
        let mut seen = HashSet::new();
        let mut merged = Vec::new();
        let cached =
            crate::views::onboarding::cached_projects_for_env(&self.snapshot.environment_id);
        for project in self
            .snapshot
            .projects
            .values()
            .chain(self.projects.iter())
            .chain(cached.iter())
        {
            let key = project
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
                .unwrap_or(project.name.as_str());
            if !key.is_empty() && seen.insert(key.to_owned()) {
                merged.push(project.clone());
            }
        }
        merged
    }

    pub fn is_fresh_empty_state(&self) -> bool {
        self.snapshot.missions.is_empty()
            && self.active_mission_id.is_empty()
            && self.all_projects().is_empty()
    }

    pub fn refresh_projects(&mut self, cx: &mut Context<Self>) {
        if self.projects_fetch_in_flight {
            return;
        }
        self.projects_fetch_in_flight = true;
        if self.projects_error.take().is_some() {
            cx.notify();
        }
        let records_rpc = self.store.refresh_projects();
        let client = self.store.client();
        let handle = self.rt.spawn(async move {
            match records_rpc.await {
                Ok(paged) => Ok((true, paged.rows)),
                Err(error) => {
                    tracing::warn!(%error, "project records unavailable; reading the plain project list");
                    client
                        .list_projects(v1::ListProjectsRequest { window: None })
                        .await
                        .map(|resp| (false, resp.rows))
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                session.projects_fetch_in_flight = false;
                let was_hydrated = session.projects_hydrated;
                let snapshot_changed = session.apply_store_snapshot(session.store.snapshot(), cx);
                let outcome = match outcome {
                    Ok(Ok(listed)) => Ok(listed),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(join) => Err(join.to_string()),
                };
                match outcome {
                    Ok((hydrated_from_store, rows)) => {
                        if !hydrated_from_store {
                            session.projects_hydrated = session.snapshot.projects_hydrated;
                        }
                        let next_projects = if session.projects_hydrated {
                            session.snapshot.projects.values().cloned().collect()
                        } else {
                            rows
                        };
                        let is_new_list = *session.projects != next_projects;
                        let changed = is_new_list
                            || !session.projects_loaded
                            || session.projects_hydrated != was_hydrated
                            || snapshot_changed;
                        if is_new_list {
                            session.projects = Arc::new(next_projects);
                        }
                        session.projects_loaded = true;
                        if changed {
                            cx.notify();
                        }
                    }
                    Err(message) => {
                        tracing::warn!(reason = %message, "project list unavailable");
                        session.projects_error = Some(message);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn set_default_workflow(
        &mut self,
        mode: v1::InteractionMode,
        stages: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.default_interaction_mode = mode;
        self.default_workflow_stages = stages
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        cx.notify();
    }

    pub fn create_project(&mut self, workspace_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.create_project(workspace_ref);
        self.run_receipt("create project", rpc, cx, |s, _, cx| {
            s.refresh_projects(cx);
        });
    }

    pub fn set_project_repo(&mut self, project_id: &str, repo_root: &str, cx: &mut Context<Self>) {
        let pid = project_id.to_owned();
        let rpc = self.store.set_project_repo(project_id, repo_root);
        self.run_receipt("set project repo", rpc, cx, move |session, _, cx| {
            cx.default_global::<crate::favicon_cache::FaviconCache>()
                .invalidate(&pid);
            session.apply_store_snapshot(session.store.snapshot(), cx);
            session.refresh_projects(cx);
        });
    }
}
